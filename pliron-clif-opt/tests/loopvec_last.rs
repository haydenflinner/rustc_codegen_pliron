//! `PLIRON_VEC_LAST=1`: a loop-header parameter that every latch sets to one
//! lane value and that nothing in the loop reads (the last element a map
//! loop wrote, read past the loop) no longer keeps `loopvec` from converting
//! the loop: the vector loop carries the last lane of each group, the scalar
//! epilogue resumes from it. Checked against the interpreter at trip counts
//! around the vector group boundaries, and the refusal when the loop reads
//! the parameter.

use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

fn run_vec(f: &mut Function) -> usize {
    // The knob is parsed once per process; every test here wants it on.
    unsafe { std::env::set_var("PLIRON_VEC_LAST", "1") };
    pliron_clif_opt::loopvec::run(
        f,
        &mut Analysis::default(),
        "last",
        &FxHashSet::default(),
        TargetFrontendConfig { default_call_conv: CallConv::SystemV, pointer_width: PointerWidth::U64, page_size_align_log2: 12 },
        true,
        false,
        true,
        &FxHashMap::default(),
        pliron_clif_opt::loopvec::WideCaps::BASE,
    )
}

fn has_vector_load(f: &Function) -> bool {
    f.layout.blocks().any(|b| {
        f.layout.block_insts(b).any(|i| {
            f.dfg.insts[i].opcode() == Opcode::Load && f.dfg.inst_results(i).iter().any(|&r| f.dfg.value_type(r).is_vector())
        })
    })
}

/// `last = 7; for i in 0..n { v = a[i] * 3 ^ 0x55; a[i] = v; last = v }
/// return last` over `n` words at the argument. `read` makes the loop also store `last` (a read of the param).
fn map_last(n: u32, read: bool) -> String {
    let extra = if read { "    store notrap v4, v1+508\n" } else { "" };
    format!(
        "function %f(i64) -> i32 {{
block0(v1: i64):
    v2 = iconst.i64 {n}
    v3 = iconst.i64 0
    v20 = iconst.i32 7
    jump block1(v3, v20)
block1(v5: i64, v4: i32):
    v6 = icmp ult v5, v2
    brif v6, block2, block3
block2:
    v30 = iconst.i64 4
    v7 = imul v5, v30
    v8 = iadd v1, v7
    v9 = load.i32 notrap v8
    v31 = iconst.i32 3
    v10 = imul v9, v31
    v32 = iconst.i32 0x55
    v11 = bxor v10, v32
    store notrap v11, v8
{extra}    v33 = iconst.i64 1
    v12 = iadd v5, v33
    jump block1(v12, v11)
block3:
    return v4
}}"
    )
}

#[test]
fn last_value_param_vectorizes_and_matches() {
    for n in [0, 1, 3, 4, 5, 15, 16, 17, 31, 32, 33, 64, 100, 120] {
        let before = cranelift_reader::parse_functions(&map_last(n, false)).unwrap().remove(0);
        let mut after = before.clone();
        // Trips below one vector group stay scalar.
        let k = run_vec(&mut after);
        if n >= 16 {
            assert_eq!(k, 1, "n={n}\n{}", after.display());
            assert!(has_vector_load(&after), "n={n}");
        }
        let cfg = Config { trials: 64, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n{}", after.display());
        }
    }
}

#[test]
fn param_read_in_the_loop_stays_scalar() {
    let mut f = cranelift_reader::parse_functions(&map_last(100, true)).unwrap().remove(0);
    assert_eq!(run_vec(&mut f), 0, "{}", f.display());
}

/// Post-tested: the exit reads the last trip's `v` (the latch argument),
/// so when the trip count is a whole number of vector groups the vector
/// loop's exit-skip returns the carried last lane itself.
fn map_last_post(n: u32) -> String {
    format!(
        "function %f(i64) -> i32 {{
block0(v1: i64):
    v2 = iconst.i64 {n}
    v3 = iconst.i64 0
    v20 = iconst.i32 7
    jump block1(v3, v20)
block1(v5: i64, v4: i32):
    v30 = iconst.i64 4
    v7 = imul v5, v30
    v8 = iadd v1, v7
    v9 = load.i32 notrap v8
    v31 = iconst.i32 3
    v10 = imul v9, v31
    v32 = iconst.i32 0x55
    v11 = bxor v10, v32
    store notrap v11, v8
    v33 = iconst.i64 1
    v12 = iadd v5, v33
    v6 = icmp ult v12, v2
    brif v6, block1(v12, v11), block3
block3:
    return v11
}}"
    )
}

#[test]
fn post_tested_last_lane_is_the_result() {
    for n in [16, 17, 31, 32, 33, 64, 80, 120] {
        let before = cranelift_reader::parse_functions(&map_last_post(n)).unwrap().remove(0);
        let mut after = before.clone();
        assert_eq!(run_vec(&mut after), 1, "n={n}\n{}", after.display());
        let cfg = Config { trials: 64, ..Config::default() };
        if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
            panic!("n={n}: {m}\n{}", after.display());
        }
    }
}
