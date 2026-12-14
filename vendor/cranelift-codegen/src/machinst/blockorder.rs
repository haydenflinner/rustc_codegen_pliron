//! Computation of basic block order in emitted code.
//!
//! This module handles the translation from CLIF BBs to VCode BBs.
//!
//! The basic idea is that we compute a sequence of "lowered blocks" that
//! correspond to one or more blocks in the graph: (CLIF CFG) `union` (implicit
//! block on *every* edge). Conceptually, the lowering pipeline wants to insert
//! moves for phi-nodes on every block-to-block transfer; these blocks always
//! conceptually exist, but may be merged with an "original" CLIF block (and
//! hence not actually exist; this is equivalent to inserting the blocks only on
//! critical edges).
//!
//! In other words, starting from a CFG like this (where each "CLIF block" and
//! "(edge N->M)" is a separate basic block):
//!
//! ```plain
//!
//!              CLIF block 0
//!               /           \
//!       (edge 0->1)         (edge 0->2)
//!              |                |
//!       CLIF block 1         CLIF block 2
//!              \                /
//!           (edge 1->3)   (edge 2->3)
//!                   \      /
//!                 CLIF block 3
//! ```
//!
//! We can produce a CFG of lowered blocks like so:
//!
//! ```plain
//!            +--------------+
//!            | CLIF block 0 |
//!            +--------------+
//!               /           \
//!     +--------------+     +--------------+
//!     | (edge 0->1)  |     | (edge 0->2)  |
//!     | CLIF block 1 |     | CLIF block 2 |
//!     | (edge 1->3)  |     | (edge 2->3)  |
//!     +--------------+     +--------------+
//!                \           /
//!                 \         /
//!                +------------+
//!                |CLIF block 3|
//!                +------------+
//! ```
//!
//! Each `LoweredBlock` names just an original CLIF block, or just an edge block.
//!
//! To compute this lowering, we do a DFS over the CLIF-plus-edge-block graph
//! (never actually materialized, just defined by a "successors" function), and
//! compute the reverse postorder.
//!
//! This algorithm isn't perfect w.r.t. generated code quality: we don't, for
//! example, consider any information about whether edge blocks will actually
//! have content, because this computation happens as part of lowering *before*
//! regalloc, and regalloc may or may not insert moves/spills/reloads on any
//! particular edge. But it works relatively well and is conceptually simple.
//! Furthermore, the [MachBuffer] machine-code sink performs final peephole-like
//! branch editing that in practice elides empty blocks and simplifies some of
//! the other redundancies that this scheme produces.

use crate::dominator_tree::DominatorTree;
use crate::entity::SecondaryMap;
use crate::inst_predicates::visit_block_succs;
use crate::ir::{Block, BlockArg, Function, Inst, Opcode};
use crate::{FxHashMap, FxHashSet};
use crate::{machinst::*, trace};

/// Mapping from CLIF BBs to VCode BBs.
#[derive(Debug)]
pub struct BlockLoweringOrder {
    /// Lowered blocks, in BlockIndex order. Each block is some combination of
    /// (i) a CLIF block, and (ii) inserted crit-edge blocks before or after;
    /// see [LoweredBlock] for details.
    lowered_order: Vec<LoweredBlock>,
    /// BlockIndex values for successors for all lowered blocks, indexing `lowered_order`.
    lowered_succ_indices: Vec<BlockIndex>,
    /// Ranges in `lowered_succ_indices` giving the successor lists for each lowered
    /// block. Indexed by lowering-order index (`BlockIndex`).
    lowered_succ_ranges: Vec<(Option<Inst>, core::ops::Range<usize>)>,
    /// BlockIndex for each original Block.
    blockindex_by_block: SecondaryMap<Block, BlockIndex>,
    /// Cold blocks. These blocks are not reordered in the
    /// `lowered_order` above; the lowered order must respect RPO
    /// (uses after defs) in order for lowering to be
    /// correct. Instead, this set is used to provide `is_cold()`,
    /// which is used by VCode emission to sink the blocks at the last
    /// moment (when we actually emit bytes into the MachBuffer).
    cold_blocks: FxHashSet<BlockIndex>,
    /// PLIRON: (block, successor index) pairs the CLIF marked unlikely
    /// (`Layout::unlikely_arm`), for emission-time placement.
    unlikely_succs: FxHashSet<(BlockIndex, usize)>,
    /// PLIRON (`PLIRON_PLACE_EQPROB`, default on, `=0` off): unhinted
    /// `var1 == var2` (`>= 16`-bit non-constant integers) equality arms,
    /// weighted below loop-exit / back-edge / explicit hint rules in
    /// `placement::analyze`.
    eq_unlikely_succs: FxHashSet<(BlockIndex, usize)>,
    /// PLIRON: profile count per lowered block (`Layout::prof_count` of
    /// its CLIF block; none for critical-edge blocks).
    prof_counts: Vec<Option<u64>>,
    /// PLIRON: targets of true dominance back-edges (loop headers, and
    /// the critical-edge blocks materialized for such edges). Edges
    /// that merely point backward in emission order — e.g. merge
    /// blocks pulled early by hot-path chaining — are excluded so
    /// their padding doesn't execute on the fallthrough path.
    back_edge_targets: FxHashSet<BlockIndex>,
    /// Lowered blocks that are indirect branch targets.
    indirect_branch_targets: FxHashSet<BlockIndex>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoweredBlock {
    /// Block in original CLIF.
    Orig {
        /// Original CLIF block.
        block: Block,
    },

    /// Critical edge between two CLIF blocks.
    CriticalEdge {
        /// The predecessor block.
        pred: Block,

        /// The successor block.
        succ: Block,

        /// The index of this branch in the successor edges from `pred`, following the same
        /// indexing order as `inst_predicates::visit_block_succs`. This is used to distinguish
        /// multiple edges between the same CLIF blocks.
        succ_idx: u32,
    },
}

impl LoweredBlock {
    /// Unwrap an `Orig` block.
    pub fn orig_block(&self) -> Option<Block> {
        match self {
            &LoweredBlock::Orig { block } => Some(block),
            &LoweredBlock::CriticalEdge { .. } => None,
        }
    }

    /// The associated in-edge predecessor, if this is a critical edge.
    #[cfg(test)]
    pub fn in_edge(&self) -> Option<Block> {
        match self {
            &LoweredBlock::CriticalEdge { pred, .. } => Some(pred),
            &LoweredBlock::Orig { .. } => None,
        }
    }

    /// The associated out-edge successor, if this is a critical edge.
    #[cfg(test)]
    pub fn out_edge(&self) -> Option<Block> {
        match self {
            &LoweredBlock::CriticalEdge { succ, .. } => Some(succ),
            &LoweredBlock::Orig { .. } => None,
        }
    }
}

impl BlockLoweringOrder {
    /// Compute and return a lowered block order for `f`.
    pub fn new(
        f: &Function,
        domtree: &DominatorTree,
        ctrl_plane: &mut ControlPlane,
    ) -> BlockLoweringOrder {
        trace!("BlockLoweringOrder: function body {:?}", f);

        // Step 1: compute the in-edge and out-edge count of every block.
        let mut block_in_count = SecondaryMap::with_default(0);
        let mut block_out_count = SecondaryMap::with_default(0);
        // PLIRON: predecessor lists for the chained-order loop heuristic.
        let mut block_preds: SecondaryMap<Block, SmallVec<[Block; 4]>> =
            SecondaryMap::with_default(SmallVec::new());

        // Block successors are stored as `LoweredBlocks` to simplify the construction of
        // `lowered_succs` in the final result. Initially, all entries are `Orig` values, and are
        // updated to be `CriticalEdge` when those cases are identified in step 2 below.
        let mut block_succs: SmallVec<[LoweredBlock; 128]> = SmallVec::new();
        let mut block_succ_range = SecondaryMap::with_default(0..0);

        let mut indirect_branch_target_clif_blocks = FxHashSet::default();

        for block in f.layout.blocks() {
            let start = block_succs.len();
            visit_block_succs(f, block, |_, succ, is_indirect| {
                block_out_count[block] += 1;
                block_in_count[succ] += 1;
                block_preds[succ].push(block);
                block_succs.push(LoweredBlock::Orig { block: succ });

                if is_indirect {
                    indirect_branch_target_clif_blocks.insert(succ);
                }
            });

            // Ensure that blocks terminated by br_table instructions
            // with an empty jump table are still treated like
            // conditional blocks from the point of view of critical
            // edge splitting. Also do the same for TryCall and
            // TryCallIndirect: we cannot have edge moves before the
            // branch, even if they have empty handler tables and thus
            // would otherwise have only one successor.
            if let Some(inst) = f.layout.last_inst(block) {
                match f.dfg.insts[inst].opcode() {
                    Opcode::BrTable | Opcode::TryCall | Opcode::TryCallIndirect => {
                        block_out_count[block] = block_out_count[block].max(2);
                    }
                    _ => {}
                }
            }

            let end = block_succs.len();
            block_succ_range[block] = start..end;
        }

        // Step 2: walk the postorder from the domtree in reverse to produce our desired node
        // lowering order, identifying critical edges to split along the way.

        // PLIRON: walk a chained order instead of plain RPO. The
        // domtree's `.rev()` DFS heuristic posts a brif's *second*
        // successor first, which lands its subtree at the far end of
        // the emitted order — in rustc-style dispatch code
        // (`brif unusual, common`) that's the hot edge, so every
        // iteration pays an unconditional branch. Instead, start
        // chains at RPO positions and greedily extend each block with
        // its preferred fallthrough successor: a non-cold forward edge
        // whose idom dominates-or-equals this block (preserving the
        // dominator-before-block property lowering relies on),
        // preferring merge points — dispatch preds converge on the hot
        // continuation. `PLIRON_BCHAIN=0` disables.
        static BCHAIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let bchain = *BCHAIN
            .get_or_init(|| std::env::var("PLIRON_BCHAIN").map_or(true, |v| v != "0"));

        static BCHAIN_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let bchain_debug =
            *BCHAIN_DEBUG.get_or_init(|| std::env::var_os("PLIRON_BCHAIN_DEBUG").is_some());

        let mut orig_order: Vec<Block> = Vec::new();
        if bchain {
            let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
            // PLIRON: a block whose own terminator reaches a dominator is
            // a loop latch — preferring it as the fallthrough puts the
            // loop's hot spine on the not-taken side of the brif, so an
            // iteration pays only the latch's own back-edge branch.
            let mut is_latch = SecondaryMap::with_default(false);
            for &block in &rpo {
                let range = block_succ_range[block].clone();
                is_latch[block] = block_succs[range]
                    .iter()
                    .any(|lb| domtree.block_dominates(lb.orig_block().unwrap(), block));
            }
            // PLIRON (`PLIRON_LOOPFT=0` disables): a succ that can
            // reach a back-edge latch keeps the function's loop work
            // on the straight-line fetch path — a leaf/return arm
            // gets out-of-lined instead. On recursive hot loops the
            // alternative is a taken front-end redirect per
            // non-leaf call (~1.4x on fib where the leaf arm is the
            // *less* dynamic-work arm but won the in-count tie).
            let loopft = std::env::var("PLIRON_LOOPFT").as_deref() != Ok("0");
            let mut reaches_latch = SecondaryMap::with_default(false);
            if loopft {
                let mut stack: Vec<Block> = Vec::new();
                for &block in &rpo {
                    if is_latch[block] {
                        reaches_latch[block] = true;
                        stack.push(block);
                    }
                }
                while let Some(b) = stack.pop() {
                    for &p in &block_preds[b] {
                        if !reaches_latch[p] {
                            reaches_latch[p] = true;
                            stack.push(p);
                        }
                    }
                }
            }
            let mut best_succ = SecondaryMap::with_default(
                crate::packed_option::PackedOption::<Block>::default(),
            );
            // PLIRON (`PLIRON_CHAINJOIN=0` disables): when two of a
            // brif's successors form a diamond — the join's other
            // predecessor is the sibling arm — prefer the arm over the
            // join despite its lower in-count. Emitting `block, arm,
            // join` makes *both* edges fallthrough (the arm's closing
            // jump included); emitting `block, join, ..., arm` forces
            // two taken branches on every trip through the arm —
            // `iter().filter`'s keep-block landed out-of-line, costing
            // a `ja`+`jmp` per kept element in `iterw`.
            // Read per function so tests can toggle it within one
            // process.
            let chainjoin = std::env::var("PLIRON_CHAINJOIN").as_deref() != Ok("0");
            for &block in &rpo {
                let range = block_succ_range[block].clone();
                let mut pick: Option<Block> = None;
                let mut pick_in = 0;
                let mut pick_rank = 0;
                let mut pick_latch = false;
                let mut pick_reach = false;
                let mut pick_njoin = false;
                for lb in &block_succs[range] {
                    let succ = lb.orig_block().unwrap();
                    if f.is_effectively_cold(succ) || domtree.block_dominates(succ, block) {
                        continue;
                    }
                    let idom = match domtree.idom(succ) {
                        Some(d) if domtree.block_dominates(d, block) => d,
                        _ => continue,
                    };
                    // Succ preference, highest first:
                    // - a succ that dominates a predecessor of `block` is
                    //   on a cycle back to it — the loop body past a head's
                    //   exit check. `brif done, exit-merge, continue`
                    //   should fall through to the body, not the exit.
                    // - a domtree child — a continuation only reachable
                    //   through this block, including merges fully inside
                    //   its region (dispatch preds converge on the hot
                    //   continuation).
                    // - a shared merge whose region extends outside
                    //   `block`'s subtree — adjacent only as a last resort;
                    //   pulling it in scatters the region.
                    // In-count breaks ties within a class, and a latch
                    // beats a non-latch of the same count.
                    // PLIRON_CHAINJOIN: `succ` is a diamond join when a
                    // sibling successor `p` of `block` also jumps to it
                    // — but only when that sibling is itself a viable
                    // chain target (non-cold, not a back edge, idom
                    // reachable); with a cold arm the join is the real
                    // continuation and stays preferred.
                    let djoin = chainjoin
                        && block_preds[succ].iter().any(|&p| {
                            p != block
                                && block_succs[block_succ_range[block].clone()]
                                    .iter()
                                    .any(|lb| lb.orig_block() == Some(p))
                                && !f.is_effectively_cold(p)
                                && !domtree.block_dominates(p, block)
                                && domtree
                                    .idom(p)
                                    .is_some_and(|d| domtree.block_dominates(d, block))
                        });
                    // The rank-2 loop-spine bonus ("dominates a
                    // predecessor of `block`") applies to a diamond join
                    // too — every trip around the loop flows through
                    // it — but placing the arm between `block` and the
                    // join keeps the spine contiguous anyway, so the
                    // join must not outrank the arm on it.
                    let rank = if djoin {
                        // Cap, don't promote: an outside-region merge
                        // stays rank 0.
                        1.min(
                            if block_preds[block]
                                .iter()
                                .any(|&p| domtree.block_dominates(succ, p))
                            {
                                2
                            } else if idom == block {
                                1
                            } else {
                                0
                            },
                        )
                    } else if block_preds[block]
                        .iter()
                        .any(|&p| domtree.block_dominates(succ, p))
                    {
                        2
                    } else if idom == block {
                        1
                    } else {
                        0
                    };
                    let latch = is_latch[succ];
                    let reach = reaches_latch[succ];
                    let njoin = !djoin;
                    if pick.is_none()
                        || rank > pick_rank
                        || (rank == pick_rank
                            && ((latch && !pick_latch)
                                || (latch == pick_latch
                                    && ((reach && !pick_reach)
                                        || (reach == pick_reach
                                            && ((njoin && !pick_njoin)
                                                || (njoin == pick_njoin
                                                    && block_in_count[succ] >= pick_in)))))))
                    {
                        pick = Some(succ);
                        pick_in = block_in_count[succ];
                        pick_rank = rank;
                        pick_latch = latch;
                        pick_reach = reach;
                        pick_njoin = njoin;
                    }
                }
                if let Some(s) = pick {
                    best_succ[block] = s.into();
                    if bchain_debug {
                        eprintln!(
                            "bchain {} {block}: pick {s} rank={pick_rank} latch={pick_latch} in={pick_in}",
                            f.name
                        );
                    }
                }
            }
            let mut emitted = FxHashSet::default();
            // PLIRON (`PLIRON_LOOPCHAIN=1`, opt-in): a loop's chains stay
            // together. Chains start at RPO positions, so a loop body
            // chain that RPO reaches after the loop's exit blocks was laid
            // out behind them, and a value split at a call in an exit
            // block took its second register over that loop body too (the
            // linear ranges cover every block after the split): lol_html's
            // `tag_name_state` copied its input slice to `x4`/`x5` and back
            // on every byte. After a chain inside a loop, the loop's
            // remaining chains follow (in RPO, inner loops first), then
            // the enclosing loop's, before anything outside.
            static LOOPCHAIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            static EXITLAST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let loopchain =
                *LOOPCHAIN.get_or_init(|| std::env::var("PLIRON_LOOPCHAIN").as_deref() == Ok("1"));
            // Emits the chain from `start`; returns its last block.
            let emit_chain = |start: Block, emitted: &mut FxHashSet<Block>, orig_order: &mut Vec<Block>| -> Block {
                let mut cur = start;
                let mut last = start;
                while emitted.insert(cur) {
                    orig_order.push(cur);
                    last = cur;
                    cur = match best_succ[cur].expand() {
                        Some(next) => next,
                        None => break,
                    };
                }
                last
            };
            if loopchain {
                let cfg = crate::flowgraph::ControlFlowGraph::with_function(f);
                let mut la = crate::loop_analysis::LoopAnalysis::new();
                la.compute(f, &cfg, domtree);
                // Per loop, its blocks (inner loops' included) in RPO.
                let mut queue: FxHashMap<crate::loop_analysis::Loop, (Vec<Block>, usize)> = FxHashMap::default();
                for &b in &rpo {
                    let mut l = la.innermost_loop(b);
                    while let Some(x) = l {
                        queue.entry(x).or_default().0.push(b);
                        l = la.loop_parent(x);
                    }
                }
                let nest = |b: Block, above: Option<crate::loop_analysis::Loop>| {
                    // Loops of `b` strictly inside `above`, outermost first.
                    let mut v: SmallVec<[crate::loop_analysis::Loop; 4]> = SmallVec::new();
                    let mut l = la.innermost_loop(b);
                    while let Some(x) = l {
                        if Some(x) == above {
                            break;
                        }
                        v.push(x);
                        l = la.loop_parent(x);
                    }
                    v.reverse();
                    v
                };
                let mut stack: Vec<crate::loop_analysis::Loop> = Vec::new();
                for &block in &rpo {
                    if emitted.contains(&block) {
                        continue;
                    }
                    let last = emit_chain(block, &mut emitted, &mut orig_order);
                    stack.extend(nest(last, None));
                    while let Some(&l) = stack.last() {
                        let (q, c) = queue.get_mut(&l).unwrap();
                        while *c < q.len() && emitted.contains(&q[*c]) {
                            *c += 1;
                        }
                        if *c == q.len() {
                            stack.pop();
                            continue;
                        }
                        let nb = q[*c];
                        *c += 1;
                        let last = emit_chain(nb, &mut emitted, &mut orig_order);
                        // The chain may leave `l`: only loops inside `l` that
                        // its last block is in.
                        if la.is_in_loop(last, l) {
                            stack.extend(nest(last, Some(l)));
                        }
                    }
                }
            } else if *EXITLAST.get_or_init(|| std::env::var("PLIRON_EXITLAST").as_deref() == Ok("1")) {
                // PLIRON (`PLIRON_EXITLAST=1`, opt-in): a chain that starts
                // outside every loop and ends in a function exit (`return`,
                // `return_call`, a trap) goes after everything else, so it
                // does not separate a loop's chains (the narrow form of
                // `PLIRON_LOOPCHAIN`). Only a chain none of whose blocks
                // dominates a block outside it, so the dominator-first order
                // lowering relies on holds (deferring others broke SSA in
                // `dtoa_short::restrict_prec`).
                let cfg = crate::flowgraph::ControlFlowGraph::with_function(f);
                let mut la = crate::loop_analysis::LoopAnalysis::new();
                la.compute(f, &cfg, domtree);
                let exits = |b: Block| -> bool {
                    let Some(t) = f.layout.last_inst(b) else { return false };
                    let op = f.dfg.insts[t].opcode();
                    op.is_return() || op == crate::ir::Opcode::ReturnCall
                        || op == crate::ir::Opcode::ReturnCallIndirect || op.is_terminator() && op.can_trap() && !op.is_branch()
                };
                // Deferred chains, blocks in order. They are claimed at
                // once (in `emitted`), so no later chain flows into one of
                // their blocks ahead of its dominator.
                let mut deferred: Vec<Block> = Vec::new();
                // Loops whose header is placed and some block is not: an
                // exit chain placed now would split such a loop's body.
                let mut remaining: FxHashMap<crate::loop_analysis::Loop, u32> = FxHashMap::default();
                for &b in &rpo {
                    let mut l = la.innermost_loop(b);
                    while let Some(x) = l {
                        *remaining.entry(x).or_default() += 1;
                        l = la.loop_parent(x);
                    }
                }
                let mut open: u32 = 0;
                let mut placed = 0usize;
                let note = |order: &[Block], placed: &mut usize, remaining: &mut FxHashMap<crate::loop_analysis::Loop, u32>, open: &mut u32| {
                    for &b in &order[*placed..] {
                        if let Some(h) = la.is_loop_header(b) {
                            if remaining[&h] > 0 {
                                *open += 1;
                            }
                        }
                        let mut l = la.innermost_loop(b);
                        while let Some(x) = l {
                            let r = remaining.get_mut(&x).unwrap();
                            *r -= 1;
                            // The header precedes its body, so a loop that
                            // empties here was counted open at its header.
                            if *r == 0 {
                                *open -= 1;
                            }
                            l = la.loop_parent(x);
                        }
                    }
                    *placed = order.len();
                };
                for &block in &rpo {
                    if emitted.contains(&block) {
                        continue;
                    }
                    // Walk the would-be chain without emitting it.
                    let mut cur = block;
                    let mut last = block;
                    let mut seen: SmallVec<[Block; 8]> = SmallVec::new();
                    while !emitted.contains(&cur) && !seen.contains(&cur) && seen.len() < 64 {
                        seen.push(cur);
                        last = cur;
                        match best_succ[cur].expand() {
                            Some(n) => cur = n,
                            None => break,
                        }
                    }
                    // Deferring must keep every block after its
                    // dominator: no block of the chain may dominate a
                    // block outside it.
                    let closed = seen.iter().all(|&c| domtree.children(c).all(|k| seen.contains(&k)));
                    let whole = !best_succ[last].expand().is_some_and(|n| !emitted.contains(&n) && !seen.contains(&n));
                    if open > 0 && la.innermost_loop(block).is_none() && exits(last) && closed && whole && !orig_order.is_empty() {
                        for &c in &seen {
                            emitted.insert(c);
                            deferred.push(c);
                        }
                        continue;
                    }
                    let _ = emit_chain(block, &mut emitted, &mut orig_order);
                    note(&orig_order, &mut placed, &mut remaining, &mut open);
                }
                orig_order.extend(deferred);
            } else {
                for &block in &rpo {
                    let _ = emit_chain(block, &mut emitted, &mut orig_order);
                }
            }
        } else {
            orig_order.extend(domtree.cfg_rpo().copied());
        }

        let mut lowered_order = Vec::new();
        let mut blockindex_by_block = SecondaryMap::with_default(BlockIndex::invalid());
        for &block in &orig_order {
            let idx = BlockIndex::new(lowered_order.len());
            lowered_order.push(LoweredBlock::Orig { block });
            blockindex_by_block[block] = idx;

            if block_out_count[block] > 1 {
                let range = block_succ_range[block].clone();

                // If chaos-mode is enabled in the control plane, iterate over
                // the successors in an arbitrary order, which should have no
                // impact on correctness. The order of the blocks is generally
                // relevant: Uses must be seen before defs for dead-code
                // elimination.
                let succs = ctrl_plane.shuffled(block_succs[range].iter_mut().enumerate());

                // PLIRON: `br_table` entries that pass the same block call
                // (same target, same args) share one split-edge block
                // instead of one identical `mov*; b` block each. The
                // duplicates' table entries point at the shared block; its
                // jump takes the first entry's args (equal by construction).
                // `Lower::lower_branch_blockparam_args` keeps the vcode CFG
                // free of the repeated successor. `PLIRON_EDGEDEDUP` (default on).
                let dedup_dests = if edge_dedup_enabled() {
                    f.layout.last_inst(block).and_then(|inst| {
                        let data = &f.dfg.insts[inst];
                        (data.opcode() == Opcode::BrTable).then(|| {
                            data.branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                        })
                    })
                } else {
                    None
                };
                let mut seen_calls: FxHashMap<(Block, SmallVec<[BlockArg; 4]>), LoweredBlock> =
                    FxHashMap::default();

                for (succ_ix, lb) in succs {
                    let succ = lb.orig_block().unwrap();
                    if block_in_count[succ] > 1 {
                        // Mutate the successor to be a critical edge, as `block` has multiple
                        // edges leaving it, and `succ` has multiple edges entering it.
                        let edge = LoweredBlock::CriticalEdge {
                            pred: block,
                            succ,
                            succ_idx: succ_ix as u32,
                        };
                        if let Some(dests) = dedup_dests {
                            let call = &dests[succ_ix];
                            let pool = &f.dfg.value_lists;
                            debug_assert_eq!(call.block(pool), succ);
                            let key = (succ, call.args(pool).collect());
                            if let Some(&shared) = seen_calls.get(&key) {
                                *lb = shared;
                                continue;
                            }
                            seen_calls.insert(key, edge);
                        }
                        *lb = edge;
                        lowered_order.push(*lb);
                    }
                }
            }
        }

        let lb_to_bindex = FxHashMap::from_iter(
            lowered_order
                .iter()
                .enumerate()
                .map(|(i, &lb)| (lb, BlockIndex::new(i))),
        );

        // Step 3: build the successor tables given the lowering order. We can't perform this step
        // during the creation of `lowering_order`, as we need `lb_to_bindex` to be fully populated
        // first.
        let mut lowered_succ_indices = Vec::new();
        let mut cold_blocks = FxHashSet::default();
        let mut unlikely_succs = FxHashSet::default();
        let mut eq_unlikely_succs = FxHashSet::default();
        let prof_counts: Vec<Option<u64>> = lowered_order
            .iter()
            .map(|lb| match lb {
                &LoweredBlock::Orig { block } => f.layout.prof_count(block).map(|c| c.min(u64::MAX - 1)),
                // A critical-edge block runs exactly as often as its edge:
                // `u64::MAX` tells the frequency estimator to look through
                // it to its successor. (A real block without a count gets
                // no such treatment: its count is simply unknown.)
                _ => Some(u64::MAX),
            })
            .collect();
        let mut indirect_branch_targets = FxHashSet::default();
        let mut back_edge_targets = FxHashSet::default();
        let lowered_succ_ranges =
            Vec::from_iter(lowered_order.iter().enumerate().map(|(ix, lb)| {
                let bindex = BlockIndex::new(ix);
                let start = lowered_succ_indices.len();
                let opt_inst = match lb {
                    // Block successors are pulled directly over, as they'll have been mutated when
                    // determining the block order already.
                    &LoweredBlock::Orig { block } => {
                        let range = block_succ_range[block].clone();
                        lowered_succ_indices.extend(block_succs[range].iter().map(|lb| {
                            // PLIRON: tag dominance back-edge targets —
                            // the succ's CLIF block dominates this pred.
                            let s = match lb {
                                LoweredBlock::Orig { block: s } => *s,
                                LoweredBlock::CriticalEdge { succ, .. } => *succ,
                            };
                            if domtree.block_dominates(s, block) {
                                back_edge_targets.insert(lb_to_bindex[lb]);
                            }
                            lb_to_bindex[lb]
                        }));

                        if f.is_effectively_cold(block) {
                            cold_blocks.insert(bindex);
                        }
                        if let Some(arm) = f.layout.unlikely_arm(block) {
                            unlikely_succs.insert((bindex, arm as usize));
                        } else if let Some(arm) = infer_var_eq_arm(f, block) {
                            eq_unlikely_succs.insert((bindex, arm));
                        }

                        if indirect_branch_target_clif_blocks.contains(&block) {
                            indirect_branch_targets.insert(bindex);
                        }

                        let last = f.layout.last_inst(block).unwrap();
                        let opcode = f.dfg.insts[last].opcode();

                        assert!(opcode.is_terminator());

                        opcode.is_branch().then_some(last)
                    }

                    // Critical edges won't have successor information in block_succ_range, but
                    // they only have a single known successor to record anyway.
                    &LoweredBlock::CriticalEdge { pred, succ, .. } => {
                        let succ_index = lb_to_bindex[&LoweredBlock::Orig { block: succ }];
                        lowered_succ_indices.push(succ_index);
                        if domtree.block_dominates(succ, pred) {
                            back_edge_targets.insert(succ_index);
                        }

                        // Edges inherit indirect branch and cold block metadata from their
                        // successor.

                        if f.is_effectively_cold(succ) {
                            cold_blocks.insert(bindex);
                        }

                        if indirect_branch_target_clif_blocks.contains(&succ) {
                            indirect_branch_targets.insert(bindex);
                        }

                        None
                    }
                };
                let end = lowered_succ_indices.len();
                (opt_inst, start..end)
            }));

        let result = BlockLoweringOrder {
            lowered_order,
            lowered_succ_indices,
            lowered_succ_ranges,
            blockindex_by_block,
            cold_blocks,
            unlikely_succs,
            eq_unlikely_succs,
            prof_counts,
            back_edge_targets,
            indirect_branch_targets,
        };

        trace!("BlockLoweringOrder: {:#?}", result);
        result
    }

    /// Get the lowered order of blocks.
    pub fn lowered_order(&self) -> &[LoweredBlock] {
        &self.lowered_order[..]
    }

    /// Get the BlockIndex, if any, for a given Block.
    ///
    /// The result will be `None` if the given Block is unreachable
    /// (and thus does not appear in the lowered order).
    pub fn lowered_index_for_block(&self, block: Block) -> Option<BlockIndex> {
        let idx = self.blockindex_by_block[block];
        if idx.is_valid() { Some(idx) } else { None }
    }

    /// Get the successor indices for a lowered block.
    pub fn succ_indices(&self, block: BlockIndex) -> (Option<Inst>, &[BlockIndex]) {
        let (opt_inst, range) = &self.lowered_succ_ranges[block.index()];
        (*opt_inst, &self.lowered_succ_indices[range.clone()])
    }

    /// Determine whether the given lowered-block index is cold.
    pub fn is_cold(&self, block: BlockIndex) -> bool {
        self.cold_blocks.contains(&block)
    }

    /// PLIRON: the block's profile count, if recorded.
    pub fn prof_count(&self, block: BlockIndex) -> Option<u64> {
        self.prof_counts.get(block.index()).copied().flatten()
    }

    /// PLIRON: is successor `idx` of `block` hinted unlikely?
    pub fn is_unlikely_succ(&self, block: BlockIndex, idx: usize) -> bool {
        self.unlikely_succs.contains(&(block, idx))
    }

    /// PLIRON: is successor `idx` of `block` an unhinted `var1 == var2`
    /// (`>= 16`-bit non-constant integer) equality arm?
    pub fn is_eq_unlikely_succ(&self, block: BlockIndex, idx: usize) -> bool {
        self.eq_unlikely_succs.contains(&(block, idx))
    }

    /// PLIRON: whether the given lowered-block index is the target of
    /// a dominance back-edge (a loop header, or the critical-edge
    /// block materialized for such an edge).
    pub fn is_back_edge_target(&self, block: BlockIndex) -> bool {
        self.back_edge_targets.contains(&block)
    }

    /// Determine whether the given lowered block index is an indirect branch
    /// target.
    pub fn is_indirect_branch_target(&self, block: BlockIndex) -> bool {
        self.indirect_branch_targets.contains(&block)
    }
}

fn place_eqprob_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_PLACE_EQPROB").as_deref() != Ok("0"))
}

fn infer_var_eq_arm(f: &Function, block: Block) -> Option<usize> {
    use crate::ir::condcodes::IntCC;
    use crate::ir::InstructionData;

    if !place_eqprob_enabled() {
        return None;
    }
    let last = f.layout.last_inst(block)?;
    let InstructionData::Brif {
        arg,
        blocks: [b0, b1],
        ..
    } = f.dfg.insts[last]
    else {
        return None;
    };
    if b0.block(&f.dfg.value_lists) == b1.block(&f.dfg.value_lists) {
        return None;
    }
    let cond = f.dfg.resolve_aliases(arg);
    let cmp_inst = f.dfg.value_def(cond).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: cc,
        args: [lhs, rhs],
    } = f.dfg.insts[cmp_inst]
    else {
        return None;
    };
    let arm = match cc {
        IntCC::Equal => 0usize,
        IntCC::NotEqual => 1usize,
        _ => return None,
    };
    let unwrap_ext = |v: crate::ir::Value| -> crate::ir::Value {
        let mut cur = f.dfg.resolve_aliases(v);
        if let Some(i) = f.dfg.value_def(cur).inst()
            && let InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::Sextend,
                arg: inner,
            } = f.dfg.insts[i]
        {
            cur = f.dfg.resolve_aliases(inner);
        }
        cur
    };
    let u_lhs = unwrap_ext(lhs);
    let u_rhs = unwrap_ext(rhs);
    if u_lhs == u_rhs {
        return None;
    }
    let lty = f.dfg.value_type(u_lhs);
    let rty = f.dfg.value_type(u_rhs);
    if !lty.is_int() || !rty.is_int() || lty.bits() < 16 || rty.bits() < 16 {
        return None;
    }
    let is_const = |v: crate::ir::Value| -> bool {
        f.dfg
            .value_def(v)
            .inst()
            .is_some_and(|i| f.dfg.insts[i].opcode() == Opcode::Iconst)
    };
    if is_const(u_lhs) || is_const(u_rhs) {
        return None;
    }
    Some(arm)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::cursor::{Cursor, FuncCursor};
    use crate::flowgraph::ControlFlowGraph;
    use crate::ir::UserFuncName;
    use crate::ir::types::*;
    use crate::ir::{AbiParam, InstBuilder, Signature};
    use crate::isa::CallConv;

    fn build_test_func(n_blocks: usize, edges: &[(usize, usize)]) -> BlockLoweringOrder {
        assert!(n_blocks > 0);

        let name = UserFuncName::testcase("test0");
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(name, sig);
        let blocks = (0..n_blocks)
            .map(|i| {
                let bb = func.dfg.make_block();
                assert!(bb.as_u32() == i as u32);
                bb
            })
            .collect::<Vec<_>>();

        let arg0 = func.dfg.append_block_param(blocks[0], I32);

        let mut pos = FuncCursor::new(&mut func);

        let mut edge = 0;
        for i in 0..n_blocks {
            pos.insert_block(blocks[i]);
            let mut succs = vec![];
            while edge < edges.len() && edges[edge].0 == i {
                succs.push(edges[edge].1);
                edge += 1;
            }
            if succs.len() == 0 {
                pos.ins().return_(&[arg0]);
            } else if succs.len() == 1 {
                pos.ins().jump(blocks[succs[0]], &[]);
            } else if succs.len() == 2 {
                pos.ins()
                    .brif(arg0, blocks[succs[0]], &[], blocks[succs[1]], &[]);
            } else {
                panic!("Too many successors");
            }
        }

        let mut cfg = ControlFlowGraph::new();
        cfg.compute(&func);
        let dom_tree = DominatorTree::with_function(&func, &cfg);

        BlockLoweringOrder::new(&func, &dom_tree, &mut Default::default())
    }

    #[test]
    fn test_blockorder_diamond() {
        let order = build_test_func(4, &[(0, 1), (0, 2), (1, 3), (2, 3)]);

        // This test case doesn't need to introduce any critical edges, as all regalloc allocations
        // can sit on either the entry or exit of blocks 1 and 2.
        assert_eq!(order.lowered_order.len(), 4);
    }

    #[test]
    fn test_blockorder_critedge() {
        //            0
        //          /   \
        //         1     2
        //        /  \     \
        //       3    4    |
        //       |\  _|____|
        //       | \/ |
        //       | /\ |
        //       5    6
        //
        // (3 -> 5, and 3 -> 6 are critical edges and must be split)
        //
        let order = build_test_func(
            7,
            &[
                (0, 1),
                (0, 2),
                (1, 3),
                (1, 4),
                (2, 5),
                (3, 5),
                (3, 6),
                (4, 6),
            ],
        );

        assert_eq!(order.lowered_order.len(), 9);
        println!("ordered = {:?}", order.lowered_order);

        // block 0
        assert_eq!(order.lowered_order[0].orig_block().unwrap().as_u32(), 0);
        assert!(order.lowered_order[0].in_edge().is_none());
        assert!(order.lowered_order[0].out_edge().is_none());

        // block 2
        assert_eq!(order.lowered_order[1].orig_block().unwrap().as_u32(), 2);
        assert!(order.lowered_order[1].in_edge().is_none());
        assert!(order.lowered_order[1].out_edge().is_none());

        // block 1
        assert_eq!(order.lowered_order[2].orig_block().unwrap().as_u32(), 1);
        assert!(order.lowered_order[2].in_edge().is_none());
        assert!(order.lowered_order[2].out_edge().is_none());

        // block 4
        assert_eq!(order.lowered_order[3].orig_block().unwrap().as_u32(), 4);
        assert!(order.lowered_order[3].in_edge().is_none());
        assert!(order.lowered_order[3].out_edge().is_none());

        // block 3
        assert_eq!(order.lowered_order[4].orig_block().unwrap().as_u32(), 3);
        assert!(order.lowered_order[4].in_edge().is_none());
        assert!(order.lowered_order[4].out_edge().is_none());

        // critical edge 3 -> 5
        assert!(order.lowered_order[5].orig_block().is_none());
        assert_eq!(order.lowered_order[5].in_edge().unwrap().as_u32(), 3);
        assert_eq!(order.lowered_order[5].out_edge().unwrap().as_u32(), 5);

        // critical edge 3 -> 6
        assert!(order.lowered_order[6].orig_block().is_none());
        assert_eq!(order.lowered_order[6].in_edge().unwrap().as_u32(), 3);
        assert_eq!(order.lowered_order[6].out_edge().unwrap().as_u32(), 6);

        // block 6
        assert_eq!(order.lowered_order[7].orig_block().unwrap().as_u32(), 6);
        assert!(order.lowered_order[7].in_edge().is_none());
        assert!(order.lowered_order[7].out_edge().is_none());

        // block 5
        assert_eq!(order.lowered_order[8].orig_block().unwrap().as_u32(), 5);
        assert!(order.lowered_order[8].in_edge().is_none());
        assert!(order.lowered_order[8].out_edge().is_none());
    }
}

/// PLIRON: `PLIRON_EDGEDEDUP` (default on; `=0` off) shares one split-edge
/// block among the `br_table` entries that pass the same block call.
pub(crate) fn edge_dedup_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PLIRON_EDGEDEDUP").as_deref() != Ok("0"))
}
