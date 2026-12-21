//! Vendored Cranelift's `analysis_memo` reuses the last CFG, domtree and
//! loop analysis a thread computed when the next `compute` sees the same
//! edges. Every reuse must equal a fresh computation: each case below runs
//! a sequence on one thread (so the memo hits or must refuse) and compares
//! what the analyses answer with the same computation on a new thread,
//! whose memo is empty.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, Function};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use cranelift_codegen::entity::EntityRef;

/// A loop whose header branches to the body or the exit; the body splits
/// and both arms come back. `{A}`/`{B}` are the header's two targets, so
/// swapping them keeps the sorted edge set and changes only its order.
const SRC: &str = "function %f(i32) -> i32 {
block0(v0: i32):
    jump block1(v0)
block1(v1: i32):
    brif v1, {A}, {B}
block2:
    v2 = iconst.i32 1
    v3 = isub v1, v2
    brif v3, block3, block4
block3:
    jump block1(v3)
block4:
    jump block1(v2)
block5:
    return v1
}";

fn func(a: &str, b: &str) -> Function {
    let src = SRC.replace("{A}", a).replace("{B}", b);
    cranelift_reader::parse_functions(&src).unwrap().remove(0)
}

/// Everything the three analyses answer about every block.
fn snap(f: &Function, cfg: &ControlFlowGraph, dt: &DominatorTree, la: Option<&LoopAnalysis>) -> String {
    let mut s = String::new();
    for i in 0..f.dfg.num_blocks() {
        let b = Block::new(i);
        let succs: Vec<_> = cfg.succ_iter(b).collect();
        let preds: Vec<_> = cfg.pred_iter(b).map(|p| (p.block, p.inst)).collect();
        s += &format!("{b}: succ {succs:?} pred {preds:?} idom {:?}", dt.idom(b));
        if let Some(la) = la {
            s += &format!(" loop {:?} level {}", la.innermost_loop(b), la.loop_level(b).level());
        }
        s += "\n";
    }
    s += &format!("postorder {:?}\n", dt.cfg_postorder());
    if let Some(la) = la {
        for lp in la.loops() {
            s += &format!("{lp:?}: header {} parent {:?}\n", la.loop_header(lp), la.loop_parent(lp));
        }
    }
    s
}

fn all(f: &Function) -> String {
    let cfg = ControlFlowGraph::with_function(f);
    let dt = DominatorTree::with_function(f, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(f, &cfg, &dt);
    snap(f, &cfg, &dt, Some(&la))
}

/// `run` on a thread of its own: an empty memo.
fn fresh<F: FnOnce() -> String + Send + 'static>(run: F) -> String {
    std::thread::spawn(run).join().unwrap()
}

#[test]
fn reuse_equals_fresh() {
    let f1 = func("block2", "block5");
    let f2 = func("block5", "block2");
    let want1 = fresh(|| all(&func("block2", "block5")));
    let want2 = fresh(|| all(&func("block5", "block2")));
    assert_ne!(want1, want2, "the swap must be visible");

    // A miss fills the memo, the same edges hit it, the swapped order
    // misses, and going back misses again (one entry).
    assert_eq!(all(&f1), want1);
    assert_eq!(all(&f1), want1);
    assert_eq!(all(&f2), want2);
    assert_eq!(all(&f1), want1);

    // A domtree asked with a CFG of `f1` for the edited `f2`: today's
    // answer mixes `f2`'s successors with `f1`'s predecessors; the memo,
    // which holds `f1`'s tree, must not answer.
    let stale = || {
        let f1 = func("block2", "block5");
        let f2 = func("block5", "block2");
        let cfg = ControlFlowGraph::with_function(&f1);
        let dt = DominatorTree::with_function(&f2, &cfg);
        snap(&f2, &cfg, &dt, None)
    };
    let want = fresh(stale);
    all(&f1);
    assert_eq!(stale(), want);

    // A CFG patched by `recompute_block` is no longer the memo's.
    let patched = || {
        let f1 = func("block2", "block5");
        let f2 = func("block5", "block2");
        let mut cfg = ControlFlowGraph::with_function(&f1);
        cfg.recompute_block(&f2, Block::new(1));
        let dt = DominatorTree::with_function(&f2, &cfg);
        let mut la = LoopAnalysis::new();
        la.compute(&f2, &cfg, &dt);
        snap(&f2, &cfg, &dt, Some(&la))
    };
    let want = fresh(patched);
    all(&f1);
    assert_eq!(patched(), want);
    assert_eq!(patched(), want2);
}
