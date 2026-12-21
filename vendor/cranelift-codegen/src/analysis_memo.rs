//! PLIRON: reuse of the last CFG, dominator tree and loop analysis
//! computed on this thread when the next `compute` sees the same input.
//!
//! The pliron pipeline builds these analyses about a hundred times per
//! function, most of them in passes that build their own; on the
//! regex-automata and std corpora 71-84% of the builds see a function
//! whose branch edges did not change since the previous build
//! (`docs/history/2026-12-21-shared-analyses-scope.md`). All three are
//! functions of one key: the function's block count, its entry block and
//! the edge list in `visit_block_succs` order (`(block, branch inst,
//! dest)` per layout block; the dominator tree's successor order is the
//! same order, through `branch_destination`). The key is compared
//! exactly, never hashed, so a hit returns what `compute` would have
//! built. Each analysis carries the generation of the key it was built
//! from (`tag`, 0 for none); a domtree is reused only for a CFG of this
//! generation whose function still has the key's edges, and loops only
//! for a CFG and domtree both of this generation. Off switch:
//! `PLIRON_ANMEMO=0`.

use crate::dominator_tree::DominatorTree;
use crate::flowgraph::ControlFlowGraph;
use crate::inst_predicates::visit_block_succs;
use crate::ir::{Block, Function, Inst};
use crate::loop_analysis::LoopAnalysis;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

pub(crate) struct Memo {
    /// Generation of `key`; 0 = no key.
    pub kgen: u64,
    pub nblocks: usize,
    pub entry: Option<Block>,
    pub key: Vec<(Block, Inst, Block)>,
    pub cfg: ControlFlowGraph,
    pub dt: Option<DominatorTree>,
    pub la: Option<LoopAnalysis>,
}

std::thread_local! {
    pub(crate) static MEMO: RefCell<Memo> = RefCell::new(Memo {
        kgen: 0,
        nblocks: 0,
        entry: None,
        key: Vec::new(),
        cfg: ControlFlowGraph::new(),
        dt: None,
        la: None,
    });
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn on() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("PLIRON_ANMEMO").as_deref() != Ok("0"));
    *ON
}

pub(crate) fn next_gen() -> u64 {
    NEXT.with(|n| {
        let g = n.get() + 1;
        n.set(g);
        g
    })
}

/// Whether `func`'s edges, in `visit_block_succs` order, are `key`.
pub(crate) fn edges_are(func: &Function, key: &[(Block, Inst, Block)]) -> bool {
    let mut i = 0usize;
    let mut same = true;
    for block in &func.layout {
        visit_block_succs(func, block, |inst, dest, _| {
            same &= key.get(i) == Some(&(block, inst, dest));
            i += 1;
        });
        if !same {
            return false;
        }
    }
    same && i == key.len()
}
