//! `PLIRON_LOADPRE_BACKEDGE_DOM=1`: when load PRE considers inserting a
//! compensating load on a loop back edge `p -> b` (`b` dominates `p`),
//! require the original load's block `lb` to dominate `p`.
//!
//! Without this guard, an upward climb from a conditional branch inside a
//! loop (e.g. `pulldown_cmark::parse::scan_containers`'s `tag == 27` arm)
//! reaches the loop header `b`, sees the location available on the branch's
//! own back edge, and inserts a compensating load on the sibling bypass
//! back edge that never executed the load at all — turning a 0-load hot
//! path into a 1-load-per-iteration path with extra loop-carried pressure.
//! Loads in the loop header itself (`lb == b`) dominate every back edge
//! and remain eligible.

use cranelift_codegen::ir::{Block, Function, Inst, Opcode};
use rustc_hash::{FxHashMap, FxHashSet};

/// Loop header `block1` dispatches to either a rare branch `block2` (which
/// loads and updates `v1+8`) or a hot bypass back edge `block3` (which never
/// touches `v1+8`).
const BYPASS_SRC: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v10 = iconst.i64 0
    v11 = icmp eq v0, v10
    brif v11, block4(v10), block1(v10)
block1(v4: i64):
    v5 = icmp eq v4, v2
    brif v5, block2, block3
block2:
    v6 = load.i64 notrap v1+8
    v12 = iconst.i64 1
    v7 = iadd v6, v12
    store.i64 notrap v7, v1+8
    v8 = iadd v4, v12
    v9 = icmp ult v8, v0
    brif v9, block1(v8), block4(v8)
block3:
    v13 = iconst.i64 1
    v14 = iadd v4, v13
    v15 = icmp ult v14, v0
    brif v15, block1(v14), block4(v14)
block4(v16: i64):
    return v16
}";

/// Load in the loop header `block1` itself: `block1` dominates every back
/// edge (`block2` and `block3`), so `LOADPRE` may still PRE `v1+8` at
/// `block1` when `block2` keeps it available and `block3` clobbers it.
const HEADER_SRC: &str = "function %g(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = iconst.i64 0
    v11 = load.i64 notrap v1+8
    jump block1(v10, v11)
block1(v4: i64, v5: i64):
    v6 = load.i64 notrap v1+8
    v7 = iadd v5, v6
    v8 = icmp eq v4, v2
    brif v8, block2, block3
block2:
    v12 = iconst.i64 1
    v13 = iadd v4, v12
    v14 = icmp ult v13, v0
    brif v14, block1(v13, v7), block4(v7)
block3:
    store.i64 notrap v4, v3
    v15 = iconst.i64 1
    v16 = iadd v4, v15
    v17 = icmp ult v16, v0
    brif v17, block1(v16, v7), block4(v7)
block4(v18: i64):
    return v18
}";

fn field_loads(f: &Function) -> Vec<(Block, Inst)> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b).map(move |i| (b, i)))
        .filter(|&(_, i)| {
            f.dfg.insts[i].opcode() == Opcode::Load
                && f.dfg.display_inst(i).to_string().contains("v1+8")
        })
        .collect()
}

fn run_loadfwd(src: &str) -> (Function, Function) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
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
    (before, f)
}

#[test]
fn no_compensating_load_on_bypass_back_edge() {
    if std::env::var_os("PLIRON_LOADPRE_BACKEDGE_DOM").is_none() {
        unsafe { std::env::set_var("PLIRON_LOADPRE_BACKEDGE_DOM", "1") };
    }
    let (before, f) = run_loadfwd(BYPASS_SRC);
    let blocks: Vec<Block> = field_loads(&f).iter().map(|&(b, _)| b).collect();
    // Bypass back edge (block3) and entry preheader (block0) must not get
    // compensating loads for conditional block2's load.
    assert!(
        !blocks.contains(&Block::from_u32(3)),
        "compensating load inserted on bypass back edge block3: {blocks:?}\n{}",
        f.display()
    );
    assert!(
        !blocks.contains(&Block::from_u32(0)),
        "compensating load hoisted into entry block0: {blocks:?}\n{}",
        f.display()
    );
    assert_eq!(
        f.dfg.num_block_params(Block::from_u32(1)),
        1,
        "loop header gained extra carried param:\n{}",
        f.display()
    );
    let cfg = pliron_clif_opt::diffcheck::Config {
        trials: 64,
        ..Default::default()
    };
    if let Err(m) = pliron_clif_opt::diffcheck::check(
        &before,
        &f,
        &pliron_clif_opt::diffcheck::Facts::default(),
        &cfg,
    ) {
        panic!("{m}\n{}", f.display());
    }

    // Positive control: a load in the loop header itself (`block1`) dominates
    // every back edge, so PRE still eliminates the header load and inserts a
    // compensating reload only on the clobbering back edge (`block3`).
    let (hbefore, hf) = run_loadfwd(HEADER_SRC);
    let hblocks: Vec<Block> = field_loads(&hf).iter().map(|&(b, _)| b).collect();
    assert!(
        !hblocks.contains(&Block::from_u32(1)),
        "header load should still be PRE-eliminated when lb == header: {hblocks:?}\n{}",
        hf.display()
    );
    assert_eq!(
        hf.dfg.num_block_params(Block::from_u32(1)),
        3,
        "header should still carry PRE param:\n{}",
        hf.display()
    );
    if let Err(m) = pliron_clif_opt::diffcheck::check(
        &hbefore,
        &hf,
        &pliron_clif_opt::diffcheck::Facts::default(),
        &cfg,
    ) {
        panic!("{m}\n{}", hf.display());
    }
}
