//! Checks for `PLIRON_DOM_STORE_DSE=1` (`domstore::run`).

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{check, Config, Facts};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn count_stores(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Store)
        .count()
}

#[test]
fn into_owned_cross_block_redundant_stores_removed() {
    // Entry copies [v1+0x70..0x88] to [v0+0x70..0x88] (i128 + i64).
    // Single-pred arm block2 re-stores the exact same 24 bytes via three i64 loads.
    // v0 and v1 are `noalias` entry params.
    let src = "
function %into_owned(i64, i64) {
block0(v0: i64, v1: i64):
    v2 = load.i128 notrap v1+112
    v3 = load.i64 notrap v1+128
    store notrap v2, v0+112
    store notrap v3, v0+128
    v4 = iconst.i64 -2
    v5 = load.i64 notrap v1+112
    v6 = icmp eq v5, v4
    brif v6, block1, block2
block1:
    return
block2:
    v7 = load.i64 notrap v1+120
    store notrap v5, v0+112
    store notrap v7, v0+120
    store notrap v3, v0+128
    return
}";
    let before = parse(src);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    let entry = after.layout.entry_block().unwrap();
    let v0 = after.dfg.block_params(entry)[0];
    let v1 = after.dfg.block_params(entry)[1];
    let na: rustc_hash::FxHashSet<_> = [v0, v1].into_iter().collect();
    let n = pliron_clif_opt::domstore::run(&mut after, &cfg, &na);
    assert_eq!(n, 3, "expected all 3 duplicate stores removed:\n{}", after.display());
    assert_eq!(count_stores(&after), 2);
    check(&before, &after, &Facts::default(), &Config::default())
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
}

#[test]
fn aliasing_pointers_keep_stores() {
    // Without `noalias`, storing to v0 may clobber v1, so the reload stores stay.
    let src = "
function %alias(i64, i64) {
block0(v0: i64, v1: i64):
    v2 = load.i128 notrap v1+112
    store notrap v2, v0+112
    v4 = iconst.i64 -2
    v5 = load.i64 notrap v1+112
    v6 = icmp eq v5, v4
    brif v6, block1, block2
block1:
    return
block2:
    store notrap v5, v0+112
    return
}";
    let mut f = parse(src);
    let cfg = ControlFlowGraph::with_function(&f);
    let empty = rustc_hash::FxHashSet::default();
    assert_eq!(pliron_clif_opt::domstore::run(&mut f, &cfg, &empty), 0);
}

#[test]
fn derived_ptr_from_noalias_param_keeps_store() {
    // v1 is derived from v0 via dynamic offset — must NOT be treated disjoint even if v0 is noalias.
    let src = "
function %derived(i64, i64) {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    v3 = load.i128 notrap v2+0
    store notrap v3, v0+0
    v4 = iconst.i64 -2
    v5 = load.i64 notrap v2+0
    v6 = icmp eq v5, v4
    brif v6, block1, block2
block1:
    return
block2:
    store notrap v5, v0+0
    return
}";
    let mut f = parse(src);
    let cfg = ControlFlowGraph::with_function(&f);
    let entry = f.layout.entry_block().unwrap();
    let v0 = f.dfg.block_params(entry)[0];
    let na: rustc_hash::FxHashSet<_> = [v0].into_iter().collect();
    assert_eq!(pliron_clif_opt::domstore::run(&mut f, &cfg, &na), 0);
}
