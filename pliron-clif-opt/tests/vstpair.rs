//! `vstpair`: repeated invariant adjacent i64 store pairs become vector
//! stores fed by one vector load. The positive case is the 20-byte-stride
//! ZopfliNode fill shape (second pair starts at byte 20, not a multiple of
//! eight). Negative cases pin the exact-use and no-intervening-access rules.

use cranelift_codegen::data_value::DataValue;
use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use cranelift_interpreter::environment::FunctionStore;
use cranelift_interpreter::interpreter::{Interpreter, InterpreterState};
use cranelift_interpreter::step::ControlFlow;

fn run_interp(f: &Function, args: &[DataValue]) -> Vec<DataValue> {
    let mut fs = FunctionStore::default();
    fs.add(f.name.to_string(), f);
    let mut it = Interpreter::new(InterpreterState::default().with_function_store(fs));
    match it.call_by_name(&f.name.to_string(), args).unwrap() {
        ControlFlow::Return(r) => r.to_vec(),
        _ => panic!("no return"),
    }
}

fn opt(src: &str) -> (Function, Function, usize) {
    let f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut g = f.clone();
    let n = pliron_clif_opt::vstpair::run(&mut g);
    cranelift_codegen::verifier::verify_function(
        &g,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", g.display()));
    (f, g, n)
}

/// (load/store opcode, value bits) in layout order.
fn mem_seq(f: &Function) -> Vec<(Opcode, u32)> {
    let mut v = vec![];
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            match f.dfg.insts[i] {
                InstructionData::Load {
                    opcode: Opcode::Load,
                    ..
                } => v.push((Opcode::Load, f.dfg.value_type(f.dfg.first_result(i)).bits())),
                InstructionData::Store {
                    opcode: Opcode::Store,
                    args,
                    ..
                } => v.push((Opcode::Store, f.dfg.value_type(args[0]).bits())),
                _ => {}
            }
        }
    }
    v
}

fn check(f: &Function, g: &Function) {
    for &a in &[0, 1, -1, 0x1234_5678_9abc_def0u64 as i64] {
        for &b in &[0, 7, -3, 0x0102_0304_0506_0708] {
            let args = [DataValue::I64(a), DataValue::I64(b)];
            assert_eq!(run_interp(f, &args), run_interp(g, &args), "args {a} {b}\n{}", g.display());
        }
    }
}

/// Two invariant lanes loaded once and stored at byte offsets 0 and 20.
/// The +20 pair is the shape aarch64 cannot encode as a statically offset
/// `stp` when the element stride is 20.
const FILL20: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 64
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30
    store notrap v21, v30+8
    store notrap v20, v30+20
    store notrap v21, v30+28
    v40 = load.i64 notrap v30
    v41 = load.i64 notrap v30+8
    v42 = load.i64 notrap v30+20
    v43 = load.i64 notrap v30+28
    v44 = bxor v40, v41
    v45 = bxor v42, v43
    v46 = bxor v44, v45
    return v46
}";

#[test]
fn repeated_invariant_pairs_become_vector_memory() {
    let (f, g, n) = opt(FILL20);
    assert_eq!(n, 2, "{}", g.display());
    check(&f, &g);
    let seq = mem_seq(&g);
    // Two scalar writes initialize the source slot; then one vector load,
    // two vector fill stores, and four scalar result reloads.
    assert_eq!(seq[0..2], [(Opcode::Store, 64), (Opcode::Store, 64)]);
    assert_eq!(seq[2], (Opcode::Load, 128), "{}", g.display());
    assert_eq!(seq[3..5], [(Opcode::Store, 128), (Opcode::Store, 128)], "{}", g.display());
    assert!(seq[5..].iter().all(|&x| x == (Opcode::Load, 64)), "{}", g.display());
}

#[test]
fn trapping_accesses_are_not_widened() {
    // The same shape without `notrap` may trap. Widening it must not
    // change which trap is observed first (nor turn trapping volatile-shaped
    // memory into a wider nonvolatile-looking access), so it stays scalar.
    let src = FILL20.replace(" notrap", "");
    let (f, g, n) = opt(&src);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}

/// Same lanes, but an intervening load reads the high lane's bytes before
/// the second scalar store. Merging the stores at the first store would
/// move the high half too early, so the pass must leave the pair scalar.
const INTERVENING_LOAD: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 64
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30
    v50 = load.i64 notrap v30+8
    store notrap v21, v30+8
    store notrap v20, v30+20
    store notrap v21, v30+28
    v40 = load.i64 notrap v30+8
    v41 = bxor v40, v50
    return v41
}";

#[test]
fn intervening_access_keeps_scalar_stores() {
    let (f, g, n) = opt(INTERVENING_LOAD);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}

/// A non-store use of either lane means the scalar loads cannot be removed
/// for free. This pass deliberately does not pay for an additional vector
/// load (or a vector packing tree) just to cover the stores.
const EXTRA_USE: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 64
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30
    store notrap v21, v30+8
    store notrap v20, v30+20
    store notrap v21, v30+28
    v40 = bxor v20, v21
    return v40
}";

#[test]
fn non_store_lane_use_keeps_scalar_loads() {
    let (f, g, n) = opt(EXTRA_USE);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}

/// One isolated pair is not rewritten: aligned one-off copies are already
/// pair-fused by the emitter, and the pass exists for repeated fills where
/// the vector value is amortized across many stores.
const ONE_PAIR: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 16
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30
    store notrap v21, v30+8
    v40 = load.i64 notrap v30
    v41 = load.i64 notrap v30+8
    v42 = bxor v40, v41
    return v42
}";

#[test]
fn one_off_pair_is_left_to_pairfusion() {
    let (f, g, n) = opt(ONE_PAIR);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}

/// Repeated does not by itself make the rewrite profitable: when every
/// first-half offset is already encodable as one `stp x`, the vector form
/// is instruction-count neutral and only moves live range/pressure into a
/// vector register. Require at least one pair-encoding gap (the stride-20
/// 4-mod-8 sites) before spending it.
const ALIGNED_REPEATED: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 64
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30
    store notrap v21, v30+8
    store notrap v20, v30+16
    store notrap v21, v30+24
    v40 = load.i64 notrap v30
    v41 = load.i64 notrap v30+8
    v42 = load.i64 notrap v30+16
    v43 = load.i64 notrap v30+24
    v44 = bxor v40, v41
    v45 = bxor v42, v43
    v46 = bxor v44, v45
    return v46
}";

#[test]
fn aligned_only_repetition_stays_integer_pairs() {
    let (f, g, n) = opt(ALIGNED_REPEATED);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}

/// Large eight-aligned offsets also miss `stp`'s signed pair window but
/// fit vector `str q`'s larger scaled one. That is deliberately not enough:
/// sparse/cold copies of this form made regex pay vector spill/reload
/// instructions for a rarer store saving. The transform is for dense
/// fills with a true 4-mod-8 pair-alignment gap.
const LARGE_ALIGNED_REPEATED: &str = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 1024
block0(v0: i64, v1: i64):
    v10 = stack_addr.i64 ss0
    store notrap v0, v10
    store notrap v1, v10+8
    v20 = load.i64 notrap v10
    v21 = load.i64 notrap v10+8
    v30 = stack_addr.i64 ss1
    store notrap v20, v30+784
    store notrap v21, v30+792
    store notrap v20, v30+800
    store notrap v21, v30+808
    v40 = load.i64 notrap v30+784
    v41 = load.i64 notrap v30+792
    v42 = load.i64 notrap v30+800
    v43 = load.i64 notrap v30+808
    v44 = bxor v40, v41
    v45 = bxor v42, v43
    v46 = bxor v44, v45
    return v46
}";

#[test]
fn large_aligned_offsets_are_not_enough() {
    let (f, g, n) = opt(LARGE_ALIGNED_REPEATED);
    assert_eq!(n, 0, "{}", g.display());
    assert_eq!(mem_seq(&f), mem_seq(&g));
    check(&f, &g);
}
