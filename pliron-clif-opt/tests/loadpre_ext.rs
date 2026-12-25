//! `PLIRON_LOADPRE_EXT=1`: load PRE answers an extending load (`uloadN`,
//! `sloadN`) from the narrow value it tracks for the location. fdeflate's
//! `write_bits` reads `self.nbits` (a `u8` field) as `load.i8` for
//! `self.nbits += n` and as `uload8.i64` for `bits << self.nbits`; PRE gave
//! the plain load a loop-header parameter, and the extending one, which
//! comes first in the body, stayed a load on every trip. Here the field
//! is loaded ahead of the loop (available on every edge into the header);
//! `loadpre_ext_edge.rs` is `=2`'s edge PRE.

use cranelift_codegen::ir::{Block, Function, Opcode};
use rustc_hash::{FxHashMap, FxHashSet};

const SRC: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0+32
    v8 = load.i8 notrap v0+40
    v9 = uextend.i64 v8
    v10 = iconst.i64 0
    jump block1(v10, v3)
block1(v4: i64, v5: i64):
    v20 = uload8.i64 notrap v0+40
    v21 = ishl v1, v20
    v22 = bor v5, v21
    store.i64 notrap v22, v0+32
    v23 = sload8.i64 notrap v0+40
    v24 = iadd v22, v23
    v25 = load.i8 notrap v0+40
    v26 = iconst.i8 5
    v27 = iadd v25, v26
    store.i8 notrap v27, v0+40
    v14 = iconst.i64 1
    v6 = iadd v4, v14
    v7 = icmp ult v6, v2
    brif v7, block1(v6, v24), block2
block2:
    v30 = iadd v24, v9
    return v30
}";

fn ext_loads(f: &Function, b: Block) -> usize {
    f.layout
        .block_insts(b)
        .filter(|&i| matches!(f.dfg.insts[i].opcode(), Opcode::Uload8 | Opcode::Sload8 | Opcode::Load))
        .filter(|&i| f.dfg.display_inst(i).to_string().contains("v0+40"))
        .count()
}

#[test]
fn extending_loads_of_a_loop_carried_field_read_the_header_parameter() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_LOADPRE_EXT", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    let v0 = cranelift_codegen::ir::Value::from_u32(0);
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&f);
    let pf = pliron_clif_opt::proots::facts_cfg(&f, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    let deref: FxHashMap<_, (u64, bool)> = [(v0, (48, true))].into_iter().collect();
    pliron_clif_opt::loadfwd::run_deref(
        &mut f,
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
        &deref,
        None,
    );
    assert_eq!(ext_loads(&f, Block::from_u32(1)), 0, "field still loaded in the loop:\n{}", f.display());
    let cfg = pliron_clif_opt::diffcheck::Config { trials: 64, ..Default::default() };
    if let Err(m) = pliron_clif_opt::diffcheck::check(&before, &f, &pliron_clif_opt::diffcheck::Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}
