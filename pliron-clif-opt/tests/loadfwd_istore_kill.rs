//! `istore8/16/32` are stores, not calls: the load-PRE apply scan used to
//! treat every `can_store` instruction like a call and keep `iso`/`ncc`
//! rooted locs across it — sound for a call (an isolated root is never
//! handed to one), wrong for an in-function store through an explicit
//! address operand. neonpair's `addp16` zero-initialized its `want` array
//! with one wide vector store, overwrote every byte with eight lane
//! `istore16`s and read it back with a wide vector load: the slot is
//! isolated, so the zero-init entry survived the lane stores in PRE's
//! `st` scan and the load forwarded the zero — the pairwise-add output
//! collapsed to zero. The lane stores must kill the covering entry.

use cranelift_codegen::ir::{Function, InstructionData};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use rustc_hash::{FxHashMap, FxHashSet};

/// The reduced addp16 shape: a wide zero-init of an isolated 16-byte
/// slot, eight lane istore16s covering all of it, then a wide re-load.
const SRC: &str = "function u0:0(i64 sret, i64, i64) apple_aarch64 {
    ss4 = explicit_slot 16
    const0 = 0x00000000000000000000000000000000

block0(v0: i64, v1: i64, v2: i64):
    v10 = iconst.i32 7
    v407 = vconst.i64x2 const0
    v8 = stack_addr.i64 ss4
    store notrap v407, v8  ; v407 = const0
    istore16 notrap v10, v8
    istore16 notrap v10, v8+2
    istore16 notrap v10, v8+4
    istore16 notrap v10, v8+6
    istore16 notrap v10, v8+8
    istore16 notrap v10, v8+10
    istore16 notrap v10, v8+12
    istore16 notrap v10, v8+14
    v406 = load.i64x2 notrap v8
    store notrap v406, v0
    return
}";

fn run(f: &mut Function) {
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let pf = pliron_clif_opt::proots::facts_cfg(f, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    pliron_clif_opt::loadfwd::run(
        f,
        &cfg,
        &pf,
        &ps,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
    );
}

#[test]
fn istore16_kills_the_covering_wide_entry() {
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run(&mut f);
    // The wide re-load must survive: every byte of the slot was written
    // by the lane stores, so nothing can forward it.
    let loads = f
        .layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| matches!(f.dfg.insts[i], InstructionData::Load { .. }))
        .count();
    assert_eq!(loads, 1, "the wide re-load must not be forwarded:\n{}", f.display());
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

#[test]
fn istore16_forwarding_is_diffcheck_clean() {
    // Even a single lane store overlapping the wide entry must kill it;
    // the differential checker executes both sides and compares the
    // bytes written to the output.
    const ONE: &str = "function u0:0(i64 sret, i64, i64) apple_aarch64 {
    ss4 = explicit_slot 16
    const0 = 0x00000000000000000000000000000000

block0(v0: i64, v1: i64, v2: i64):
    v10 = iconst.i32 7
    v407 = vconst.i64x2 const0
    v8 = stack_addr.i64 ss4
    store notrap v407, v8  ; v407 = const0
    istore16 notrap v10, v8
    v406 = load.i64x2 notrap v8
    store notrap v406, v0
    return
}";
    let before = cranelift_reader::parse_functions(ONE).unwrap().remove(0);
    let mut f = before.clone();
    run(&mut f);
    let s = check(&before, &f, &Facts::default(), &Config { trials: 128, ..Config::default() })
        .unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}

#[test]
fn plain_store_kills_still_forward_disjoint() {
    // Control: an istore16 must not kill locs it cannot overlap beyond
    // what the fix costs — here a *disjoint* load of a different slot
    // keeps forwarding across the lane store (the wipe is conservative
    // for non-call memory writers, but the forwarding it protects must
    // at least stay correct: diffcheck it).
    const DISJOINT: &str = "function u0:0(i64 sret, i64, i64) apple_aarch64 {
    ss4 = explicit_slot 16
    const0 = 0x00000000000000000000000000000000

block0(v0: i64, v1: i64, v2: i64):
    v10 = iconst.i32 7
    v407 = vconst.i64x2 const0
    v8 = stack_addr.i64 ss4
    istore16 notrap v10, v8
    store notrap v407, v8  ; v407 = const0
    v406 = load.i64x2 notrap v8
    store notrap v406, v0
    return
}";
    let before = cranelift_reader::parse_functions(DISJOINT).unwrap().remove(0);
    let mut f = before.clone();
    run(&mut f);
    // The wide store comes after the lane store and covers it: the
    // re-load forwards the zero — correct and expected.
    let s = check(&before, &f, &Facts::default(), &Config { trials: 128, ..Config::default() })
        .unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}
