/*
 * This file was initially derived from the files
 * `js/src/jit/BacktrackingAllocator.h` and
 * `js/src/jit/BacktrackingAllocator.cpp` in Mozilla Firefox, and was
 * originally licensed under the Mozilla Public License 2.0. We
 * subsequently relicensed it to Apache-2.0 WITH LLVM-exception (see
 * https://github.com/bytecodealliance/regalloc2/issues/7).
 *
 * Since the initial port, the design has been substantially evolved
 * and optimized.
 */

//! Main allocation loop that processes bundles.

use super::{
    spill_weight_from_hot, Env, LiveBundleIndex, LiveBundleVec, LiveRangeFlag,
    LiveRangeIndex, LiveRangeKey, LiveRangeList, LiveRangeListEntry, PRegIndex, RegTraversalIter,
    Requirement, SpillSetIndex, SpillWeight, UseList, VRegIndex,
};
use crate::{
    ion::data_structures::{
        CodeRange, Use, BUNDLE_MAX_NORMAL_SPILL_WEIGHT,
        MINIMAL_BUNDLE_SPILL_WEIGHT, MINIMAL_FIXED_BUNDLE_SPILL_WEIGHT,
        MINIMAL_LIMITED_BUNDLE_SPILL_WEIGHT,
    },
    Allocation, Block, Function, Inst, InstPosition, OperandConstraint, OperandKind, PReg,
    ProgPoint, RegAllocError,
};
use core::fmt::Debug;
use smallvec::{smallvec, SmallVec};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllocRegResult<'a> {
    Allocated(Allocation),
    Conflict(&'a [LiveBundleIndex], ProgPoint),
    ConflictWithFixed(u32, ProgPoint),
    ConflictHighCost,
}

/// PLIRON `PLIRON_RA2_LOOPTRIM`: blocks of a trimmed-off region that
/// `looptrim_end` / `looptrim_start` look at; past it the piece is trimmed
/// as before.
const LOOPTRIM_BLOCKS: usize = 256;

impl<'a, F: Function> Env<'a, F> {
    pub fn process_bundles(&mut self) -> Result<(), RegAllocError> {
        while let Some((bundle, hint)) = self.ctx.allocation_queue.pop() {
            self.ctx.output.stats.process_bundle_count += 1;
            self.process_bundle(bundle, hint)?;
        }
        self.ctx.output.stats.final_liverange_count = self.ranges.len();
        self.ctx.output.stats.final_bundle_count = self.bundles.len();
        self.ctx.output.stats.spill_bundle_count = self.spilled_bundles.len();

        Ok(())
    }

    pub fn try_to_allocate_bundle_to_reg<'b>(
        &mut self,
        bundle: LiveBundleIndex,
        reg: PRegIndex,
        // if the max bundle weight in the conflict set exceeds this
        // cost (if provided), just return
        // `AllocRegResult::ConflictHighCost`.
        max_allowable_cost: Option<u32>,
        conflicts: &'b mut LiveBundleVec,
    ) -> AllocRegResult<'b> {
        trace!("try_to_allocate_bundle_to_reg: {:?} -> {:?}", bundle, reg);
        conflicts.clear();
        self.ctx.conflict_set.clear();
        let mut max_conflict_weight = 0;
        // Traverse the BTreeMap in order by requesting the whole
        // range spanned by the bundle and iterating over that
        // concurrently with our ranges. Because our ranges are in
        // order, and the BTreeMap is as well, this allows us to have
        // an overall O(n log n) + O(b) complexity, where the PReg has
        // n current ranges and the bundle has b ranges, rather than
        // O(b * n log n) with the simple probe-for-each-bundle-range
        // approach.
        //
        // Note that the comparator function on a CodeRange tests for
        // *overlap*, so we are checking whether the BTree contains
        // any preg range that *overlaps* with range `range`, not
        // literally the range `range`.
        let bundle_ranges = &self.ctx.bundles[bundle].ranges;
        let from_key = LiveRangeKey::from_range(&CodeRange {
            from: bundle_ranges.first().unwrap().range.from,
            to: bundle_ranges.first().unwrap().range.from,
        });
        let mut preg_range_iter = self.ctx.pregs[reg.index()]
            .allocations
            .btree
            .range(from_key..)
            .peekable();
        trace!(
            "alloc map for {:?} in range {:?}..: {:?}",
            reg,
            from_key,
            self.ctx.pregs[reg.index()].allocations.btree
        );
        let mut first_conflict: Option<ProgPoint> = None;

        'ranges: for entry in bundle_ranges {
            trace!(" -> range LR {:?}: {:?}", entry.index, entry.range);
            let key = LiveRangeKey::from_range(&entry.range);

            let mut skips = 0;
            'alloc: loop {
                trace!("  -> PReg range {:?}", preg_range_iter.peek());

                // Advance our BTree traversal until it is >= this bundle
                // range (i.e., skip PReg allocations in the BTree that
                // are completely before this bundle range).

                if preg_range_iter.peek().is_some() && *preg_range_iter.peek().unwrap().0 < key {
                    trace!(
                        "Skipping PReg range {:?}",
                        preg_range_iter.peek().unwrap().0
                    );
                    preg_range_iter.next();
                    skips += 1;
                    if skips >= 16 {
                        let from_pos = entry.range.from;
                        let from_key = LiveRangeKey::from_range(&CodeRange {
                            from: from_pos,
                            to: from_pos,
                        });
                        preg_range_iter = self.ctx.pregs[reg.index()]
                            .allocations
                            .btree
                            .range(from_key..)
                            .peekable();
                        skips = 0;
                    }
                    continue 'alloc;
                }
                skips = 0;

                // If there are no more PReg allocations, we're done!
                if preg_range_iter.peek().is_none() {
                    trace!(" -> no more PReg allocations; so no conflict possible!");
                    break 'ranges;
                }

                // If the current PReg range is beyond this range, there is no conflict; continue.
                if *preg_range_iter.peek().unwrap().0 > key {
                    trace!(
                        " -> next PReg allocation is at {:?}; moving to next VReg range",
                        preg_range_iter.peek().unwrap().0
                    );
                    break 'alloc;
                }

                // Otherwise, there is a conflict.
                let preg_key = *preg_range_iter.peek().unwrap().0;
                debug_assert_eq!(preg_key, key); // Assert that this range overlaps.
                let preg_range = preg_range_iter.next().unwrap().1;

                trace!(" -> btree contains range {:?} that overlaps", preg_range);
                if preg_range.is_valid() {
                    trace!("   -> from vreg {:?}", self.ctx.ranges[*preg_range].vreg);
                    // range from an allocated bundle: find the bundle and add to
                    // conflicts list.
                    let conflict_bundle = self.ctx.ranges[*preg_range].bundle;
                    trace!("   -> conflict bundle {:?}", conflict_bundle);
                    if self.ctx.conflict_set.insert(conflict_bundle) {
                        conflicts.push(conflict_bundle);
                        max_conflict_weight = core::cmp::max(
                            max_conflict_weight,
                            self.ctx.bundles[conflict_bundle].cached_spill_weight(),
                        );
                        if max_allowable_cost.is_some()
                            && max_conflict_weight > max_allowable_cost.unwrap()
                        {
                            trace!("   -> reached high cost, retrying early");
                            return AllocRegResult::ConflictHighCost;
                        }
                    }

                    if first_conflict.is_none() {
                        first_conflict = Some(ProgPoint::from_index(core::cmp::max(
                            preg_key.from,
                            key.from,
                        )));
                    }
                } else {
                    trace!("   -> conflict with fixed reservation");
                    // range from a direct use of the PReg (due to clobber).
                    return AllocRegResult::ConflictWithFixed(
                        max_conflict_weight,
                        ProgPoint::from_index(preg_key.from),
                    );
                }
            }
        }

        if conflicts.len() > 0 {
            return AllocRegResult::Conflict(conflicts, first_conflict.unwrap());
        }

        // We can allocate! Add our ranges to the preg's BTree.
        let preg = PReg::from_index(reg.index());
        trace!("  -> bundle {:?} assigned to preg {:?}", bundle, preg);
        self.ctx.bundles[bundle].allocation = Allocation::reg(preg);
        for entry in &self.ctx.bundles[bundle].ranges {
            let key = LiveRangeKey::from_range(&entry.range);
            let res = self.ctx.pregs[reg.index()]
                .allocations
                .btree
                .insert(key, entry.index);

            // We disallow LR overlap within bundles, so this should never be possible.
            debug_assert!(res.is_none());
        }

        AllocRegResult::Allocated(Allocation::reg(preg))
    }

    pub fn evict_bundle(&mut self, bundle: LiveBundleIndex) {
        trace!(
            "evicting bundle {:?}: alloc {:?}",
            bundle,
            self.ctx.bundles[bundle].allocation
        );
        let preg = match self.ctx.bundles[bundle].allocation.as_reg() {
            Some(preg) => preg,
            None => {
                trace!(
                    "  -> has no allocation! {:?}",
                    self.ctx.bundles[bundle].allocation
                );
                return;
            }
        };
        let preg_idx = PRegIndex::new(preg.index());
        self.ctx.bundles[bundle].allocation = Allocation::none();
        for entry in &self.ctx.bundles[bundle].ranges {
            trace!(" -> removing LR {:?} from reg {:?}", entry.index, preg_idx);
            self.ctx.pregs[preg_idx.index()]
                .allocations
                .btree
                .remove(&LiveRangeKey::from_range(&entry.range));
        }
        let prio = self.ctx.bundles[bundle].prio;
        trace!(" -> prio {}; back into queue", prio);
        self.ctx
            .allocation_queue
            .insert(bundle, prio as usize, PReg::invalid());
    }

    pub fn bundle_spill_weight(&self, bundle: LiveBundleIndex) -> u32 {
        self.ctx.bundles[bundle].cached_spill_weight()
    }

    pub fn maximum_spill_weight_in_bundle_set(&self, bundles: &[LiveBundleIndex]) -> u32 {
        trace!("maximum_spill_weight_in_bundle_set: {:?}", bundles);
        let m = bundles
            .iter()
            .map(|&b| {
                let w = self.ctx.bundles[b].cached_spill_weight();
                trace!("bundle{}: {}", b.index(), w);
                w
            })
            .max()
            .unwrap_or(0);
        trace!(" -> max: {}", m);
        m
    }

    pub fn recompute_bundle_properties(&mut self, bundle: LiveBundleIndex) {
        trace!("recompute bundle properties: bundle {:?}", bundle);

        let minimal;
        let mut fixed = false;
        let mut fixed_def = false;
        let mut stack = false;
        let bundledata = &self.ctx.bundles[bundle];
        let num_ranges = bundledata.ranges.len();
        let first_range = bundledata.ranges[0].index;
        let first_range_data = &self.ctx.ranges[first_range];

        self.ctx.bundles[bundle].prio = self.compute_bundle_prio(bundle);
        self.ctx.bundles[bundle].limit = self.compute_bundle_limit(bundle);

        if first_range_data.vreg.is_invalid() {
            trace!("  -> no vreg; minimal and fixed");
            minimal = true;
            fixed = true;
        } else if num_ranges == 1 {
            for u in &first_range_data.uses {
                trace!("  -> use: {:?}", u);
                if let OperandConstraint::FixedReg(_) = u.operand.constraint() {
                    trace!("  -> fixed operand at {:?}: {:?}", u.pos, u.operand);
                    fixed = true;
                    if u.operand.kind() == OperandKind::Def {
                        trace!("  -> is fixed def");
                        fixed_def = true;
                    }
                }
                if let OperandConstraint::Stack = u.operand.constraint() {
                    trace!("  -> stack operand at {:?}: {:?}", u.pos, u.operand);
                    stack = true;
                }
                if stack && fixed {
                    break;
                }
            }
            // Minimal if there is only one LR and only up to one use
            // in that LR, and extent of range is consistent with the
            // "minimal range for use" definition.
            minimal = match &first_range_data.uses[..] {
                [] => true,
                [only_use] => {
                    // We use a "contains" rather than "exact" range
                    // check because a smaller-than-min range is also
                    // OK, if some logic produced it for a valid
                    // reason -- for example, a dead def. We don't
                    // want to livelock on "smaller than minimal"
                    // ranges.
                    let min_range = minimal_range_for_use(only_use);
                    min_range.contains(&first_range_data.range)
                }
                _ => false,
            };
            trace!("  -> minimal: {}", minimal);
        } else {
            minimal = false;
        }

        let spill_weight = if minimal {
            if fixed {
                trace!("  -> fixed and minimal");
                MINIMAL_FIXED_BUNDLE_SPILL_WEIGHT
            } else if let Some(limit) = self.ctx.bundles[bundle].limit {
                trace!("  -> limited({limit}) and minimal");
                MINIMAL_LIMITED_BUNDLE_SPILL_WEIGHT - u32::from(limit)
            } else {
                trace!("  -> non-fixed and minimal");
                MINIMAL_BUNDLE_SPILL_WEIGHT
            }
        } else {
            let mut total = SpillWeight::zero();
            for entry in &self.ctx.bundles[bundle].ranges {
                let range_data = &self.ctx.ranges[entry.index];
                trace!(
                    "  -> uses spill weight: +{:?}",
                    range_data.uses_spill_weight()
                );
                total = total + range_data.uses_spill_weight();
            }

            if self.ctx.bundles[bundle].prio > 0 {
                // rustc_codegen_pliron: normalize by 8*sqrt(length) instead of length, so a
                // long-lived value with many uses (e.g. `self` across a large inlined
                // function) wins a callee-saved register instead of being reloaded at
                // every use. The sqrt favor is capped at upstream weight so short hot
                // ranges are never penalized more than upstream, and only long ranges
                // (prio > 64) get the boost — measured best on the bench suite vs plain
                // linear (hashmap, sortw) and plain 4*sqrt (over-keeps sparse long ranges
                // like SipHash key state, starving short temporaries).
                // `RA2_LINEAR` at build time restores upstream; `RA2_SQRT4` restores the
                // original uncapped tweak.
                let prio = self.ctx.bundles[bundle].prio;
                // PLIRON: a rematerializable bundle (every range's vreg is
                // a constant or address) costs one instruction per reload:
                // no long-range favor, and a reduced weight (LLVM's
                // `weightCalcHelper` halves). Hoisted constants otherwise
                // held callee-saved registers across regex's whole
                // `Utf8Sequences::next` and evicted its real values.
                // Modes (`PLIRON_RA2_REMATW`): 1 always /2; 2 /2 only with
                // no call in the live range; 3 /2 only across a call;
                // 4 always /4; 5 /2 only when prio > 64; 6 /2 only when
                // uses <= REMATW_MAXUSES (default 4). Modes 1/3/5 all
                // left protobuf `merge_loop` at +205k (dense remats);
                // pulldown `parse_block` wants sparse long-lived ones.
                let rematw = crate::rematw_mode();
                let remat = rematw != 0
                    && self.ctx.bundles[bundle].ranges.iter().all(|e| {
                        let v = self.ctx.ranges[e.index].vreg;
                        v.is_valid() && self.func.is_remat(v.index())
                    });
                if remat {
                    let crosses_call = self.ctx.bundles[bundle].ranges.iter().any(|e| {
                        let r = &self.ctx.ranges[e.index].range;
                        let mut i = r.from.inst().index();
                        let end = r.to.inst().index();
                        while i < end {
                            if self.func.inst_clobbers(Inst::new(i)).len() > 0 {
                                return true;
                            }
                            i += 1;
                        }
                        false
                    });
                    let nuses: usize = self.ctx.bundles[bundle]
                        .ranges
                        .iter()
                        .map(|e| self.ctx.ranges[e.index].uses.len())
                        .sum();
                    let apply = match rematw {
                        1 | 4 => true,
                        2 => !crosses_call,
                        3 => crosses_call,
                        5 => prio > 64,
                        6 => nuses <= crate::rematw_maxuses(),
                        7 => nuses >= crate::rematw_minusses(),
                        _ => false,
                    };
                    if apply {
                        let div = if rematw == 4 { 4 } else { 2 };
                        let final_weight = core::cmp::min(
                            BUNDLE_MAX_NORMAL_SPILL_WEIGHT,
                            (total.to_f32() as u32) / prio / div,
                        );
                        trace!(
                            " -> rematerializable (mode {rematw}, call={crosses_call}); final weight {final_weight}"
                        );
                        self.ctx.bundles[bundle].set_cached_spill_weight_and_props(
                            final_weight,
                            minimal,
                            fixed,
                            fixed_def,
                            stack,
                        );
                        return;
                    }
                }
                let div = if option_env!("RA2_LINEAR").is_some() {
                    prio
                } else if option_env!("RA2_SQRT4").is_some() {
                    prio.isqrt().max(1) * 4
                } else {
                    core::cmp::min(prio, prio.isqrt().max(1) * 8)
                };
                let final_weight = (total.to_f32() as u32) / div;
                trace!(
                    " -> dividing by prio {}; final weight {}",
                    self.ctx.bundles[bundle].prio,
                    final_weight
                );
                core::cmp::min(BUNDLE_MAX_NORMAL_SPILL_WEIGHT, final_weight)
            } else {
                0
            }
        };

        self.ctx.bundles[bundle].set_cached_spill_weight_and_props(
            spill_weight,
            minimal,
            fixed,
            fixed_def,
            stack,
        );
    }

    pub fn minimal_bundle(&self, bundle: LiveBundleIndex) -> bool {
        self.ctx.bundles[bundle].cached_minimal()
    }

    pub fn recompute_range_properties(&mut self, range: LiveRangeIndex) {
        let rangedata = &mut self.ctx.ranges[range];
        let mut w = SpillWeight::zero();
        for u in &rangedata.uses {
            w = w + SpillWeight::from_bits(u.weight);
            trace!("range{}: use {:?}", range.index(), u);
        }
        rangedata.set_uses_spill_weight(w);
        if rangedata.uses.len() > 0 && rangedata.uses[0].operand.kind() == OperandKind::Def {
            // Note that we *set* the flag here, but we never *clear*
            // it: it may be set by a progmove as well (which does not
            // create an explicit use or def), and we want to preserve
            // that. We will never split or trim ranges in a way that
            // removes a def at the front and requires the flag to be
            // cleared.
            rangedata.set_flag(LiveRangeFlag::StartsAtDef);
        }
    }

    pub fn get_or_create_spill_bundle(
        &mut self,
        bundle: LiveBundleIndex,
        create_if_absent: bool,
    ) -> Option<LiveBundleIndex> {
        let ssidx = self.ctx.bundles[bundle].spillset;
        let idx = self.ctx.spillsets[ssidx].spill_bundle;
        if idx.is_valid() {
            Some(idx)
        } else if create_if_absent {
            let idx = self.ctx.bundles.add(self.ctx.scratch_bump.clone());
            self.ctx.spillsets[ssidx].spill_bundle = idx;
            self.ctx.bundles[idx].spillset = ssidx;
            self.ctx.spilled_bundles.push(idx);
            Some(idx)
        } else {
            None
        }
    }

    pub fn split_and_requeue_bundle(
        &mut self,
        bundle: LiveBundleIndex,
        mut split_at: ProgPoint,
        hint: PReg,
        // Do we trim the parts around the split and put them in the
        // spill bundle?
        mut trim_ends_into_spill_bundle: bool,
    ) {
        self.ctx.output.stats.splits += 1;
        trace!(
            "split bundle {bundle:?} at {split_at:?} and requeue with reg hint (for first part) {hint:?}"
        );
        explain!("  split-requeue {} at inst {}", self.explain_bundle(bundle), split_at.inst().index());

        // Split `bundle` at `split_at`, creating new LiveRanges and
        // bundles (and updating vregs' linked lists appropriately),
        // and enqueue the new bundles.

        let spillset = self.ctx.bundles[bundle].spillset;

        // Have we reached the maximum split count? If so, fall back
        // to a "minimal bundles and spill bundle" setup for this
        // bundle. See the doc-comment on
        // `split_into_minimal_bundles()` above for more.
        // PLIRON: try a use-cluster / gap split first (`PLIRON_RA2_USESPLIT`)
        // so dense use groups stay non-minimal (blake3 message words).
        if self.ctx.spillsets[spillset].splits >= crate::max_splits() {
            // PLIRON `PLIRON_RA2_FIXDETACH=3`: a bundle still pinned to one
            // register by a fixed use is cut around that use first
            // (`ion/fixdetach.rs`); its other uses then share a register
            // instead of reloading one by one.
            if crate::fixdetach_mode() == 3 && self.try_fixed_detach(bundle, true) {
                return;
            }
            if crate::usesplit_on()
                && !self.ctx.spillsets[spillset].use_cluster_done
                && self.try_use_cluster_split(bundle, hint)
            {
                return;
            }
            self.split_into_minimal_bundles(bundle, hint);
            return;
        }
        self.ctx.spillsets[spillset].splits += 1;

        debug_assert!(!self.ctx.bundles[bundle].ranges.is_empty());
        // Split point *at* start is OK; this means we peel off
        // exactly one use to create a minimal bundle.
        let bundle_start = self.ctx.bundles[bundle].ranges.first().unwrap().range.from;
        debug_assert!(split_at >= bundle_start);
        let bundle_end = self.ctx.bundles[bundle].ranges.last().unwrap().range.to;
        debug_assert!(split_at < bundle_end);

        trace!(
            "bundle_start = {:?} bundle_end = {:?}",
            bundle_start,
            bundle_end
        );

        // Is the bundle at most spanning one instruction? Then
        // there's nothing we can do with this logic (we will not
        // split in the middle of the instruction). Fall back to the
        // minimal-bundle splitting in this case as well.
        if bundle_end.prev().inst() == bundle_start.inst() {
            trace!(" -> spans only one inst; splitting into minimal bundles");
            self.split_into_minimal_bundles(bundle, hint);
            return;
        }

        // Is the split point *at* the start? If so, peel off the
        // program point with the first use: set the split point just
        // after it, or just before it if it comes after the start of
        // the bundle.
        if split_at == bundle_start {
            // Find any uses; if none, just chop off one instruction.
            let mut first_use = None;
            'outer: for entry in &self.ctx.bundles[bundle].ranges {
                for u in &self.ctx.ranges[entry.index].uses {
                    first_use = Some(u.pos);
                    break 'outer;
                }
            }
            trace!(" -> first use loc is {:?}", first_use);
            split_at = match first_use {
                Some(pos) => {
                    if pos.inst() == bundle_start.inst() {
                        ProgPoint::before(pos.inst().next())
                    } else {
                        ProgPoint::before(pos.inst())
                    }
                }
                None => ProgPoint::before(
                    self.ctx.bundles[bundle]
                        .ranges
                        .first()
                        .unwrap()
                        .range
                        .from
                        .inst()
                        .next(),
                ),
            };
            trace!(
                "split point is at bundle start; advancing to {:?}",
                split_at
            );
        } else {
            // Don't split in the middle of an instruction -- this could
            // create impossible moves (we cannot insert a move between an
            // instruction's uses and defs).
            if split_at.pos() == InstPosition::After {
                split_at = split_at.next();
            }
            if split_at >= bundle_end {
                split_at = split_at.prev().prev();
            }
        }

        debug_assert!(split_at > bundle_start && split_at < bundle_end);

        // We need to find which LRs fall on each side of the split,
        // which LR we need to split down the middle, then update the
        // current bundle, create a new one, and (re)-queue both.

        trace!(" -> LRs: {:?}", self.ctx.bundles[bundle].ranges);

        let mut last_lr_in_old_bundle_idx = 0; // last LR-list index in old bundle
        let mut first_lr_in_new_bundle_idx = 0; // first LR-list index in new bundle
        for (i, entry) in self.ctx.bundles[bundle].ranges.iter().enumerate() {
            if split_at > entry.range.from {
                last_lr_in_old_bundle_idx = i;
                first_lr_in_new_bundle_idx = i;
            }
            if split_at < entry.range.to {
                first_lr_in_new_bundle_idx = i;

                // When the bundle contains a fixed constraint, we advance the split point to right
                // before the first instruction with a fixed use present.
                if self.ctx.bundles[bundle].cached_fixed() {
                    for u in &self.ctx.ranges[entry.index].uses {
                        if u.pos < split_at {
                            continue;
                        }

                        if matches!(u.operand.constraint(), OperandConstraint::FixedReg { .. }) {
                            split_at = ProgPoint::before(u.pos.inst());

                            if split_at > entry.range.from {
                                last_lr_in_old_bundle_idx = i;
                            }

                            trace!(" -> advancing split point to {split_at:?}");

                            trim_ends_into_spill_bundle = false;

                            break;
                        }
                    }
                }

                break;
            }
        }

        trace!(
            " -> last LR in old bundle: LR {:?}",
            self.ctx.bundles[bundle].ranges[last_lr_in_old_bundle_idx]
        );
        trace!(
            " -> first LR in new bundle: LR {:?}",
            self.ctx.bundles[bundle].ranges[first_lr_in_new_bundle_idx]
        );

        // Take the sublist of LRs that will go in the new bundle.
        let mut new_lr_list: LiveRangeList = LiveRangeList::new_in(self.ctx.bump());
        new_lr_list.extend(
            self.ctx.bundles[bundle]
                .ranges
                .iter()
                .cloned()
                .skip(first_lr_in_new_bundle_idx),
        );
        self.ctx.bundles[bundle]
            .ranges
            .truncate(last_lr_in_old_bundle_idx + 1);
        self.ctx.bundles[bundle].ranges.shrink_to_fit();

        // If the first entry in `new_lr_list` is a LR that is split
        // down the middle, replace it with a new LR and chop off the
        // end of the same LR in the original list.
        if split_at > new_lr_list[0].range.from {
            debug_assert_eq!(last_lr_in_old_bundle_idx, first_lr_in_new_bundle_idx);
            let orig_lr = new_lr_list[0].index;
            let new_lr = self.ctx.ranges.add(
                CodeRange {
                    from: split_at,
                    to: new_lr_list[0].range.to,
                },
                self.ctx.scratch_bump.clone(),
            );
            self.ctx.ranges[new_lr].vreg = self.ranges[orig_lr].vreg;
            trace!(" -> splitting LR {:?} into {:?}", orig_lr, new_lr);
            let first_use = self.ctx.ranges[orig_lr]
                .uses
                .iter()
                .position(|u| u.pos >= split_at)
                .unwrap_or(self.ctx.ranges[orig_lr].uses.len());
            let mut rest_uses = UseList::new_in(self.ctx.bump());
            rest_uses.extend(
                self.ctx.ranges[orig_lr]
                    .uses
                    .iter()
                    .cloned()
                    .skip(first_use),
            );
            self.ctx.ranges[new_lr].uses = rest_uses;
            self.ctx.ranges[orig_lr].uses.truncate(first_use);
            self.ctx.ranges[orig_lr].uses.shrink_to_fit();
            self.recompute_range_properties(orig_lr);
            self.recompute_range_properties(new_lr);
            new_lr_list[0].index = new_lr;
            new_lr_list[0].range = self.ctx.ranges[new_lr].range;
            self.ctx.ranges[orig_lr].range.to = split_at;
            self.ctx.bundles[bundle].ranges[last_lr_in_old_bundle_idx].range =
                self.ctx.ranges[orig_lr].range;

            // Perform a lazy split in the VReg data. We just
            // append the new LR and its range; we will sort by
            // start of range, and fix up range ends, once when we
            // iterate over the VReg's ranges after allocation
            // completes (this is the only time when order
            // matters).
            self.ctx.vregs[self.ctx.ranges[new_lr].vreg]
                .ranges
                .push(LiveRangeListEntry {
                    range: self.ctx.ranges[new_lr].range,
                    index: new_lr,
                });
        }

        let new_bundle = self.ctx.bundles.add(self.ctx.scratch_bump.clone());
        trace!(" -> creating new bundle {:?}", new_bundle);
        self.ctx.bundles[new_bundle].spillset = spillset;
        // PLIRON (`PLIRON_RA2_MINCLUS`): a piece of a use-cluster bundle
        // never re-clusters.
        self.ctx.bundles[new_bundle].minclus = self.ctx.bundles[bundle].minclus;
        for entry in &new_lr_list {
            self.ctx.ranges[entry.index].bundle = new_bundle;
        }
        self.ctx.bundles[new_bundle].ranges = new_lr_list;

        // PLIRON `PLIRON_RA2_LOOPTRIM`: `=1` every split, `=2` a hole
        // eviction's cuts only.
        let looptrim = match crate::looptrim_mode() {
            1 => true,
            2 => self.ctx.looptrim_cut,
            _ => false,
        };
        if trim_ends_into_spill_bundle {
            // Finally, handle moving LRs to the spill bundle when
            // appropriate: If the first range in `new_bundle` or last
            // range in `bundle` has "empty space" beyond the first or
            // last use (respectively), trim it and put an empty LR into
            // the spill bundle.  (We are careful to treat the "starts at
            // def" flag as an implicit first def even if no def-type Use
            // is present.)
            // PLIRON `PLIRON_RA2_LOOPTRIM`: nothing ahead of `keep_end` is
            // trimmed off the first piece (`looptrim_end`).
            let keep_end = if looptrim { self.looptrim_end(bundle) } else { None };
            while let Some(entry) = self.ctx.bundles[bundle].ranges.last().cloned() {
                let end = entry.range.to;
                let vreg = self.ctx.ranges[entry.index].vreg;
                let last_use = self.ctx.ranges[entry.index].uses.last().map(|u| u.pos);
                if keep_end.is_some_and(|k| end <= k) {
                    break;
                }
                if last_use.is_none() && keep_end.is_none_or(|k| entry.range.from >= k) {
                    let spill = self
                        .get_or_create_spill_bundle(bundle, /* create_if_absent = */ true)
                        .unwrap();
                    trace!(
                        " -> bundle {:?} range {:?}: no uses; moving to spill bundle {:?}",
                        bundle,
                        entry.index,
                        spill
                    );
                    self.ctx.bundles[spill].ranges.push(entry);
                    self.ctx.bundles[bundle].ranges.pop();
                    self.ctx.ranges[entry.index].bundle = spill;
                    continue;
                }
                // A range without a use that reaches here straddles
                // `keep_end` and is cut there.
                let mut split = match last_use {
                    Some(last_use) => ProgPoint::before(last_use.inst().next()),
                    None => entry.range.from,
                };
                if let Some(k) = keep_end {
                    split = core::cmp::max(split, k);
                }
                if split < end {
                    let spill = self
                        .get_or_create_spill_bundle(bundle, /* create_if_absent = */ true)
                        .unwrap();
                    self.ctx.bundles[bundle].ranges.last_mut().unwrap().range.to = split;
                    self.ctx.ranges[self.ctx.bundles[bundle].ranges.last().unwrap().index]
                        .range
                        .to = split;
                    let range = CodeRange {
                        from: split,
                        to: end,
                    };
                    let empty_lr = self.ctx.ranges.add(range, self.ctx.scratch_bump.clone());
                    self.ctx.bundles[spill].ranges.push(LiveRangeListEntry {
                        range,
                        index: empty_lr,
                    });
                    self.ctx.ranges[empty_lr].bundle = spill;
                    self.ctx.vregs[vreg].ranges.push(LiveRangeListEntry {
                        range,
                        index: empty_lr,
                    });
                    trace!(
                        " -> bundle {:?} range {:?}: last use implies split point {:?}",
                        bundle,
                        entry.index,
                        split
                    );
                    trace!(
                        " -> moving trailing empty region to new spill bundle {:?} with new LR {:?}",
                        spill, empty_lr
                    );
                }
                break;
            }
            // PLIRON `PLIRON_RA2_LOOPTRIM`: nothing from `keep_start` on is
            // trimmed off the second piece (`looptrim_start`).
            let keep_start = if looptrim { self.looptrim_start(new_bundle) } else { None };
            while let Some(entry) = self.ctx.bundles[new_bundle].ranges.first().cloned() {
                if self.ctx.ranges[entry.index].has_flag(LiveRangeFlag::StartsAtDef) {
                    break;
                }
                let start = entry.range.from;
                let vreg = self.ctx.ranges[entry.index].vreg;
                let first_use = self.ctx.ranges[entry.index].uses.first().map(|u| u.pos);
                if keep_start.is_some_and(|k| start >= k) {
                    break;
                }
                if first_use.is_none() && keep_start.is_none_or(|k| entry.range.to <= k) {
                    let spill = self
                        .get_or_create_spill_bundle(new_bundle, /* create_if_absent = */ true)
                        .unwrap();
                    trace!(
                        " -> bundle {:?} range {:?}: no uses; moving to spill bundle {:?}",
                        new_bundle,
                        entry.index,
                        spill
                    );
                    self.ctx.bundles[spill].ranges.push(entry);
                    self.ctx.bundles[new_bundle].ranges.drain(..1);
                    self.ctx.ranges[entry.index].bundle = spill;
                    continue;
                }
                let mut split = match first_use {
                    Some(first_use) => ProgPoint::before(first_use.inst()),
                    None => entry.range.to,
                };
                if let Some(k) = keep_start {
                    split = core::cmp::min(split, k);
                }
                if split > start {
                    let spill = self
                        .get_or_create_spill_bundle(new_bundle, /* create_if_absent = */ true)
                        .unwrap();
                    self.ctx.bundles[new_bundle]
                        .ranges
                        .first_mut()
                        .unwrap()
                        .range
                        .from = split;
                    self.ctx.ranges[self.ctx.bundles[new_bundle].ranges.first().unwrap().index]
                        .range
                        .from = split;
                    let range = CodeRange {
                        from: start,
                        to: split,
                    };
                    let empty_lr = self.ctx.ranges.add(range, self.ctx.scratch_bump.clone());
                    self.ctx.bundles[spill].ranges.push(LiveRangeListEntry {
                        range,
                        index: empty_lr,
                    });
                    self.ctx.ranges[empty_lr].bundle = spill;
                    self.ctx.vregs[vreg].ranges.push(LiveRangeListEntry {
                        range,
                        index: empty_lr,
                    });
                    trace!(
                        " -> bundle {:?} range {:?}: first use implies split point {:?}",
                        bundle,
                        entry.index,
                        split,
                    );
                    trace!(
                        " -> moving leading empty region to new spill bundle {:?} with new LR {:?}",
                        spill,
                        empty_lr
                    );
                }
                break;
            }
        }

        if self.ctx.bundles[bundle].ranges.len() > 0 {
            self.recompute_bundle_properties(bundle);
            let prio = self.ctx.bundles[bundle].prio;
            self.ctx
                .allocation_queue
                .insert(bundle, prio as usize, hint);
        }
        if self.ctx.bundles[new_bundle].ranges.len() > 0 {
            self.recompute_bundle_properties(new_bundle);
            let prio = self.ctx.bundles[new_bundle].prio;
            self.ctx
                .allocation_queue
                .insert(new_bundle, prio as usize, hint);
        }
    }

    /// PLIRON `PLIRON_RA2_LOOPTRIM`: is `bundle` live at `p`?
    fn bundle_covers(&self, bundle: LiveBundleIndex, p: ProgPoint) -> bool {
        let rs = &self.ctx.bundles[bundle].ranges;
        let i = rs.partition_point(|e| e.range.from <= p);
        i > 0 && p < rs[i - 1].range.to
    }

    /// PLIRON `PLIRON_RA2_LOOPTRIM`: how far the first piece of a split
    /// must reach. A split trims the piece back to its last use and leaves
    /// what follows to the spill bundle. "After the last use" is a
    /// statement about the block order, not about control flow: a block
    /// behind that use that jumps back to a block of the piece carries the
    /// value on that edge, from the stack into the register, and the cut
    /// costs a reload on every trip of that loop (miniz_oxide's hash-chain
    /// walk reloaded its table pointer on each trip: the loop's last two
    /// probes are laid out behind its latch). Returns the end of the last
    /// such block, `None` when there is none: the piece keeps everything
    /// ahead of that point, ranges without a use included.
    fn looptrim_end(&self, bundle: LiveBundleIndex) -> Option<ProgPoint> {
        let rs = &self.ctx.bundles[bundle].ranges;
        let end = rs.last()?.range.to;
        let last_use = rs
            .iter()
            .rev()
            .find_map(|e| self.ctx.ranges[e.index].uses.last().map(|u| u.pos))?;
        let split = ProgPoint::before(last_use.inst().next());
        if split >= end {
            return None;
        }
        let cfg = &self.ctx.cfginfo;
        let b0 = cfg.insn_block[split.inst().index()].index();
        let b1 = cfg.insn_block[end.prev().inst().index()].index();
        let mut keep = None;
        for b in b0..=b1.min(b0 + LOOPTRIM_BLOCKS) {
            let exit = cfg.block_exit[b];
            if exit.next() > end {
                break;
            }
            if !self.bundle_covers(bundle, exit) {
                continue;
            }
            for &s in self.func.block_succs(Block::new(b)) {
                let se = cfg.block_entry[s.index()];
                if se < split && self.bundle_covers(bundle, se) {
                    keep = Some(exit.next());
                    break;
                }
            }
        }
        keep
    }

    /// PLIRON `PLIRON_RA2_LOOPTRIM`: the mirror of `looptrim_end` for the
    /// second piece of a split, which is trimmed forward to its first use.
    /// A block ahead of that use that the piece jumps back to is a loop
    /// header the value would enter on the stack and be reloaded in on
    /// every trip. Returns the entry of the first such block.
    fn looptrim_start(&self, bundle: LiveBundleIndex) -> Option<ProgPoint> {
        let rs = &self.ctx.bundles[bundle].ranges;
        let start = rs.first()?.range.from;
        let first_use = rs
            .iter()
            .find_map(|e| self.ctx.ranges[e.index].uses.first().map(|u| u.pos))?;
        let split = ProgPoint::before(first_use.inst());
        if split <= start {
            return None;
        }
        let cfg = &self.ctx.cfginfo;
        let b0 = cfg.insn_block[start.inst().index()].index();
        let b1 = cfg.insn_block[split.prev().inst().index()].index();
        for b in b0..=b1.min(b0 + LOOPTRIM_BLOCKS) {
            let entry = cfg.block_entry[b];
            if entry < start || !self.bundle_covers(bundle, entry) {
                continue;
            }
            if entry >= split {
                break;
            }
            for &p in self.func.block_preds(Block::new(b)) {
                let pe = cfg.block_exit[p.index()];
                if pe >= split && self.bundle_covers(bundle, pe) {
                    return Some(entry);
                }
            }
        }
        None
    }

    /// Does `bundle` have live ranges in both cold and non-cold blocks?
    fn bundle_spans_hot_and_cold(&self, bundle: LiveBundleIndex) -> bool {
        if !self.ctx.cfginfo.any_cold {
            return false;
        }
        let cfg = &self.ctx.cfginfo;
        let mut seen_hot = false;
        let mut seen_cold = false;
        for entry in &self.ctx.bundles[bundle].ranges {
            let first = cfg.insn_block[entry.range.from.inst().index()].index();
            let last = cfg.insn_block[entry.range.to.prev().inst().index()].index();
            for block in first..=last {
                if cfg.cold[block] {
                    seen_cold = true;
                } else {
                    seen_hot = true;
                }
                if seen_hot && seen_cold {
                    return true;
                }
            }
        }
        false
    }

    /// Split off the cold portion of a bundle that spans both cold and non-cold
    /// blocks into its own bundle, cutting live ranges at block boundaries, and
    /// requeue both halves.
    ///
    /// This keeps a conflict inside a cold block (e.g. the clobbers of a call
    /// on a slow path) from forcing the hot portion of the bundle to be split
    /// or spilled: the cold portion is allocated on its own, and any spills and
    /// reloads it needs stay in cold code.
    ///
    /// Splits nothing and returns `false` if the bundle does not cover both hot
    /// and cold blocks.
    ///
    /// This does not count towards `MAX_SPLITS_PER_SPILLSET`. It terminates
    /// because both resulting bundles are entirely hot or entirely cold, and
    /// further splits only produce subsets of them.
    pub fn try_split_off_cold(&mut self, bundle: LiveBundleIndex, hint: PReg) -> bool {
        if !self.bundle_spans_hot_and_cold(bundle) {
            return false;
        }

        trace!("splitting cold portion off of bundle {bundle:?}");
        self.ctx.output.stats.splits_cold += 1;

        let empty = LiveRangeList::new_in(self.ctx.bump());
        let ranges = core::mem::replace(&mut self.ctx.bundles[bundle].ranges, empty);
        let mut hot = LiveRangeList::new_in(self.ctx.bump());
        let mut cold = LiveRangeList::new_in(self.ctx.bump());

        for entry in &ranges {
            let end = entry.range.to;
            let first_lr = entry.index;
            let mut lr = first_lr;
            // Walk the range's sorted use list once. The first piece keeps the
            // list, truncated to its own uses at the end; each later piece gets
            // a copy of its own uses.
            let mut next_use = 0;
            let mut first_piece_uses = 0;
            loop {
                let from = self.ctx.ranges[lr].range.from;
                let block = self.ctx.cfginfo.insn_block[from.inst().index()].index();
                let is_cold = self.ctx.cfginfo.cold[block];

                // Find the end of the run of blocks with the same coldness.
                let mut next = block + 1;
                while next < self.ctx.cfginfo.block_entry.len()
                    && self.ctx.cfginfo.block_entry[next] < end
                    && self.ctx.cfginfo.cold[next] == is_cold
                {
                    next += 1;
                }

                // The cut point, if the run didn't span to the end of the
                // range.
                let cut = if next < self.ctx.cfginfo.block_entry.len()
                    && self.ctx.cfginfo.block_entry[next] < end
                {
                    Some(self.ctx.cfginfo.block_entry[next])
                } else {
                    None
                };

                // Find the uses of this piece: those before the cut, or all
                // remaining uses if this is the last piece.
                let first_use = next_use;
                let uses = &self.ctx.ranges[first_lr].uses;
                next_use = match cut {
                    Some(cut) => {
                        first_use + uses[first_use..].iter().take_while(|u| u.pos < cut).count()
                    }
                    None => uses.len(),
                };
                if lr == first_lr {
                    first_piece_uses = next_use;
                } else {
                    let mut piece_uses = UseList::new_in(self.ctx.bump());
                    piece_uses.extend(
                        self.ctx.ranges[first_lr].uses[first_use..next_use]
                            .iter()
                            .cloned(),
                    );
                    self.ctx.ranges[lr].uses = piece_uses;
                    self.recompute_range_properties(lr);
                }

                // Split everything after the run off into a new LR. Its uses
                // are assigned on the next iteration.
                let rest = cut.map(|cut| {
                    let new_lr = self.ctx.ranges.add(
                        CodeRange { from: cut, to: end },
                        self.ctx.scratch_bump.clone(),
                    );
                    let vreg = self.ctx.ranges[lr].vreg;
                    self.ctx.ranges[new_lr].vreg = vreg;
                    self.ctx.ranges[lr].range.to = cut;
                    self.ctx.vregs[vreg].ranges.push(LiveRangeListEntry {
                        range: self.ctx.ranges[new_lr].range,
                        index: new_lr,
                    });
                    new_lr
                });

                let piece = LiveRangeListEntry {
                    range: self.ctx.ranges[lr].range,
                    index: lr,
                };
                if is_cold {
                    cold.push(piece);
                } else {
                    hot.push(piece);
                }

                match rest {
                    Some(rest) => lr = rest,
                    None => break,
                }
            }

            // If the range was cut, its first piece keeps only its own uses.
            if lr != first_lr {
                self.ctx.ranges[first_lr].uses.truncate(first_piece_uses);
                self.recompute_range_properties(first_lr);
            }
        }

        debug_assert!(!hot.is_empty() && !cold.is_empty());

        let spillset = self.ctx.bundles[bundle].spillset;
        let cold_bundle = self.ctx.bundles.add(self.ctx.scratch_bump.clone());
        self.ctx.bundles[cold_bundle].spillset = spillset;
        for entry in &cold {
            self.ctx.ranges[entry.index].bundle = cold_bundle;
        }
        self.ctx.bundles[cold_bundle].ranges = cold;

        for entry in &hot {
            self.ctx.ranges[entry.index].bundle = bundle;
        }
        self.ctx.bundles[bundle].ranges = hot;

        for b in [bundle, cold_bundle] {
            self.recompute_bundle_properties(b);
            let prio = self.ctx.bundles[b].prio;
            self.ctx.allocation_queue.insert(b, prio as usize, hint);
        }
        true
    }

    /// Splits the given bundle into minimal bundles per Use, falling
    /// back onto the spill bundle. This must work for any bundle no
    /// matter how many conflicts.
    ///
    /// This is meant to solve a quadratic-cost problem that exists
    /// with "normal" splitting as implemented above. With that
    /// procedure, splitting a bundle produces two
    /// halves. Furthermore, it has cost linear in the length of the
    /// bundle, because the resulting half-bundles have their
    /// requirements recomputed with a new scan, and because we copy
    /// half the use-list over to the tail end sub-bundle.
    ///
    /// This works fine when a bundle has a handful of splits overall,
    /// but not when an input has a systematic pattern of conflicts
    /// that will require O(|bundle|) splits (e.g., every Use is
    /// constrained to a different fixed register than the last
    /// one). In such a case, we get quadratic behavior.
    ///
    /// This method implements a direct split into minimal bundles
    /// along the whole length of the bundle, putting the regions
    /// without uses in the spill bundle. We do this once the number
    /// of splits in an original bundle (tracked by spillset) reaches
    /// a pre-determined limit.
    ///
    /// This basically approximates what a non-splitting allocator
    /// would do: it "spills" the whole bundle to possibly a
    /// stackslot, or a second-chance register allocation at best, via
    /// the spill bundle; and then does minimal reservations of
    /// registers just at uses/defs and moves the "spilled" value
    /// into/out of them immediately.
    /// PLIRON (`PLIRON_RA2_MINCLUS`): create the per-use minimal bundle
    /// for one use of `vreg` (the shared tail of
    /// `split_into_minimal_bundles`, also used for cluster leftovers).
    fn push_minimal_bundle(
        &mut self,
        u: Use,
        vreg: VRegIndex,
        spillset: SpillSetIndex,
        new_lrs: &mut SmallVec<[(VRegIndex, LiveRangeIndex); 16]>,
        new_bundles: &mut SmallVec<[LiveBundleIndex; 16]>,
    ) {
        // Create a new LR.
        let cr = minimal_range_for_use(&u);
        let lr = self.ctx.ranges.add(cr, self.ctx.scratch_bump.clone());
        new_lrs.push((vreg, lr));
        self.ctx.ranges[lr].uses.push(u);
        self.ctx.ranges[lr].vreg = vreg;

        // Create a new bundle that contains only this LR.
        let new_bundle = self.ctx.bundles.add(self.ctx.scratch_bump.clone());
        self.ctx.ranges[lr].bundle = new_bundle;
        self.ctx.bundles[new_bundle].spillset = spillset;
        self.ctx.bundles[new_bundle]
            .ranges
            .push(LiveRangeListEntry {
                range: cr,
                index: lr,
            });
        new_bundles.push(new_bundle);

        // If this use was a Def, set the StartsAtDef flag for the new LR.
        if u.operand.kind() == OperandKind::Def {
            self.ctx.ranges[lr].set_flag(LiveRangeFlag::StartsAtDef);
        }

        trace!(
            "    -> created new LR {:?} range {:?} with new bundle {:?} for this use",
            lr,
            cr,
            new_bundle
        );
    }

    /// PLIRON (`PLIRON_RA2_MINCLUS`): flush the pending use cluster of
    /// `vreg`: two or more register-uses in one block become one bundle
    /// covering first use to last (a reload at the first use serves the
    /// whole cluster when a register stays free across it); a lone use
    /// gets the ordinary per-use minimal bundle. The cluster bundle goes
    /// through the normal allocation path; when no register is free over
    /// its span it splits at the first conflict, and because the spillset
    /// is already past the split cap that lands back here, where its
    /// `minclus` flag makes the uses plain minimal bundles — the same
    /// result as if clustering had never run.
    fn minclus_flush(
        &mut self,
        vreg: VRegIndex,
        spillset: SpillSetIndex,
        clus: &mut SmallVec<[Use; 8]>,
        holes: &mut SmallVec<[CodeRange; 4]>,
        entry_to: ProgPoint,
        new_lrs: &mut SmallVec<[(VRegIndex, LiveRangeIndex); 16]>,
        new_bundles: &mut SmallVec<[LiveBundleIndex; 16]>,
    ) {
        if clus.len() >= 2 {
            let last = minimal_range_for_use(clus.last().unwrap());
            // End at a Before point: an early use's minimal range ends
            // at After, but the coverage cut around this span (see
            // `split_into_minimal_bundles`) resumes there, and a range
            // may not start at an After point (the move insertion in
            // `moves.rs` cannot connect one). The span's uses are never
            // defs, so the start is a Before point already. The extra
            // half-instruction is dead space the conflict split's trim
            // reclaims as usual. Never past the end of the range being
            // split: nothing resumes there, so the round-up is not
            // needed and the piece would reach beyond the vreg's live
            // range.
            let mut to = last.to;
            if to.pos() != InstPosition::Before {
                to = core::cmp::min(ProgPoint::before(to.inst().next()), entry_to);
            }
            let cr = CodeRange {
                from: minimal_range_for_use(&clus[0]).from,
                to,
            };
            // The span belongs to the cluster bundle, so the spill
            // coverage of this range is cut around it (see
            // `split_into_minimal_bundles`); ordered and disjoint, as
            // the uses are.
            holes.push(cr);
            let lr = self.ctx.ranges.add(cr, self.ctx.scratch_bump.clone());
            new_lrs.push((vreg, lr));
            self.ctx.ranges[lr].vreg = vreg;
            for &u in clus.iter() {
                self.ctx.ranges[lr].uses.push(u);
            }
            let new_bundle = self.ctx.bundles.add(self.ctx.scratch_bump.clone());
            self.ctx.ranges[lr].bundle = new_bundle;
            self.ctx.bundles[new_bundle].spillset = spillset;
            self.ctx.bundles[new_bundle].minclus = true;
            self.ctx.bundles[new_bundle]
                .ranges
                .push(LiveRangeListEntry {
                    range: cr,
                    index: lr,
                });
            new_bundles.push(new_bundle);
            self.ctx.output.stats.splits_minclus += 1;
            explain!(
                "    minclus {:?} vreg {:?}: {} uses in range {:?}",
                new_bundle,
                vreg,
                clus.len(),
                cr
            );
        } else {
            for u in clus.drain(..) {
                self.push_minimal_bundle(u, vreg, spillset, new_lrs, new_bundles);
            }
        }
        clus.clear();
    }

    pub fn split_into_minimal_bundles(&mut self, bundle: LiveBundleIndex, hint: PReg) {
        self.ctx.output.stats.splits_minimal += 1;
        explain!("  minimal-split {}", self.explain_bundle(bundle));
        // PLIRON (`PLIRON_RA2_MINCLUS`): nearby uses may share a reload
        // bundle (see `minclus_flush`); a bundle already produced by
        // clustering goes to plain minimal bundles instead.
        let minclus = crate::minclus_on() && !self.ctx.bundles[bundle].minclus;
        assert_eq!(self.ctx.scratch_removed_lrs_vregs.len(), 0);
        self.ctx.scratch_removed_lrs.clear();

        let mut new_lrs: SmallVec<[(VRegIndex, LiveRangeIndex); 16]> = smallvec![];
        let mut new_bundles: SmallVec<[LiveBundleIndex; 16]> = smallvec![];

        let spillset = self.ctx.bundles[bundle].spillset;
        let spill = self
            .get_or_create_spill_bundle(bundle, /* create_if_absent = */ true)
            .unwrap();

        trace!("Splitting bundle {bundle:?} into minimal bundles with reg hint {hint:?}");

        let mut spill_uses = UseList::new_in(self.ctx.bump());

        let empty_vec = LiveRangeList::new_in(self.ctx.bump());
        for entry in core::mem::replace(&mut self.ctx.bundles[bundle].ranges, empty_vec) {
            let vreg = self.ctx.ranges[entry.index].vreg;

            self.ctx.scratch_removed_lrs.insert(entry.index);
            self.ctx.scratch_removed_lrs_vregs.insert(vreg);

            trace!(" -> removing old LR {:?} for vreg {:?}", entry.index, vreg);

            let mut spill_range = entry.range;
            let mut spill_starts_def = false;

            let empty_vec = UseList::new_in(self.ctx.bump());
            // PLIRON (`PLIRON_RA2_MINCLUS`): register-uses that sit close
            // together in one block gather in `clus` and become one
            // bundle covering the whole cluster (see `minclus_flush`);
            // every other use keeps the per-use path. An entry with an
            // `any`-constrained use is not clustered: such uses migrate
            // into the spill coverage's use list, and the coverage is
            // cut around the cluster spans (below), which is only sound
            // when its use list stays empty.
            let uses = core::mem::replace(&mut self.ctx.ranges[entry.index].uses, empty_vec);
            let entry_minclus = minclus
                && !uses
                    .iter()
                    .any(|u| u.operand.constraint() == OperandConstraint::Any);
            let mut clus: SmallVec<[Use; 8]> = smallvec![];
            // The spans the clusters of this entry own, in order (see
            // `minclus_flush`): the spill coverage is cut around them.
            let mut holes: SmallVec<[CodeRange; 4]> = smallvec![];
            for u in uses {
                trace!("   -> use {:?}", u);

                let is_def = u.operand.kind() == OperandKind::Def;

                // If this use has an `any` constraint, eagerly migrate it to the spill range. The
                // reasoning here is that in the second-chance allocation for the spill bundle,
                // any-constrained uses will be easy to satisfy. Solving those constraints earlier
                // could create unnecessary conflicts with existing bundles that need to fit in a
                // register, more strict requirements, so we delay them eagerly.
                if u.operand.constraint() == OperandConstraint::Any {
                    self.minclus_flush(vreg, spillset, &mut clus, &mut holes, entry.range.to, &mut new_lrs, &mut new_bundles);
                    trace!("    -> migrating this any-constrained use to the spill range");
                    spill_uses.push(u);

                    // Remember if we're moving the def of this vreg into the spill range, so that
                    // we can set the appropriate flags on it later.
                    spill_starts_def = spill_starts_def || is_def;

                    continue;
                }

                // If this is a def, make sure that the spill range
                // starts before the next instruction rather than at
                // this position: the value is available only *after*
                // this position.
                if is_def {
                    trace!("    -> moving the spill range forward by one");
                    spill_range.from = ProgPoint::before(u.pos.inst().next());
                }

                // PLIRON (`PLIRON_RA2_MINCLUS`): a plain register-use may
                // join the open cluster when it is in the same block and
                // within `MINCLUS_SPAN` instructions of its first use;
                // anything else breaks the cluster and keeps the per-use
                // minimal bundle (a def writes a new value, a fixed or
                // tied operand needs a particular register anyway).
                if entry_minclus && !is_def && u.operand.constraint() == OperandConstraint::Reg {
                    if !clus.is_empty() {
                        let same_block = self.ctx.cfginfo.insn_block[u.pos.inst().index()]
                            == self.ctx.cfginfo.insn_block[clus[0].pos.inst().index()];
                        let within_span = u
                            .pos
                            .inst()
                            .index()
                            .saturating_sub(clus[0].pos.inst().index())
                            <= crate::minclus_span();
                        if !(same_block && within_span) {
                            self.minclus_flush(
                                vreg,
                                spillset,
                                &mut clus,
                                &mut holes,
                                entry.range.to,
                                &mut new_lrs,
                                &mut new_bundles,
                            );
                        }
                    }
                    clus.push(u);
                    continue;
                }
                self.minclus_flush(vreg, spillset, &mut clus, &mut holes, entry.range.to, &mut new_lrs, &mut new_bundles);
                self.push_minimal_bundle(u, vreg, spillset, &mut new_lrs, &mut new_bundles);
            }
            self.minclus_flush(vreg, spillset, &mut clus, &mut holes, entry.range.to, &mut new_lrs, &mut new_bundles);

            if !spill_range.is_empty() {
                // Make one entry in the spill bundle that covers the whole
                // range, or one per piece around the cluster spans.
                // TODO: it might be worth tracking enough state to only create this LR when there is
                // open space in the original LR.
                //
                // PLIRON (`PLIRON_RA2_MINCLUS`): a cluster bundle owns its
                // whole span as a live range of this vreg, so the coverage
                // is cut around it. Were the span covered here as well, a
                // cluster piece that later cannot keep a register would
                // migrate into this same spill bundle (the re-split's own
                // coverage, a trimmed end) and overlap the range already
                // there — two overlapping ranges of one bundle, which the
                // allocation btree forbids (fuzz seed 23300). With the
                // holes, every later piece fills only its own part.
                // `entry_minclus` guarantees nothing migrated into
                // `spill_uses` when holes are present, so the uses and the
                // def flag can go on the first piece as before.
                debug_assert!(holes.is_empty() || spill_uses.is_empty());
                let mut spans: SmallVec<[CodeRange; 5]> = smallvec![];
                let mut at = spill_range.from;
                for &h in holes.iter() {
                    let hf = core::cmp::max(h.from, at);
                    let ht = core::cmp::min(h.to, spill_range.to);
                    if hf >= ht {
                        continue;
                    }
                    if hf > at {
                        spans.push(CodeRange { from: at, to: hf });
                    }
                    at = ht;
                }
                if at < spill_range.to {
                    spans.push(CodeRange {
                        from: at,
                        to: spill_range.to,
                    });
                }

                let mut first = true;
                for span in spans {
                    let spill_lr = self
                        .ctx
                        .ranges
                        .add(span, self.ctx.scratch_bump.clone());
                    self.ctx.ranges[spill_lr].vreg = vreg;
                    self.ctx.ranges[spill_lr].bundle = spill;
                    if first {
                        self.ctx.ranges[spill_lr].uses.extend(spill_uses.drain(..));
                        if spill_starts_def {
                            self.ctx.ranges[spill_lr].set_flag(LiveRangeFlag::StartsAtDef);
                        }
                        first = false;
                    }
                    new_lrs.push((vreg, spill_lr));

                    self.ctx.bundles[spill].ranges.push(LiveRangeListEntry {
                        range: span,
                        index: spill_lr,
                    });
                    trace!(
                        "  -> added spill range {:?} in new LR {:?} in spill bundle {:?}",
                        span,
                        spill_lr,
                        spill
                    );
                }
            } else {
                assert!(spill_uses.is_empty());
            }
        }

        // Remove all of the removed LRs from respective vregs' lists.
        for vreg in self.ctx.scratch_removed_lrs_vregs.drain() {
            let lrs = &mut self.ctx.scratch_removed_lrs;
            self.ctx.vregs[vreg]
                .ranges
                .retain(|entry| !lrs.contains(&entry.index));
        }

        // Add the new LRs to their respective vreg lists.
        for (vreg, lr) in new_lrs {
            let range = self.ctx.ranges[lr].range;
            let entry = LiveRangeListEntry { range, index: lr };
            self.ctx.vregs[vreg].ranges.push(entry);
        }

        // Recompute bundle properties for all new bundles and enqueue
        // them.
        for bundle in new_bundles {
            if self.ctx.bundles[bundle].ranges.len() > 0 {
                self.recompute_bundle_properties(bundle);
                let prio = self.ctx.bundles[bundle].prio;
                self.ctx
                    .allocation_queue
                    .insert(bundle, prio as usize, hint);
            }
        }
    }

    pub fn process_bundle(
        &mut self,
        bundle: LiveBundleIndex,
        hint: PReg,
    ) -> Result<(), RegAllocError> {
        let class = self.ctx.spillsets[self.bundles[bundle].spillset].class;

        // Grab a hint from either the queue or our spillset, if any.
        let mut hint = if hint != PReg::invalid() {
            hint
        } else {
            self.ctx.spillsets[self.bundles[bundle].spillset].hint
        };
        if self.ctx.pregs[hint.index()].is_stack {
            hint = PReg::invalid();
        }
        // PLIRON (`PLIRON_RA2_COPYHINT`): the register of the heaviest
        // move neighbour already allocated (`ion/hints.rs`).
        match crate::copyhint_mode() {
            1 if hint == PReg::invalid() => hint = self.copy_hint(bundle),
            2 => {
                let c = self.copy_hint(bundle);
                if c != PReg::invalid() {
                    hint = c;
                }
            }
            _ => {}
        }
        // PLIRON (`PLIRON_RA2_MOVEHINT`): the register a program move
        // passes this value to (`ion/hints.rs`, `move_hint`).
        match crate::movehint_mode() {
            1 if hint == PReg::invalid() => hint = self.move_hint(bundle),
            2 => {
                let c = self.move_hint(bundle);
                if c != PReg::invalid() {
                    hint = c;
                }
            }
            _ => {}
        }
        trace!("process_bundle: bundle {bundle:?} hint {hint:?}");
        explain!("process {}", self.explain_bundle(bundle));

        let req = match self.compute_requirement(bundle) {
            Ok(req) => req,
            Err(conflict) => {
                trace!("conflict!: {:?}", conflict);
                explain!("  requirement conflict {:?}", conflict);
                // We have to split right away. We'll find a point to
                // split that would allow at least the first half of the
                // split to be conflict-free.
                debug_assert!(
                    !self.minimal_bundle(bundle),
                    "Minimal bundle with conflict!"
                );
                self.split_and_requeue_bundle(
                    bundle,
                    /* split_at_point = */ conflict.suggested_split_point(),
                    hint,
                    /* trim_ends_into_spill_bundle = */
                    conflict.should_trim_edges_around_split(),
                );
                return Ok(());
            }
        };

        // If no requirement at all (because no uses), and *if* a
        // spill bundle is already present, then move the LRs over to
        // the spill bundle right away.
        match req {
            Requirement::Any => {
                if let Some(spill) =
                    self.get_or_create_spill_bundle(bundle, /* create_if_absent = */ false)
                {
                    let empty_vec = LiveRangeList::new_in(self.ctx.bump());
                    let mut list =
                        core::mem::replace(&mut self.ctx.bundles[bundle].ranges, empty_vec);
                    for entry in &list {
                        self.ctx.ranges[entry.index].bundle = spill;
                    }
                    self.ctx.bundles[spill].ranges.extend(list.drain(..));
                    return Ok(());
                }
            }
            _ => {}
        }

        // Try to allocate!
        let mut attempts = 0;
        let mut scratch = core::mem::take(&mut self.ctx.scratch_conflicts);
        let mut lowest_cost_evict_conflict_set = core::mem::take(&mut self.ctx.scratch_bundle);
        'outer: loop {
            attempts += 1;
            trace!("attempt {}, req {:?}", attempts, req);
            debug_assert!(attempts < 100 * self.func.num_insts());

            let fixed_preg = match req {
                Requirement::FixedReg(preg) | Requirement::FixedStack(preg) => Some(preg),
                Requirement::Register | Requirement::Limit(..) => None,
                Requirement::Stack => {
                    // If we must be on the stack, mark our spillset
                    // as required immediately.
                    let spillset = self.bundles[bundle].spillset;
                    self.spillsets[spillset].required = true;
                    return Ok(());
                }

                Requirement::Any => {
                    self.ctx.spilled_bundles.push(bundle);
                    break;
                }
            };
            // Scan all pregs, or the one fixed preg, and attempt to allocate.

            let mut lowest_cost_evict_conflict_cost: Option<u32> = None;
            lowest_cost_evict_conflict_set.clear();

            let mut lowest_cost_split_conflict_cost: Option<u32> = None;
            let mut lowest_cost_split_conflict_point = ProgPoint::before(Inst::new(0));
            let mut lowest_cost_split_conflict_reg = PReg::invalid();
            let mut cold_fixed_conflict = false;

            // Heuristic: start the scan for an available
            // register at an offset influenced both by our
            // location in the code and by the bundle we're
            // considering. This has the effect of spreading
            // demand more evenly across registers.
            let scan_offset = self.ctx.ranges[self.bundles[bundle].ranges[0].index]
                .range
                .from
                .inst()
                .index()
                + bundle.index();

            self.ctx.output.stats.process_bundle_reg_probe_start_any += 1;
            let limit = self.bundles[bundle].limit.map(|l| l as usize);
            for preg in RegTraversalIter::new(
                self.env,
                class,
                fixed_preg,
                hint.as_valid(),
                scan_offset,
                limit,
            ) {
                self.ctx.output.stats.process_bundle_reg_probes_any += 1;
                let preg_idx = PRegIndex::new(preg.index());
                trace!("trying preg {:?}", preg_idx);

                let scan_limit_cost = match (
                    lowest_cost_evict_conflict_cost,
                    lowest_cost_split_conflict_cost,
                ) {
                    (Some(a), Some(b)) => Some(core::cmp::max(a, b)),
                    _ => None,
                };
                match self.try_to_allocate_bundle_to_reg(
                    bundle,
                    preg_idx,
                    scan_limit_cost,
                    &mut scratch,
                ) {
                    AllocRegResult::Allocated(alloc) => {
                        explain!("  -> {:?} gets {:?}", bundle, alloc);
                        self.ctx.output.stats.process_bundle_reg_success_any += 1;
                        trace!(" -> allocated to any {:?}", preg_idx);
                        self.ctx.spillsets[self.ctx.bundles[bundle].spillset].hint =
                            alloc.as_reg().unwrap();
                        // Success, return scratch memory to context and finish
                        break 'outer;
                    }
                    AllocRegResult::Conflict(bundles, first_conflict_point) => {
                        trace!(
                            " -> conflict with bundles {:?}, first conflict at {:?}",
                            bundles,
                            first_conflict_point
                        );

                        let conflict_cost = self.maximum_spill_weight_in_bundle_set(bundles);

                        if lowest_cost_evict_conflict_cost.is_none()
                            || conflict_cost < lowest_cost_evict_conflict_cost.unwrap()
                        {
                            lowest_cost_evict_conflict_cost = Some(conflict_cost);
                            lowest_cost_evict_conflict_set.clear();
                            lowest_cost_evict_conflict_set.extend(bundles);
                        }

                        let hot = self.ctx.cfginfo.hot_bonus[self.ctx.cfginfo.insn_block
                            [first_conflict_point.inst().index()]
                        .index()];
                        let move_cost = spill_weight_from_hot(
                            OperandConstraint::Reg,
                            hot,
                            /* is_def = */ true,
                            self.ctx.cfginfo.freq_multiplicative(),
                        )
                        .to_int();
                        if lowest_cost_split_conflict_cost.is_none()
                            || (conflict_cost + move_cost)
                                < lowest_cost_split_conflict_cost.unwrap()
                        {
                            lowest_cost_split_conflict_cost = Some(conflict_cost + move_cost);
                            lowest_cost_split_conflict_point = first_conflict_point;
                            lowest_cost_split_conflict_reg = preg;
                        }
                    }
                    AllocRegResult::ConflictWithFixed(max_cost, point) => {
                        trace!(
                            " -> conflict with fixed alloc; cost of other bundles up to point is {}, conflict at {:?}",
                            max_cost, point
                        );
                        explain!(
                            "    fixed-conflict on {:?} at {:?} max_cost {}",
                            preg_idx,
                            point,
                            max_cost
                        );

                        let point_block = self.ctx.cfginfo.insn_block[point.inst().index()];
                        cold_fixed_conflict |= self.ctx.cfginfo.cold[point_block.index()];

                        let hot = self.ctx.cfginfo.hot_bonus[point_block.index()];
                        let move_cost = spill_weight_from_hot(
                            OperandConstraint::Reg,
                            hot,
                            /* is_def = */ true,
                            self.ctx.cfginfo.freq_multiplicative(),
                        )
                        .to_int();

                        if lowest_cost_split_conflict_cost.is_none()
                            || (max_cost + move_cost) < lowest_cost_split_conflict_cost.unwrap()
                        {
                            lowest_cost_split_conflict_cost = Some(max_cost + move_cost);
                            lowest_cost_split_conflict_point = point;
                            lowest_cost_split_conflict_reg = preg;
                        }
                    }
                    AllocRegResult::ConflictHighCost => {
                        // Simply don't consider -- we already have
                        // a lower-cost conflict bundle option
                        // to evict.
                        continue;
                    }
                }
            }

            // Otherwise, we *require* a register, but didn't fit into
            // any with current bundle assignments. Hence, we will need
            // to either split or attempt to evict some bundles.

            trace!(
                " -> lowest cost evict: set {:?}, cost {:?}",
                lowest_cost_evict_conflict_set,
                lowest_cost_evict_conflict_cost,
            );
            trace!(
                " -> lowest cost split: cost {:?}, point {:?}, reg {:?}",
                lowest_cost_split_conflict_cost,
                lowest_cost_split_conflict_point,
                lowest_cost_split_conflict_reg
            );

            // If we reach here, we *must* have an option either to split or evict.
            debug_assert!(
                lowest_cost_split_conflict_cost.is_some()
                    || lowest_cost_evict_conflict_cost.is_some()
            );

            let our_spill_weight = self.bundle_spill_weight(bundle);
            trace!(" -> our spill weight: {}", our_spill_weight);

            // We detect the "too-many-live-registers" case here and
            // return an error cleanly, rather than panicking, because
            // the regalloc.rs fuzzer depends on the register
            // allocator to correctly reject impossible-to-allocate
            // programs in order to discard invalid test cases.
            if self.minimal_bundle(bundle)
                && (attempts >= 2
                    || lowest_cost_evict_conflict_cost.is_none()
                    || lowest_cost_evict_conflict_cost.unwrap() >= our_spill_weight)
            {
                // A minimal bundle pinned to one physical register cannot
                // move, and a fixed reservation on that register (a clobber
                // is modeled as one) cannot be evicted. The overlap is
                // illegal: a clobber must not collide with a fixed def or
                // late use. Reject it instead of panicking.
                if matches!(req, Requirement::FixedReg(_))
                    && lowest_cost_evict_conflict_cost.is_none()
                {
                    return Err(RegAllocError::TooManyLiveRegs);
                }
                if matches!(req, Requirement::Register | Requirement::Limit(_)) {
                    // Check if this is a too-many-live-registers situation.
                    let range = self.ctx.bundles[bundle].ranges[0].range;
                    trace!("checking for too many live regs");
                    let mut min_bundles_assigned = 0;
                    let mut fixed_assigned = 0;
                    let mut total_regs = 0;
                    for preg in self.env.preferred_regs_by_class[class as u8 as usize]
                        .into_iter()
                        .chain(self.env.non_preferred_regs_by_class[class as u8 as usize])
                    {
                        trace!(" -> PR {:?}", preg);
                        let start = LiveRangeKey::from_range(&CodeRange {
                            from: range.from.prev(),
                            to: range.from.prev(),
                        });
                        for (key, lr) in self.ctx.pregs[preg.index()]
                            .allocations
                            .btree
                            .range(start..)
                        {
                            let preg_range = key.to_range();
                            if preg_range.to <= range.from {
                                continue;
                            }
                            if preg_range.from >= range.to {
                                break;
                            }
                            if lr.is_valid() {
                                if self.minimal_bundle(self.ranges[*lr].bundle) {
                                    trace!("  -> min bundle {:?}", lr);
                                    min_bundles_assigned += 1;
                                } else {
                                    trace!("  -> non-min bundle {:?}", lr);
                                }
                            } else {
                                trace!("  -> fixed bundle");
                                fixed_assigned += 1;
                            }
                        }

                        // We also need to discard any registers that do not fit
                        // under the limit--we cannot allocate to them.
                        if let Requirement::Limit(limit) = req {
                            if preg.hw_enc() >= limit as usize {
                                continue;
                            }
                        }

                        total_regs += 1;
                    }
                    trace!(
                        " -> total {}, fixed {}, min {}",
                        total_regs,
                        fixed_assigned,
                        min_bundles_assigned
                    );
                    if min_bundles_assigned + fixed_assigned >= total_regs {
                        return Err(RegAllocError::TooManyLiveRegs);
                    }
                }

                panic!(
                    "Could not allocate minimal bundle, but the allocation problem should be possible to solve"
                );
            }

            // If our bundle's weight is less than or equal to(*) the
            // evict cost, choose to split.  Also pick splitting if
            // we're on our second or more attempt and we didn't
            // allocate.  Also pick splitting if the conflict set is
            // empty, meaning a fixed conflict that can't be evicted.
            //
            // (*) the "equal to" part is very important: it prevents
            // an infinite loop where two bundles with equal spill
            // cost continually evict each other in an infinite
            // allocation loop. In such a case, the first bundle in
            // wins, and the other splits.
            //
            // Note that we don't split if the bundle is minimal.
            if !self.minimal_bundle(bundle)
                && (attempts >= 2
                    || lowest_cost_evict_conflict_cost.is_none()
                    || our_spill_weight <= lowest_cost_evict_conflict_cost.unwrap())
            {
                trace!(
                    " -> deciding to split: our spill weight is {}",
                    self.bundle_spill_weight(bundle)
                );
                if crate::explain_on() {
                    let conf: alloc::vec::Vec<alloc::string::String> = lowest_cost_evict_conflict_set
                        .iter()
                        .map(|&b| self.explain_bundle(b))
                        .collect();
                    explain!(
                        "  -> split {:?} (w={}) at {:?}; cheapest conflict set cost {:?}: {:?}",
                        bundle,
                        our_spill_weight,
                        lowest_cost_split_conflict_point,
                        lowest_cost_evict_conflict_cost,
                        conf
                    );
                }
                // PLIRON `PLIRON_RA2_FIXDETACH=1`: a bundle pinned to one
                // register by a few of its uses is cut around the first of
                // them (`ion/fixdetach.rs`); the splits below would leave
                // every piece pinned to the register it just lost.
                if matches!(crate::fixdetach_mode(), 1 | 2 | 4 | 5 | 6)
                    && matches!(req, Requirement::FixedReg(_))
                    && self.try_fixed_detach(bundle, false)
                {
                    break 'outer;
                }
                // PLIRON `PLIRON_RA2_HOLEVICT` (`=0` off): a bundle inside one small
                // cycle takes the register of bundles that only pass
                // through the cycle, which are split around it
                // (`ion/holevict.rs`). Before the region split: that one
                // places this bundle, and inside the loop there is no
                // register left to place it in.
                if crate::holevict_on()
                    && matches!(req, Requirement::Register)
                    && self.try_hole_evict(bundle, class, hint, &mut scratch)
                {
                    break 'outer;
                }
                // PLIRON `PLIRON_RA2_REGION=1`: decide per block where the
                // bundle lives in one register and where on the stack
                // (`ion/regionsplit.rs`) instead of splitting at the first
                // conflict. This intentionally keeps the region splitter's
                // original precedence over point splitting; upstream's cold
                // split below remains the targeted fallback when region
                // splitting is off or declines.
                if crate::region_on()
                    && fixed_preg.is_none()
                    && self.try_region_split(bundle, hint)
                {
                    break 'outer;
                }
                let bundle_start = self.ctx.bundles[bundle].ranges[0].range.from;
                let mut split_at_point =
                    core::cmp::max(lowest_cost_split_conflict_point, bundle_start);
                let requeue_with_reg = lowest_cost_split_conflict_reg;

                // If a fixed reservation (e.g. a call's clobbers) in cold
                // code is in the way, first split off the cold portion of
                // the bundle, so that the conflict is resolved, and any
                // resulting spills and reloads placed, within cold code.
                if cold_fixed_conflict && self.try_split_off_cold(bundle, requeue_with_reg) {
                    break 'outer;
                }

                // Adjust `split_at_point` if it is within a deeper loop
                // than the bundle start -- hoist it to just before the
                // first loop header it encounters.
                let bundle_start_depth = self.ctx.cfginfo.approx_loop_depth
                    [self.ctx.cfginfo.insn_block[bundle_start.inst().index()].index()];
                let split_at_depth = self.ctx.cfginfo.approx_loop_depth
                    [self.ctx.cfginfo.insn_block[split_at_point.inst().index()].index()];
                if split_at_depth > bundle_start_depth {
                    for block in (self.ctx.cfginfo.insn_block[bundle_start.inst().index()].index()
                        + 1)
                        ..=self.ctx.cfginfo.insn_block[split_at_point.inst().index()].index()
                    {
                        if self.ctx.cfginfo.approx_loop_depth[block] > bundle_start_depth {
                            split_at_point = self.ctx.cfginfo.block_entry[block];
                            break;
                        }
                    }
                }

                // PLIRON `PLIRON_RA2_FREQSPLIT=1`: put the split where its
                // move is cheapest. The split's move runs at the frequency
                // of the point it lands on: inside a block, that block's;
                // at a block's entry, the forward edges into it (a loop
                // header's back edge connects the second piece to itself
                // and carries no move), each at most `min(pred, block)`.
                // Scan the block boundaries between the bundle's start
                // and the conflict (the range the depth hoist above walks)
                // and take the cheapest, keeping the later point on ties.
                // With the frequency weights (`PLIRON_RA2_FREQ`) this is
                // LLVM's region split in spirit: the reload lands on the
                // coldest edge before the hot region, not on the first
                // loop entry or at the conflict itself.
                if crate::freqsplit_on() {
                    let cfg = &self.ctx.cfginfo;
                    let sb = cfg.insn_block[bundle_start.inst().index()].index();
                    let cb = cfg.insn_block[split_at_point.inst().index()].index();
                    let at_conflict = split_at_point;
                    let mut best_cost = cfg.hot_bonus[cb];
                    let mut best = split_at_point;
                    for b in (sb + 1)..=cb {
                        let entry = cfg.block_entry[b];
                        if entry <= bundle_start || entry > at_conflict {
                            continue;
                        }
                        let hb = cfg.hot_bonus[b];
                        let preds = self.func.block_preds(Block::new(b));
                        let mut c = 0.0f32;
                        let mut any = false;
                        for &p in preds {
                            if p.index() < b {
                                c += hb.min(cfg.hot_bonus[p.index()]);
                                any = true;
                            }
                        }
                        if !any {
                            c = hb;
                        }
                        if c < best_cost {
                            best_cost = c;
                            best = entry;
                        }
                    }
                    if best != split_at_point {
                        explain!(
                            "  freqsplit {:?}: conflict in block {cb} (cost {}) -> block entry {:?} (cost {})",
                            bundle, cfg.hot_bonus[cb], best, best_cost
                        );
                        split_at_point = best;
                    }
                }

                // PLIRON `PLIRON_RA2_LOOPSPLIT=1`: isolate the loop around
                // the conflict. A bundle that starts before the loop splits
                // at its entry (as above); one that starts inside it but
                // runs past it splits at its exit, so the in-loop piece is
                // a dense bundle of its own. Without this the remainder
                // keeps re-splitting at its own start, peels one use at a
                // time and falls back to per-use reloads inside the loop
                // (regex's `exec_byte` byte, pulldown's closure state).
                let mut loop_split = false;
                if crate::loopsplit_on() {
                    // Isolate the innermost cycle around the bundle's
                    // hottest use: the shortest back edge `u -> h` with
                    // `h <= use block <= u`, over all uses. Not the cycle
                    // around the conflict: pulldown's byte-scan LUT pointer
                    // conflicts in the special-byte handler but is used only
                    // in the three-block scan loop. Loops sharing a header
                    // (that scan loop and the handler both jump back to it)
                    // have one depth; the shortest back edge still separates
                    // them.
                    let cfg = &self.ctx.cfginfo;
                    let nb = cfg.approx_loop_depth.len();
                    let bundle_end = self.ctx.bundles[bundle].ranges.last().unwrap().range.to;
                    let mut best: Option<(u32, u32)> = None;
                    for entry in &self.ctx.bundles[bundle].ranges {
                        for u in &self.ctx.ranges[entry.index].uses {
                            let ub = cfg.insn_block[u.pos.inst().index()].index();
                            let e = cfg.innermost_cycle[ub];
                            if e.0 != u32::MAX && best.is_none_or(|(bh, bs)| e.1 - e.0 < bs - bh) {
                                best = Some(e);
                            }
                        }
                    }
                    let cycle_insts = |(h, u): (u32, u32)| {
                        cfg.block_exit[u as usize].inst().index().saturating_sub(cfg.block_entry[h as usize].inst().index())
                    };
                    let best = best.filter(|&e| cycle_insts(e) <= crate::loopsplit_max());
                    if let Some((h, u)) = best {
                        let region_start = cfg.block_entry[h as usize];
                        if bundle_start < region_start && region_start < bundle_end {
                            split_at_point = region_start;
                            loop_split = true;
                        } else if (u as usize) + 1 < nb {
                            let region_end = cfg.block_entry[u as usize + 1];
                            if bundle_start < region_end && region_end < bundle_end {
                                split_at_point = region_end;
                                loop_split = true;
                            }
                        }
                        explain!("  loopsplit {:?}: hottest-use cycle blocks {h}..={u}, split at {:?}", bundle, split_at_point);
                    }
                }

                // A loop piece keeps its whole span: trimming it to its uses
                // would drop the register across the back edge and reload
                // it every iteration anyway.
                self.split_and_requeue_bundle(
                    bundle,
                    split_at_point,
                    requeue_with_reg,
                    /* should_trim = */ !loop_split,
                );

                // Success, return scratch memory to context and finish
                break 'outer;
            } else {
                // Evict all bundles in `conflicting bundles` and try again.
                self.ctx.output.stats.evict_bundle_event += 1;
                for &bundle in &lowest_cost_evict_conflict_set {
                    trace!(" -> evicting {:?}", bundle);
                    explain!("  -> evict {}", self.explain_bundle(bundle));
                    self.evict_bundle(bundle);
                    self.ctx.output.stats.evict_bundle_count += 1;
                }
            }
        }

        self.ctx.scratch_conflicts = scratch;
        self.ctx.scratch_bundle = lowest_cost_evict_conflict_set;
        return Ok(());
    }
}

/// Compute the minimal range that covers a given use in a minimal
/// bundle. This definition needs to be consistent between bundle
/// property computation and minimal-range splitting (fallback
/// splitting).
///
/// The cases are:
/// - early def: whole instruction
/// - late def: Late only
/// - early use: Early only
/// - late use: whole instruction
fn minimal_range_for_use(u: &Use) -> CodeRange {
    let early = ProgPoint::before(u.pos.inst());
    let late = ProgPoint::after(u.pos.inst());
    let next_early = ProgPoint::before(u.pos.inst().next());
    match (u.pos.pos(), u.operand.kind()) {
        (InstPosition::Before, OperandKind::Def) => CodeRange {
            from: early,
            to: next_early,
        },
        (InstPosition::Before, OperandKind::Use) => CodeRange {
            from: early,
            to: late,
        },
        (InstPosition::After, OperandKind::Def) => CodeRange {
            from: late,
            to: next_early,
        },
        (InstPosition::After, OperandKind::Use) => CodeRange {
            from: early,
            to: next_early,
        },
    }
}


impl<'a, F: Function> Env<'a, F> {
    /// PLIRON (`PLIRON_RA2_USESPLIT`): instead of minimal bundles, cut at
    /// the largest gap between uses so each dense use cluster can keep a
    /// register (LLVM local / use-cluster split). Returns false when the
    /// gap is below `PLIRON_RA2_USESPLIT_GAP` (default 128) or the split
    /// point is not interior.
    ///
    /// Default also requires the bundle's code range to sit in one block
    /// (`PLIRON_RA2_USESPLIT_MULTIBLOCK=1` lifts that): multi-block cuts
    /// cost pulldown `HtmlWriter::run` / `item_to_event` ~+89k while the
    /// blake3 win is a single 832-inst block.
    pub(crate) fn try_use_cluster_split(
        &mut self,
        bundle: LiveBundleIndex,
        hint: PReg,
    ) -> bool {
        let bundle_start = self.ctx.bundles[bundle].ranges.first().unwrap().range.from;
        let bundle_end = self.ctx.bundles[bundle].ranges.last().unwrap().range.to;
        let b0 = self.ctx.cfginfo.insn_block[bundle_start.inst().index()];
        let b1 = self.ctx.cfginfo.insn_block[bundle_end.prev().inst().index()];
        if b0 != b1 && !crate::usesplit_multiblock() {
            return false;
        }
        let mut use_insts: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
        for entry in &self.ctx.bundles[bundle].ranges {
            for u in &self.ctx.ranges[entry.index].uses {
                use_insts.push(u.pos.inst().index());
            }
        }
        if use_insts.len() < 2 {
            return false;
        }
        use_insts.sort_unstable();
        use_insts.dedup();
        let min_gap = crate::usesplit_min_gap();
        let mut best_gap = 0usize;
        let mut best_after = 0usize;
        for w in use_insts.windows(2) {
            let gap = w[1].saturating_sub(w[0]);
            if gap > best_gap {
                best_gap = gap;
                best_after = w[0];
            }
        }
        if best_gap < min_gap {
            return false;
        }
        // Split just after the earlier use of the gap (Before of next inst).
        let split_inst = best_after + 1;
        let split_at = ProgPoint::before(Inst::new(split_inst));
        if split_at <= bundle_start || split_at >= bundle_end {
            return false;
        }
        let spillset = self.ctx.bundles[bundle].spillset;
        self.ctx.spillsets[spillset].use_cluster_done = true;
        // One more normal split after the cluster cut.
        self.ctx.spillsets[spillset].splits = crate::max_splits().saturating_sub(1);
        self.ctx.output.stats.splits_use_cluster += 1;
        explain!(
            "  use-cluster-split {} gap={} after_inst={}",
            self.explain_bundle(bundle),
            best_gap,
            best_after
        );
        self.split_and_requeue_bundle(bundle, split_at, hint, /*trim*/ true);
        true
    }


    /// PLIRON: cut live range `orig` at `at` (strictly inside it, a block
    /// boundary). `orig` keeps `[from, at)`; the new range gets `[at, to)`
    /// with the uses from `at` on and is appended to the vreg's range list
    /// (sorted after allocation, as for any split). The caller puts both
    /// pieces into bundles. This is the generic range-splitting primitive
    /// used by region splitting; the COLDSPLIT heuristic that introduced it
    /// was dropped in the 0.15.4 rebase.
    pub(crate) fn split_range_at(&mut self, orig: LiveRangeIndex, at: ProgPoint) -> LiveRangeIndex {
        debug_assert!(self.ctx.ranges[orig].range.from < at && at < self.ctx.ranges[orig].range.to);
        debug_assert!(at.pos() == InstPosition::Before);
        let to = self.ctx.ranges[orig].range.to;
        let new_lr = self
            .ctx
            .ranges
            .add(CodeRange { from: at, to }, self.ctx.scratch_bump.clone());
        self.ctx.ranges[new_lr].vreg = self.ctx.ranges[orig].vreg;
        let first_use = self.ctx.ranges[orig]
            .uses
            .iter()
            .position(|u| u.pos >= at)
            .unwrap_or(self.ctx.ranges[orig].uses.len());
        let mut rest_uses = UseList::new_in(self.ctx.bump());
        rest_uses.extend(self.ctx.ranges[orig].uses.iter().cloned().skip(first_use));
        self.ctx.ranges[new_lr].uses = rest_uses;
        self.ctx.ranges[orig].uses.truncate(first_use);
        self.ctx.ranges[orig].uses.shrink_to_fit();
        self.ctx.ranges[orig].range.to = at;
        self.recompute_range_properties(orig);
        self.recompute_range_properties(new_lr);
        let range = self.ctx.ranges[new_lr].range;
        let vreg = self.ctx.ranges[new_lr].vreg;
        self.ctx.vregs[vreg].ranges.push(LiveRangeListEntry {
            range,
            index: new_lr,
        });
        new_lr
    }

    /// PLIRON explain: `bundle(vregs) [from..to) w=weight depth=d..d`.
    pub(crate) fn explain_bundle(&self, bundle: LiveBundleIndex) -> alloc::string::String {
        let ranges = &self.ctx.bundles[bundle].ranges;
        let mut vregs: alloc::vec::Vec<usize> = ranges
            .iter()
            .map(|e| self.ctx.ranges[e.index].vreg)
            .filter(|v| v.is_valid())
            .map(|v| v.index())
            .collect();
        vregs.sort_unstable();
        vregs.dedup();
        let (from, to) = match (ranges.first(), ranges.last()) {
            (Some(a), Some(b)) => (a.range.from.inst().index(), b.range.to.inst().index()),
            _ => (0, 0),
        };
        let nuses: usize = ranges.iter().map(|e| self.ctx.ranges[e.index].uses.len()).sum();
        let depth = |i: usize| {
            let i = i.min(self.ctx.cfginfo.insn_block.len().saturating_sub(1));
            self.ctx.cfginfo.approx_loop_depth[self.ctx.cfginfo.insn_block[i].index()]
        };
        alloc::format!(
            "{bundle:?}(v{:?}) [{from}..{to}) uses={nuses} w={} min={} depth {}..{}",
            vregs,
            self.ctx.bundles[bundle].cached_spill_weight(),
            self.minimal_bundle(bundle),
            depth(from),
            depth(to.saturating_sub(1)),
        )
    }
}
