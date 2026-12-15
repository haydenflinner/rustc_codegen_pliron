//! PLIRON `PLIRON_RA2_HOLEVICT` (default on, `=0` off): give a loop's own values a
//! register by cutting a hole in a value that only passes through the loop.
//!
//! Eviction compares use densities. A value used all over a big function
//! outweighs the few values of a small inner loop it is merely live across,
//! so the loop's values lose every register, are split down to per-use
//! reloads and the loop carries its state through the stack (miniz_oxide's
//! match-length loop in `compress_inner`: counter, cursor and both loaded
//! words on `[rsp]`, six stack accesses an iteration). The region splitter
//! cannot help: it places the *losing* bundle, and no register is free in
//! any block of the loop. LLVM gets out of it from the other side: the
//! through value is split around the loop (one store before, one reload
//! after) and the loop keeps the register.
//!
//! Here, when a bundle that lies inside one small cycle is about to be
//! split, each register is probed once more. A register qualifies when
//! everything in the way is a bundle with no use anywhere in the cycle that
//! starts before it. Such a bundle is taken off the register and split at
//! the cycle's entry; the ordinary trim sends the stretch up to its next
//! use, which is past the cycle, to the spill bundle, and both pieces are
//! requeued with the register as their hint. The loop bundle then takes the
//! register. It is done only when the loop bundle's use weight is at least
//! `PLIRON_RA2_HOLEVICT_RATIO` (2) times the moves on the cycle's entry and
//! exit edges, per bundle cut.
//!
//! Termination: a cut bundle's pieces do not overlap the cycle, so they
//! cannot take the register back, and a spillset is cut at most
//! `PLIRON_RA2_HOLEVICT_PER` (2) times. The cut does not count against the
//! spillset's ordinary split budget (a through value must not end up as
//! per-use minimal bundles for having made room twice).

use super::{
    spill_weight_from_hot, AllocRegResult, Env, LiveBundleIndex, LiveBundleVec, LiveRangeKey,
    PRegIndex, RegTraversalIter,
};
use crate::{Allocation, Block, Function, OperandConstraint, PReg, ProgPoint, RegClass};
use smallvec::SmallVec;

impl<'a, F: Function> Env<'a, F> {
    /// Does `bundle` have a use at a point in `[from, to)`?
    fn bundle_has_use_in(&self, bundle: LiveBundleIndex, from: ProgPoint, to: ProgPoint) -> bool {
        let ranges = &self.ctx.bundles[bundle].ranges;
        let first = ranges.partition_point(|e| e.range.to <= from);
        for entry in &ranges[first..] {
            if entry.range.from >= to {
                break;
            }
            let uses = &self.ctx.ranges[entry.index].uses;
            let i = uses.partition_point(|u| u.pos < from);
            if i < uses.len() && uses[i].pos < to {
                return true;
            }
        }
        false
    }

    /// Try to free a register for `bundle` over the cycle it lies in (see
    /// the module comment). Returns true when `bundle` was allocated.
    pub(crate) fn try_hole_evict(
        &mut self,
        bundle: LiveBundleIndex,
        class: RegClass,
        hint: PReg,
        scratch: &mut LiveBundleVec,
    ) -> bool {
        if self.ctx.bundles[bundle].limit.is_some()
            || self.ctx.bundles[bundle].cached_fixed()
            || self.ctx.bundles[bundle].cached_stack()
            || self.minimal_bundle(bundle)
            || self.ctx.bundles[bundle].ranges.is_empty()
        {
            return false;
        }
        let b_from = self.ctx.bundles[bundle].ranges.first().unwrap().range.from;
        let b_to = self.ctx.bundles[bundle].ranges.last().unwrap().range.to;

        // The cycle: the shortest one around any use, as the loop split
        // picks it; the bundle must lie inside it.
        let (cs, ce, h, u, benefit) = {
            let cfg = &self.ctx.cfginfo;
            let mut best: Option<(u32, u32)> = None;
            let mut benefit = 0.0f32;
            for entry in &self.ctx.bundles[bundle].ranges {
                let r = &self.ctx.ranges[entry.index];
                benefit += r.uses_spill_weight().to_f32();
                for us in &r.uses {
                    let ub = cfg.insn_block[us.pos.inst().index()].index();
                    let e = cfg.innermost_cycle[ub];
                    if e.0 != u32::MAX && best.is_none_or(|(bh, bs)| e.1 - e.0 < bs - bh) {
                        best = Some(e);
                    }
                }
            }
            let Some((h, u)) = best else {
                return false;
            };
            let cs = cfg.block_entry[h as usize];
            let ce = cfg.block_exit[u as usize].next();
            if b_from < cs || b_to > ce {
                return false;
            }
            if ce.inst().index() - cs.inst().index() > crate::holevict_max() {
                return false;
            }
            (cs, ce, h as usize, u as usize, benefit)
        };

        // The moves a cut costs: one on every edge into the cycle and one
        // on every edge out of it.
        let hole_cost = {
            let cfg = &self.ctx.cfginfo;
            let mult = cfg.freq_multiplicative();
            let mut cost = 0.0f32;
            for b in h..=u {
                let hb = cfg.hot_bonus[b];
                for &p in self.func.block_preds(Block::new(b)) {
                    if p.index() < h || p.index() > u {
                        let w = hb.min(cfg.hot_bonus[p.index()]);
                        cost += spill_weight_from_hot(OperandConstraint::Reg, w, true, mult).to_f32();
                    }
                }
                for &s in self.func.block_succs(Block::new(b)) {
                    if s.index() < h || s.index() > u {
                        let w = hb.min(cfg.hot_bonus[s.index()]);
                        cost += spill_weight_from_hot(OperandConstraint::Reg, w, true, mult).to_f32();
                    }
                }
            }
            cost
        };
        let ratio = crate::holevict_ratio();
        // Even one cut does not pay.
        if benefit < ratio * hole_cost {
            return false;
        }

        let per = crate::holevict_per();
        let max_splits = crate::max_splits();
        let scan_offset = b_from.inst().index() + bundle.index();
        let mut best: Option<(PReg, SmallVec<[LiveBundleIndex; 4]>)> = None;
        for preg in RegTraversalIter::new(self.env, class, None, hint.as_valid(), scan_offset, None)
        {
            let preg_idx = PRegIndex::new(preg.index());
            match self.try_to_allocate_bundle_to_reg(bundle, preg_idx, None, scratch) {
                AllocRegResult::Allocated(_) => {
                    self.ctx.spillsets[self.ctx.bundles[bundle].spillset].hint = preg;
                    return true;
                }
                AllocRegResult::Conflict(bundles, _) => {
                    if best.as_ref().is_some_and(|(_, set)| set.len() <= bundles.len()) {
                        continue;
                    }
                    if benefit < ratio * hole_cost * bundles.len() as f32 {
                        continue;
                    }
                    let ok = bundles.iter().all(|&c| {
                        let cb = &self.ctx.bundles[c];
                        let ss = &self.ctx.spillsets[cb.spillset];
                        !cb.cached_minimal()
                            && !cb.cached_fixed()
                            && !cb.cached_stack()
                            && cb.limit.is_none()
                            && ss.hole_count < per
                            && ss.splits < max_splits
                            && cb.ranges.first().unwrap().range.from < cs
                            && !self.bundle_has_use_in(c, cs, ce)
                    });
                    if ok {
                        best = Some((preg, bundles.iter().copied().collect()));
                    }
                }
                AllocRegResult::ConflictWithFixed(..) | AllocRegResult::ConflictHighCost => {}
            }
        }
        let Some((preg, set)) = best else {
            return false;
        };

        explain!(
            "  holevict {:?}: cycle blocks {h}..={u}, benefit {benefit} cost {hole_cost} x{}, takes {:?}",
            bundle,
            set.len(),
            preg
        );
        let preg_idx = PRegIndex::new(preg.index());
        for &c in &set {
            explain!("    cut {}", self.explain_bundle(c));
            // Off the register (as `evict_bundle`, without the requeue: the
            // split below queues both pieces).
            self.ctx.bundles[c].allocation = Allocation::none();
            for entry in &self.ctx.bundles[c].ranges {
                self.ctx.pregs[preg_idx.index()]
                    .allocations
                    .btree
                    .remove(&LiveRangeKey::from_range(&entry.range));
            }
            let spillset = self.ctx.bundles[c].spillset;
            self.ctx.looptrim_cut = true;
            self.split_and_requeue_bundle(c, cs, preg, /* trim_ends_into_spill_bundle = */ true);
            self.ctx.looptrim_cut = false;
            let ss = &mut self.ctx.spillsets[spillset];
            ss.splits -= 1;
            ss.hole_count += 1;
            self.ctx.output.stats.evict_bundle_count += 1;
        }
        match self.try_to_allocate_bundle_to_reg(bundle, preg_idx, None, scratch) {
            AllocRegResult::Allocated(_) => {
                self.ctx.spillsets[self.ctx.bundles[bundle].spillset].hint = preg;
                true
            }
            // Cannot happen: every conflicting bundle was cut and its
            // pieces lie outside the cycle. Fall back to the ordinary split.
            _ => false,
        }
    }
}
