//! `PLIRON_LOOPIDIOM_NUW=1`: `gep nuw` pointer `iadd` facts survive `egraph`
//! `iconst K` deduplication and `idx * 2 -> idx + idx` strength reduction so
//! `loopidiom::trips_ptr` drops the unreachable `uge` wraparound guard (and
//! constant/scaled alignment check), emitting a bare `memset` with no fallback
//! loop for `loopvec` to vectorize.

use cranelift_codegen::ir::{Function, Opcode, Value};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vfacts::{GepNuw, VFacts};
use rustc_hash::FxHashSet;
use target_lexicon::PointerWidth;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn has_brif(f: &Function) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == Opcode::Brif)
}

fn has_call(f: &Function) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == Opcode::Call)
}

fn find_val(f: &Function, op: Opcode) -> Value {
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            if f.dfg.insts[i].opcode() == op {
                return f.dfg.first_result(i);
            }
        }
    }
    panic!("missing opcode {op:?}");
}

#[test]
fn gep_nuw_drops_guard_and_survives_const_gvn_and_mul2_add() {
    unsafe {
        std::env::set_var("PLIRON_LOOPIDIOM_NUW", "1");
    }

    // 1. Constant 0x10000 GVN'd to a different `iconst` Value than recorded.
    let src_const = r#"
function %f(i64) {
block0(v0: i64):
    v1 = iconst.i64 0x10000
    v2 = iadd.i64 v0, v1
    v3 = iconst.i16 0
    v4 = iconst.i64 2
    jump block1(v0)

block1(v5: i64):
    v6 = icmp eq v5, v2
    brif v6, block3, block2

block2:
    store.i16 notrap v3, v5
    v7 = iadd.i64 v5, v4
    jump block1(v7)

block3:
    return
}
"#;
    // Without fact: guard stays (brif in block).
    let mut f_no = parse(src_const);
    let n = pliron_clif_opt::loopidiom::run_with(
        &mut f_no,
        &mut Analysis::default(),
        &FxHashSet::default(),
        tcfg(),
        "f",
        Some(&VFacts::default()),
        false,
    );
    assert_eq!(n, 1);
    assert!(has_call(&f_no));
    assert!(has_brif(&f_no), "without gep_nuw, wraparound guard must stay");

    // With fact recording a different dummy const Value id (simulating egraph GVN).
    let mut f_yes = parse(src_const);
    let v0 = f_yes.dfg.block_params(f_yes.layout.entry_block().unwrap())[0];
    let v2 = find_val(&f_yes, Opcode::Iadd);
    let stale_k = Value::from_u32(999);
    let mut vf = VFacts::default();
    vf.gep_nuw.insert(
        v2,
        GepNuw {
            args: [v0, stale_k],
            const_off: Some(0x10000),
            scaled_off: None,
        },
    );
    let n = pliron_clif_opt::loopidiom::run_with(
        &mut f_yes,
        &mut Analysis::default(),
        &FxHashSet::default(),
        tcfg(),
        "f",
        Some(&vf),
        false,
    );
    assert_eq!(n, 1);
    assert!(has_call(&f_yes));
    // Entry block now jumps unconditionally to memset; no brif guards block1.
    let entry_succs: Vec<_> = f_yes
        .layout
        .block_insts(f_yes.layout.entry_block().unwrap())
        .filter(|&i| f_yes.dfg.insts[i].opcode() == Opcode::Brif)
        .collect();
    assert!(entry_succs.is_empty(), "expected no guard brif in entry block:\n{f_yes}");
    // Count total brifs: only the now-unreachable loop header has one.
    let brifs = f_yes
        .layout
        .blocks()
        .flat_map(|b| f_yes.layout.block_insts(b))
        .filter(|&i| f_yes.dfg.insts[i].opcode() == Opcode::Brif)
        .count();
    assert_eq!(brifs, 1, "only unreachable original loop header should keep a brif:\n{f_yes}");

    // 2. Dynamic slice fill where `imul(len, 2)` was strength-reduced to `iadd(len, len)`.
    let src_dyn = r#"
function %g(i64, i64) {
block0(v0: i64, v1: i64):
    v2 = iadd.i64 v1, v1
    v3 = iadd.i64 v0, v2
    v4 = iconst.i16 0
    v5 = iconst.i64 2
    jump block1(v0)

block1(v6: i64):
    v7 = icmp eq v6, v3
    brif v7, block3, block2

block2:
    store.i16 notrap v4, v6
    v8 = iadd.i64 v6, v5
    jump block1(v8)

block3:
    return
}
"#;
    let mut f_dyn = parse(src_dyn);
    let eb = f_dyn.layout.entry_block().unwrap();
    let p0 = f_dyn.dfg.block_params(eb)[0];
    let len = f_dyn.dfg.block_params(eb)[1];
    let mut iadds = f_dyn
        .layout
        .block_insts(eb)
        .filter(|&i| f_dyn.dfg.insts[i].opcode() == Opcode::Iadd);
    let _off = f_dyn.dfg.first_result(iadds.next().unwrap());
    let end = f_dyn.dfg.first_result(iadds.next().unwrap());
    let mut vf2 = VFacts::default();
    vf2.gep_nuw.insert(
        end,
        GepNuw {
            args: [p0, Value::from_u32(998)],
            const_off: None,
            scaled_off: Some((len, 2)),
        },
    );
    let n = pliron_clif_opt::loopidiom::run_with(
        &mut f_dyn,
        &mut Analysis::default(),
        &FxHashSet::default(),
        tcfg(),
        "g",
        Some(&vf2),
        false,
    );
    assert_eq!(n, 1);
    assert!(has_call(&f_dyn));
    let brifs_dyn = f_dyn
        .layout
        .blocks()
        .flat_map(|b| f_dyn.layout.block_insts(b))
        .filter(|&i| f_dyn.dfg.insts[i].opcode() == Opcode::Brif)
        .count();
    assert_eq!(brifs_dyn, 1, "expected bare memset for dynamic nuw slice fill:\n{f_dyn}");

    // 3. Mismatched constant offset (e.g. rewritten add) must keep the guard.
    let mut f_bad = parse(src_const);
    let v0b = f_bad.dfg.block_params(f_bad.layout.entry_block().unwrap())[0];
    let v2b = find_val(&f_bad, Opcode::Iadd);
    let mut vf_bad = VFacts::default();
    vf_bad.gep_nuw.insert(
        v2b,
        GepNuw {
            args: [v0b, stale_k],
            const_off: Some(0x20000),
            scaled_off: None,
        },
    );
    let n = pliron_clif_opt::loopidiom::run_with(
        &mut f_bad,
        &mut Analysis::default(),
        &FxHashSet::default(),
        tcfg(),
        "f",
        Some(&vf_bad),
        false,
    );
    assert_eq!(n, 1);
    let brifs_bad = f_bad
        .layout
        .blocks()
        .flat_map(|b| f_bad.layout.block_insts(b))
        .filter(|&i| f_bad.dfg.insts[i].opcode() == Opcode::Brif)
        .count();
    assert!(brifs_bad >= 2, "mismatched const_off must keep wraparound guard:\n{f_bad}");
}
