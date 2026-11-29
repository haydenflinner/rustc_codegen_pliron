//! Narrow forwarding from a wider *load* (not only a wider store):
//! brotli's histogram compaction loop copies a 16-byte `HistogramPair`
//! with two `load.i64` and then re-reads `idx1`/`idx2` as `load.i32`
//! of the same bytes — the low and high halves of the first wide load.
//! `PLIRON_LOADFWD_SRCCOPY` used to answer these first: the covering
//! entry is the wide load itself, so the "copy source" re-read was the
//! querying load's own location — a no-op clone that starved the narrow
//! extraction behind it. Differentially checked.

use cranelift_codegen::ir::{Function, InstructionData};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use rustc_hash::{FxHashMap, FxHashSet};

const SRC: &str = "function %t(i64) -> i32, i32 {
block0(v0: i64):
    v1 = load.i64 notrap v0
    v2 = load.i64 notrap v0+8
    v3 = load.i32 notrap v0
    v4 = load.i32 notrap v0+4
    return v3, v4
}";

fn loads(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| matches!(f.dfg.insts[i], InstructionData::Load { .. }))
        .count()
}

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
fn narrow_loads_read_the_wider_load() {
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    run(&mut f);
    assert_eq!(loads(&f), 2, "loads left:\n{}", f.display());
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags).unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    let s = check(&before, &f, &Facts::default(), &Config { trials: 128, ..Config::default() })
        .unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}

#[test]
fn uncovered_load_is_not_cloned_onto_itself() {
    // No wider cover: the plain `load.i32` must survive as-is rather
    // than grow a srccopy twin of itself.
    const PLAIN: &str = "function %t(i64) -> i32 {
block0(v0: i64):
    v1 = load.i32 notrap v0+4
    return v1
}";
    let before = cranelift_reader::parse_functions(PLAIN).unwrap().remove(0);
    let mut f = before.clone();
    run(&mut f);
    assert_eq!(loads(&f), 1, "loads left:\n{}", f.display());
    let insts = |g: &Function| g.layout.blocks().flat_map(|b| g.layout.block_insts(b)).count();
    assert_eq!(insts(&f), insts(&before), "no new insts:\n{}", f.display());
}
