//! licm `PLIRON_LICM_PHB=1`: on a loop whose entry edge ends in a
//! non-`jump` terminator, hoists land in a fresh split-edge preheader
//! `nb` before its `jump`. `inv` without the knob tests only
//! `dt.dominates(def, pinst)`, which a value placed in `nb` (after
//! `pinst`) can never satisfy, so dependent hoists stall behind the
//! first instruction that moved — an `iconst` leaves, the `iadd` on it
//! stays, and the `readonly can_move` load on the `iadd` stays with it.
//! PikeVM `search_imp`'s per-position `input.get_earliest()` flag was
//! the instance: egraph remat'd `v2+40` next to the load inside the
//! per-position loop and licm could never carry the chain out.

use cranelift_codegen::ir::{Block, Function, Opcode, Value};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};

// block1 is the loop; its only entry is block0's `brif`, so every hoist
// goes through a split edge. `v0` is a `noalias` read-only struct: the
// `v0+40` flag load is loop-invariant through `iconst` -> `iadd`.
const SRC: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = icmp ult v1, v0
    brif v2, block1(v1), block3
block1(v3: i64):
    v10 = iconst.i64 40
    v11 = iadd.i64 v0, v10
    v12 = load.i8 notrap readonly can_move v11
    v13 = uextend.i64 v12
    v14 = iadd v13, v3
    v15 = icmp ult v14, v1
    brif v15, block1(v14), block3
block3:
    v16 = iconst.i64 0
    return v16
}";

fn run_licm(f: &mut Function) {
    let v0 = Value::from_u32(0);
    let noalias: FxHashSet<Value> = [v0].into_iter().collect();
    let deref: FxHashMap<Value, (u64, bool)> = [(v0, (48, false))].into_iter().collect();
    pliron_clif_opt::licm::run(
        f,
        &mut Analysis::default(),
        &noalias,
        &FxHashSet::default(),
        &deref,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        false,
        false,
    );
}

#[test]
fn split_edge_entry_carries_dependent_hoists() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_LICM_PHB", "1") };
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    run_licm(&mut f);
    let body_loads = f
        .layout
        .block_insts(Block::from_u32(1))
        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::Load)
        .count();
    assert_eq!(body_loads, 0, "load chain did not leave the loop\n{}", f.display());
}
