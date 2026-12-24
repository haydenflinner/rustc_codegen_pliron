//! `PLIRON_LOADPRE_LOOPGUARD=1`: load PRE does not put a compensating load
//! on a loop's back edge for a load behind the loop's exit. The upward
//! climb from the exit block reaches the header, where the field is
//! available on entry and clobbered around the loop; PRE there reloads it
//! on every trip to save the one load after the loop. `sortw`'s
//! `v.reverse(); v.sort_unstable()` reloaded `Vec`'s pointer and length per
//! swap, and the two loop-carried values kept loopvec off the loop.

use cranelift_codegen::ir::{Block, Function, Inst, Opcode};
use rustc_hash::{FxHashMap, FxHashSet};

const SRC: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v1+8
    v10 = iconst.i64 0
    jump block1(v10)
block1(v4: i64):
    v5 = icmp ult v4, v0
    brif v5, block2, block3
block2:
    v11 = iconst.i64 3
    v12 = ishl v4, v11
    v13 = iadd v3, v12
    store.i64 notrap v4, v13
    store.i64 notrap v4, v2
    v14 = iconst.i64 1
    v6 = iadd v4, v14
    jump block1(v6)
block3:
    v7 = load.i64 notrap v1+8
    return v7
}";

fn field_loads(f: &Function) -> Vec<(Block, Inst)> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b).map(move |i| (b, i)))
        .filter(|&(_, i)| {
            f.dfg.insts[i].opcode() == Opcode::Load && f.dfg.display_inst(i).to_string().contains("v1+8")
        })
        .collect()
}

#[test]
fn no_back_edge_reload_for_a_load_after_the_loop() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_LOADPRE_LOOPGUARD", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    let v1 = cranelift_codegen::ir::Value::from_u32(1);
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&f);
    let pf = pliron_clif_opt::proots::facts_cfg(&f, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    let deref: FxHashMap<_, (u64, bool)> = [(v1, (16, true))].into_iter().collect();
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
    let blocks: Vec<Block> = field_loads(&f).iter().map(|&(b, _)| b).collect();
    assert!(!blocks.contains(&Block::from_u32(2)), "reload in the loop: {blocks:?}\n{}", f.display());
    assert_eq!(f.dfg.num_block_params(Block::from_u32(1)), 1, "{}", f.display());
    let cfg = pliron_clif_opt::diffcheck::Config { trials: 64, ..Default::default() };
    if let Err(m) = pliron_clif_opt::diffcheck::check(&before, &f, &pliron_clif_opt::diffcheck::Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}
