/*
 * Released under the terms of the Apache 2.0 license with LLVM
 * exception. See `LICENSE` for details.
 */

//! Lightweight CFG analyses.

use crate::alloc::vec::Vec;

use crate::{
    domtree, postorder, Block, Function, Inst, MachineEnv, ProgPoint, RegAllocError, RegClass,
    VecExt,
};
use smallvec::{smallvec, SmallVec};

#[derive(Debug, Default)]
pub struct CFGInfoCtx {
    visited: Vec<bool>,
    backedge: Vec<u32>,
}

#[derive(Debug, Default)]
pub struct CFGInfo {
    /// Postorder traversal of blocks.
    pub postorder: Vec<Block>,
    /// For each instruction, the block it belongs to.
    pub insn_block: Vec<Block>,
    /// For each block, the first instruction.
    pub block_entry: Vec<ProgPoint>,
    /// For each block, the last instruction.
    pub block_exit: Vec<ProgPoint>,
    /// For each block, what is the approximate loop depth?
    ///
    /// This measure is fully precise iff the input CFG is reducible
    /// and blocks are in RPO, so that loop backedges are precisely
    /// those whose block target indices are less than their source
    /// indices. Otherwise, it will be approximate, but should still
    /// be usable for heuristic purposes.
    pub approx_loop_depth: Vec<u32>,
    /// Whether each block is cold.
    pub cold: Vec<bool>,
    /// Is any block cold?
    pub any_cold: bool,
    /// PLIRON: back edges `(header, source)` by block index (dominance-checked
    /// under `PLIRON_RA2_LOOPDEPTH=1`), for `PLIRON_RA2_LOOPSPLIT`'s
    /// innermost-cycle split.
    pub back_edges: Vec<(u32, u32)>,
    /// PLIRON: per block, the shortest back edge `(header, source)` whose
    /// block span covers it (`(u32::MAX, _)` when none), so a split looks a
    /// use's innermost cycle up in O(1).
    pub innermost_cycle: Vec<(u32, u32)>,
    /// PLIRON: per block, the spill-weight hot bonus (`1000 * 4^depth`, or
    /// under `PLIRON_RA2_FREQ` the frontend's block frequency scaled; see
    /// `init`).
    pub hot_bonus: Vec<f32>,
    /// PLIRON: the frequency mode used to compute `hot_bonus`.
    pub freq_mode: u8,
}

impl CFGInfo {
    pub fn new<F: Function>(f: &F) -> Result<Self, RegAllocError> {
        let mut ctx = CFGInfoCtx::default();
        let mut this = Self::default();
        this.init(f, &mut ctx, freq_mode(u32::MAX))?;
        Ok(this)
    }

    pub fn init<F: Function>(
        &mut self,
        f: &F,
        ctx: &mut CFGInfoCtx,
        mode: u8,
    ) -> Result<(), RegAllocError> {
        let nb = f.num_blocks();
        self.freq_mode = mode;

        postorder::calculate(
            nb,
            f.entry_block(),
            &mut ctx.visited,
            &mut self.postorder,
            |block| f.block_succs(block),
        )?;

        // PLIRON: upstream 0.15.3 removed the always-on CFG domtree as a
        // compile-time win. LOOPDEPTH is opt-in, so recompute that tree only
        // when its dominance-checked back-edge test is enabled; the default
        // allocator keeps upstream's cheaper CFG construction.
        let true_back = loopdepth_on();
        let mut domtree = Vec::new();
        if true_back {
            let mut block_to_rpo = Vec::new();
            domtree::calculate(
                nb,
                |block| f.block_preds(block),
                &self.postorder,
                &mut block_to_rpo,
                &mut domtree,
                f.entry_block(),
            );
        }

        let insn_block = self.insn_block.repopulate(f.num_insts(), Block::invalid());
        let block_entry = self
            .block_entry
            .repopulate(nb, ProgPoint::before(Inst::invalid()));
        let block_exit = self
            .block_exit
            .repopulate(nb, ProgPoint::before(Inst::invalid()));
        let (backedge_in, backedge_out) = ctx.backedge.repopulate(nb * 2, 0).split_at_mut(nb);
        let cold = self.cold.repopulate(nb, false);
        let mut any_cold = false;
        let mut back_edges = core::mem::take(&mut self.back_edges);
        back_edges.clear();

        for block in 0..f.num_blocks() {
            let block = Block::new(block);
            for inst in f.block_insns(block).iter() {
                insn_block[inst.index()] = block;
            }
            block_entry[block.index()] = ProgPoint::before(f.block_insns(block).first());
            block_exit[block.index()] = ProgPoint::after(f.block_insns(block).last());
            let block_is_cold = f.is_block_cold(block);
            cold[block.index()] = block_is_cold;
            any_cold |= block_is_cold;

            // Check critical edge condition: if there is more than
            // one predecessor, each must have only one successor
            // (this block).
            let preds = f.block_preds(block).len() + if block == f.entry_block() { 1 } else { 0 };
            if preds > 1 {
                for &pred in f.block_preds(block) {
                    let succs = f.block_succs(pred).len();
                    if succs > 1 {
                        return Err(RegAllocError::CritEdge(pred, block));
                    }
                }
            }

            // Check branch-arg condition: if any successors have more
            // than one predecessor (given above, there will only be
            // one such successor), then the last instruction of this
            // block (the branch) cannot have any args other than the
            // blockparams.
            let mut require_no_branch_args = false;
            for &succ in f.block_succs(block) {
                let preds = f.block_preds(succ).len() + if succ == f.entry_block() { 1 } else { 0 };
                if preds > 1 {
                    require_no_branch_args = true;
                    break;
                }
            }
            if require_no_branch_args {
                let last = f.block_insns(block).last();
                if !f.inst_operands(last).is_empty() {
                    return Err(RegAllocError::DisallowedBranchArg(last));
                }
            }

            // PLIRON `PLIRON_RA2_LOOPDEPTH=1`: only an edge to a block that
            // dominates its source is a loop back edge. Cranelift lays cold
            // blocks out last, and a cold path rejoining the hot code earlier
            // looked like a back edge: regex's `next_state` reached "depth"
            // 12, every use weight saturated at the bundle cap, and ties
            // decided which hot value kept a register.
            for &succ in f.block_succs(block) {
                if succ.index() <= block.index()
                    && (!true_back || domtree::dominates(&domtree[..], succ, block))
                {
                    backedge_in[succ.index()] += 1;
                    backedge_out[block.index()] += 1;
                    back_edges.push((succ.index() as u32, block.index() as u32));
                }
            }
        }

        self.any_cold = any_cold;

        // Shortest spans first; each block takes the first span covering
        // it. `next` skips filled blocks (path-halving union-find), so the
        // whole fill is near-linear in blocks plus back edges.
        let mut ic = core::mem::take(&mut self.innermost_cycle);
        ic.clear();
        ic.resize(nb, (u32::MAX, 0));
        if !back_edges.is_empty() {
            let mut order: Vec<(u32, u32)> = back_edges.clone();
            order.sort_by_key(|&(h, u)| u - h);
            let mut next: Vec<u32> = (0..=nb as u32).collect();
            fn find(next: &mut [u32], mut x: u32) -> u32 {
                while next[x as usize] != x {
                    let p = next[x as usize];
                    next[x as usize] = next[p as usize];
                    x = p;
                }
                x
            }
            for (h, u) in order {
                let mut b = find(&mut next, h);
                while b <= u {
                    ic[b as usize] = (h, u);
                    next[b as usize] = b + 1;
                    b = find(&mut next, b + 1);
                }
            }
        }
        self.innermost_cycle = ic;
        self.back_edges = back_edges;
        let approx_loop_depth = self.approx_loop_depth.cleared();
        let mut backedge_stack: SmallVec<[u32; 4]> = smallvec![];
        let mut cur_depth = 0;
        for block in 0..nb {
            if backedge_in[block] > 0 {
                cur_depth += 1;
                backedge_stack.push(backedge_in[block]);
            }

            approx_loop_depth.push(cur_depth);

            while backedge_stack.len() > 0 && backedge_out[block] > 0 {
                backedge_out[block] -= 1;
                *backedge_stack.last_mut().unwrap() -= 1;
                if *backedge_stack.last().unwrap() == 0 {
                    cur_depth -= 1;
                    backedge_stack.pop();
                }
            }
        }

        // PLIRON `PLIRON_RA2_FREQ` (mode 3 the default, the others opt-in): the
        // spill-weight hot bonus
        // per block comes from the frontend's block frequencies (Cranelift's
        // placement probabilities: ~32x per loop level, cold paths far below
        // the entry) instead of `1000 * 4^depth`. Mode 1 uses the frequency
        // as is; mode 2 maps it onto the depth scale (`freq^0.4`: 4x per
        // 32x), so only the shape changes. A block without a frequency
        // keeps the depth bonus.
        // Modes 3 and 4 normalize by the function's hottest block (the
        // entry can be nearly the coldest: a fast-path return before a
        // cold slow path with loops), map it to the depth scale's top
        // (`1000 * 4^6`), and multiply the def/constraint bonuses in
        // (`spill_weight_from_hot`), so the relative structure inside a
        // cold region survives; 3 uses the frequency as is, 4 its square
        // root.
        // Mode 5 ("demote only") keeps the depth scale and additive bonuses
        // and lets the frequency only lower a block: `by_depth * fr / max`
        // where `max` is the hottest block at the same depth, floored at
        // 1/64. A loop never rises above `4x` its surroundings (the 32x
        // the static model assumes was wrong for regex's short
        // instruction-list loops: mode 3 spilled the state pointer out of
        // the straight-line code around them), but a cold arm inside a
        // loop or a cold tail of the function still drops below its peers.
        let mode = self.freq_mode;
        let hot_bonus = self.hot_bonus.cleared();
        let mut max_fr: f32 = 0.0;
        let mut max_at_depth = [0.0f32; 11];
        if mode >= 3 {
            for block in 0..nb {
                if let Some(fr) = f.block_hotness(Block::new(block)) {
                    if fr.is_finite() && fr > max_fr {
                        max_fr = fr;
                    }
                    let d = core::cmp::min(10, approx_loop_depth[block] as usize);
                    if fr.is_finite() && fr > max_at_depth[d] {
                        max_at_depth[d] = fr;
                    }
                }
            }
        }
        for block in 0..nb {
            let depth = if cold[block] {
                0
            } else {
                core::cmp::min(10, approx_loop_depth[block] as usize)
            };
            let by_depth: f32 = (0..depth).fold(1000.0, |a, _| a * 4.0);
            let bonus = match f.block_hotness(Block::new(block)) {
                Some(fr) if mode == 5 && max_at_depth[depth] > 0.0 => {
                    let rel = if fr.is_finite() { (fr / max_at_depth[depth]).clamp(1.0 / 64.0, 1.0) } else { 1.0 };
                    by_depth * rel
                }
                Some(fr) if (mode == 3 || mode == 4) && max_fr > 0.0 => hot_bonus_normalized(mode, fr, max_fr),
                Some(fr) if mode == 1 || mode == 2 => hot_bonus_from_freq(mode, fr),
                _ => by_depth,
            };
            hot_bonus.push(bonus);
        }

        Ok(())
    }

    /// The loop depth to use when weighing spill costs in `block`.
    ///
    /// Cold blocks are weighted as if they were outside of every loop, so that
    /// their uses don't make hot code pay to keep values in registers.
    pub fn spill_weight_loop_depth(&self, block: Block) -> u32 {
        if self.cold[block.index()] {
            0
        } else {
            self.approx_loop_depth[block.index()]
        }
    }

    /// Whether this allocation's frequency mode multiplies def/constraint
    /// bonuses into the hot bonus (modes 3/4) rather than adding them.
    pub(crate) fn freq_multiplicative(&self) -> bool {
        matches!(self.freq_mode, 3 | 4)
    }
}

/// PLIRON: allocatable integer registers in a machine environment. x64's
/// SysV environment has at most 15 (nine preferred plus rbx/rbp/r12-r15);
/// aarch64 has roughly twice that. The count is an ISA-shape fact, not a
/// register-name dependency.
pub(crate) fn allocatable_int_regs(env: &MachineEnv) -> u32 {
    let class = RegClass::Int as usize;
    (env.preferred_regs_by_class[class] | env.non_preferred_regs_by_class[class]).len()
}

/// PLIRON: the default frequency mode for a register-file size. x64 has
/// less than half aarch64's integer register file, so overvaluing the
/// static loop-trip guess is especially expensive there: normalized mode 3
/// can spill straight-line/incoming state to protect values inside short
/// loops. The demote-only mode keeps the depth scale as an upper bound and
/// uses frequency only to discount cold or less frequent blocks. The x64
/// spillbench result is documented in the patch notes; aarch64 keeps mode
/// 3, where mode 5 was previously measured slower head-to-head.
fn default_freq_mode(int_regs: u32) -> u8 {
    if int_regs <= 16 { 5 } else { 3 }
}

pub(crate) fn freq_mode_for_env(env: &MachineEnv) -> u8 {
    freq_mode(allocatable_int_regs(env))
}

/// PLIRON: `PLIRON_RA2_FREQ=0..5`: block-frequency spill weights (see
/// `CFGInfo::hot_bonus`). Unset = 5 on x64-sized register files and 3 on
/// larger ones; `=0` restores the depth-only weights; an explicit value
/// always overrides the register-file default.
fn freq_mode(int_regs: u32) -> u8 {
    #[cfg(feature = "std")]
    {
        static MODE: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
        let explicit = *MODE.get_or_init(|| {
            std::env::var("PLIRON_RA2_FREQ").ok().and_then(|v| v.parse().ok())
        });
        explicit.unwrap_or_else(|| default_freq_mode(int_regs))
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = int_regs;
        0
    }
}

/// PLIRON: the hot bonus for a block of frequency `fr` (entry = 1).
#[cfg(feature = "std")]
fn hot_bonus_from_freq(mode: u8, fr: f32) -> f32 {
    let fr = if fr.is_finite() { fr.clamp(1.0 / 64.0, 1_048_576.0) } else { 1.0 };
    match mode {
        1 => 1000.0 * fr,
        _ => 1000.0 * fr.powf(0.4),
    }
}
#[cfg(not(feature = "std"))]
fn hot_bonus_from_freq(_mode: u8, _fr: f32) -> f32 {
    1000.0
}

/// PLIRON: modes 3/4: `fr / max` mapped onto `[1, 1000 * 4^6]`.
#[cfg(feature = "std")]
fn hot_bonus_normalized(mode: u8, fr: f32, max_fr: f32) -> f32 {
    let rel = if fr.is_finite() { (fr / max_fr).clamp(0.0, 1.0) } else { 0.0 };
    let rel = if mode == 4 { rel.sqrt() } else { rel };
    (rel * 4_096_000.0).max(1.0)
}
#[cfg(not(feature = "std"))]
fn hot_bonus_normalized(_mode: u8, _fr: f32, _max_fr: f32) -> f32 {
    1000.0
}

/// PLIRON: `PLIRON_RA2_LOOPDEPTH=1` (opt-in): dominance-checked back edges
/// for `approx_loop_depth`.
fn loopdepth_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("PLIRON_RA2_LOOPDEPTH").as_deref() == Ok("1"))
    }
    #[cfg(not(feature = "std"))]
    false
}

#[cfg(test)]
mod tests {
    use super::{allocatable_int_regs, default_freq_mode};
    use crate::alloc::vec::Vec;
    use crate::{MachineEnv, PReg, PRegSet, RegClass};

    fn env_with_int_regs(n: usize) -> MachineEnv {
        let mut ints = PRegSet::empty();
        for i in 0..n {
            ints.add(PReg::new(i, RegClass::Int));
        }
        MachineEnv {
            preferred_regs_by_class: [ints, PRegSet::empty(), PRegSet::empty()],
            non_preferred_regs_by_class: [PRegSet::empty(), PRegSet::empty(), PRegSet::empty()],
            scratch_by_class: [None, None, None],
            fixed_stack_slots: Vec::new(),
        }
    }

    #[test]
    fn frequency_default_tracks_integer_register_file_size() {
        assert_eq!(default_freq_mode(15), 5, "x64 SysV uses demote-only");
        assert_eq!(default_freq_mode(16), 5);
        assert_eq!(default_freq_mode(31), 3, "aarch64 keeps normalized mode 3");
        assert_eq!(allocatable_int_regs(&env_with_int_regs(15)), 15);
        assert_eq!(default_freq_mode(allocatable_int_regs(&env_with_int_regs(15))), 5);
        assert_eq!(default_freq_mode(allocatable_int_regs(&env_with_int_regs(31))), 3);
    }
}
