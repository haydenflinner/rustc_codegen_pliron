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

//! Spillslot allocation.

use super::{
    AllocRegResult, Env, LiveRangeKey, PRegIndex, RegTraversalIter, SpillSetIndex, SpillSlotData,
    SpillSlotIndex,
};
use crate::{
    ion::data_structures::CodeRange, Allocation, Ctx, Edit, Function, FxHashMap, FxHashSet, Inst,
    InstPosition, RegClass, SpillSlot,
};
use alloc::vec;
use alloc::vec::Vec;
use smallvec::SmallVec;

/// PLIRON (`PLIRON_RA2_SLOTLIVE`): sort and coalesce overlapping or
/// adjoining live ranges, preserving holes. Slot sharing may use a hole,
/// but never a point covered by one of these pieces.
fn coalesce_ranges(l: &mut Vec<CodeRange>) {
    if l.is_empty() {
        return;
    }
    l.sort_unstable_by_key(|r| r.from);
    let mut w = 0;
    for i in 1..l.len() {
        if l[i].from <= l[w].to {
            if l[i].to > l[w].to {
                l[w].to = l[i].to;
            }
        } else {
            w += 1;
            l[w] = l[i];
        }
    }
    l.truncate(w + 1);
}

impl<'a, F: Function> Env<'a, F> {
    pub fn try_allocating_regs_for_spilled_bundles(&mut self) {
        trace!("allocating regs for spilled bundles");
        let mut scratch = core::mem::take(&mut self.ctx.scratch_conflicts);
        for i in 0..self.ctx.spilled_bundles.len() {
            let bundle = self.ctx.spilled_bundles[i]; // don't borrow self

            if self.ctx.bundles[bundle].ranges.is_empty() {
                continue;
            }

            let class = self.ctx.spillsets[self.ctx.bundles[bundle].spillset].class;
            let hint = self.ctx.spillsets[self.ctx.bundles[bundle].spillset]
                .hint
                .as_valid();

            // This may be an empty-range bundle whose ranges are not
            // sorted; sort all range-lists again here.
            self.ctx.bundles[bundle]
                .ranges
                .sort_unstable_by_key(|entry| entry.range.from);

            let mut success = false;
            self.ctx.output.stats.spill_bundle_reg_probes += 1;
            let limit = self.bundles[bundle].limit.map(|l| l as usize);
            for preg in RegTraversalIter::new(self.env, class, None, hint, bundle.index(), limit) {
                trace!("trying bundle {:?} to preg {:?}", bundle, preg);
                let preg_idx = PRegIndex::new(preg.index());
                // Only a conflict-free register is taken, so stop at the
                // first conflict with a nonzero spill weight.
                if let AllocRegResult::Allocated(_) =
                    self.try_to_allocate_bundle_to_reg(bundle, preg_idx, Some(0), &mut scratch)
                {
                    self.ctx.output.stats.spill_bundle_reg_success += 1;
                    success = true;
                    break;
                }
            }

            if !success {
                trace!(
                    "spilling bundle {:?}: marking spillset {:?} as required",
                    bundle,
                    self.ctx.bundles[bundle].spillset
                );
                self.ctx.spillsets[self.ctx.bundles[bundle].spillset].required = true;
            }
        }
        self.ctx.scratch_conflicts = scratch;
    }

    pub fn spillslot_can_fit_spillset(
        &mut self,
        spillslot: SpillSlotIndex,
        spillset: SpillSetIndex,
    ) -> bool {
        !self.ctx.spillslots[spillslot.index()]
            .ranges
            .btree
            .contains_key(&LiveRangeKey::from_range(
                &self.ctx.spillsets[spillset].range,
            ))
    }

    pub fn allocate_spillset_to_spillslot(
        &mut self,
        spillset: SpillSetIndex,
        spillslot: SpillSlotIndex,
    ) {
        self.ctx.spillsets[spillset].slot = spillslot;

        let res = self.ctx.spillslots[spillslot.index()].ranges.btree.insert(
            LiveRangeKey::from_range(&self.ctx.spillsets[spillset].range),
            spillset,
        );

        debug_assert!(res.is_none());
    }

    /// PLIRON (`PLIRON_RA2_SLOTLIVE=1`): per required spillset, the
    /// disjoint union of the live ranges of every range in it (all its
    /// bundles, in registers or not), sorted. Empty for the others.
    fn spillset_live_ranges(&self) -> Vec<Vec<CodeRange>> {
        let mut out: Vec<Vec<CodeRange>> = vec![Vec::new(); self.ctx.spillsets.len()];
        for v in self.ctx.vregs.iter() {
            for e in v.ranges.iter() {
                let r = &self.ctx.ranges[e.index];
                if r.bundle.is_invalid() {
                    continue;
                }
                let ss = self.ctx.bundles[r.bundle].spillset;
                if ss.is_invalid() || !self.ctx.spillsets[ss].required {
                    continue;
                }
                if r.range.from < r.range.to {
                    out[ss.index()].push(r.range);
                }
            }
        }
        for l in out.iter_mut() {
            coalesce_ranges(l);
        }
        out
    }

    fn place_spillset(
        &mut self,
        spillset: SpillSetIndex,
        spillslot: SpillSlotIndex,
        ranges: Option<&[CodeRange]>,
    ) {
        match ranges {
            None => self.allocate_spillset_to_spillslot(spillset, spillslot),
            Some(rs) => {
                self.ctx.spillsets[spillset].slot = spillslot;
                let bt = &mut self.ctx.spillslots[spillslot.index()].ranges.btree;
                for r in rs {
                    let res = bt.insert(LiveRangeKey::from_range(r), spillset);
                    debug_assert!(res.is_none());
                }
            }
        }
    }

    pub fn allocate_spillslots(&mut self) {
        // PLIRON (`PLIRON_RA2_SLOTLIVE=1`): spillsets share a slot when
        // their live ranges are disjoint, not only their extents (LLVM's
        // stack-slot colouring by live interval), and more slots are probed.
        let live = if crate::slotlive_on() {
            Some(self.spillset_live_ranges())
        } else {
            None
        };
        let max_attempts: usize = if live.is_some() { crate::slotlive_probes() } else { 10 };

        for spillset in 0..self.ctx.spillsets.len() {
            trace!("allocate spillslot: {}", spillset);
            let spillset = SpillSetIndex::new(spillset);
            if !self.ctx.spillsets[spillset].required {
                continue;
            }
            // A spillset none of whose ranges is known (should not happen)
            // falls back to its extent.
            let ranges: Option<&[CodeRange]> = live
                .as_ref()
                .map(|l| l[spillset.index()].as_slice())
                .filter(|l| !l.is_empty());
            let class = self.ctx.spillsets[spillset].class as usize;
            // Try a few existing spillslots.
            let mut i = self.ctx.slots_by_class[class].probe_start;
            let mut success = false;
            // Never probe the same element more than once: limit the
            // attempt count to the number of slots in existence.
            for _attempt in
                0..core::cmp::min(self.ctx.slots_by_class[class].slots.len(), max_attempts)
            {
                // Note: this indexing of `slots` is always valid
                // because either the `slots` list is empty and the
                // iteration limit above consequently means we don't
                // run this loop at all, or else `probe_start` is
                // in-bounds (because it is made so below when we add
                // a slot, and it always takes on the last index `i`
                // after this loop).
                let spillslot = self.ctx.slots_by_class[class].slots[i];

                let fits = match ranges {
                    Some(rs) => {
                        let bt = &self.ctx.spillslots[spillslot.index()].ranges.btree;
                        !rs.iter().any(|r| bt.contains_key(&LiveRangeKey::from_range(r)))
                    }
                    None => self.spillslot_can_fit_spillset(spillslot, spillset),
                };
                if fits {
                    self.place_spillset(spillset, spillslot, ranges);
                    success = true;
                    self.ctx.slots_by_class[class].probe_start = i;
                    break;
                }

                i = self.ctx.slots_by_class[class].next_index(i);
            }

            if !success {
                // Allocate a new spillslot.
                let spillslot = SpillSlotIndex::new(self.ctx.spillslots.len());
                self.ctx.spillslots.push(SpillSlotData {
                    ranges: self.ctx.scratch_spillset_pool.pop().unwrap_or_default(),
                    alloc: Allocation::none(),
                    slots: self.func.spillslot_size(self.ctx.spillsets[spillset].class) as u32,
                });
                self.ctx.slots_by_class[class].slots.push(spillslot);
                self.ctx.slots_by_class[class].probe_start =
                    self.ctx.slots_by_class[class].slots.len() - 1;

                self.place_spillset(spillset, spillslot, ranges);
            }
        }

        // Assign actual slot indices to spillslots.
        for i in 0..self.ctx.spillslots.len() {
            self.ctx.spillslots[i].alloc = self.allocate_spillslot(self.ctx.spillslots[i].slots);
        }

        trace!("spillslot allocator done");
    }

    pub fn allocate_spillslot(&mut self, size: u32) -> Allocation {
        let mut offset = self.ctx.output.num_spillslots as u32;
        // Align up to `size`.
        debug_assert!(size.is_power_of_two());
        offset = (offset + size - 1) & !(size - 1);
        let slot = if self.func.multi_spillslot_named_by_last_slot() {
            offset + size - 1
        } else {
            offset
        };
        offset += size;
        self.ctx.output.num_spillslots = offset as _;
        Allocation::stack(SpillSlot::new(slot as usize))
    }
}

/// PLIRON: first aligned `need`-word free range in `used`, bottom-up.
fn first_fit(used: &[bool], need: usize, align: usize) -> Option<usize> {
    let mut i = 0;
    while i + need <= used.len() {
        if i % align == 0 && used[i..i + need].iter().all(|&u| !u) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// PLIRON: apply a slot-word permutation everywhere a stack allocation
/// appears. The caller must have validated every reference against `new_of`'s
/// extent map first; a missing entry means "keep the old word" here only so an
/// unpicked padding word is harmless.
fn apply_slot_remap(ctx: &mut Ctx, new_of: &FxHashMap<u32, u32>) {
    let remap = |a: &mut Allocation| {
        if let Some(sl) = a.as_stack() {
            if let Some(&ni) = new_of.get(&(sl.index() as u32)) {
                *a = Allocation::stack(SpillSlot::new(ni as usize));
            }
        }
    };
    for (_, edit) in ctx.output.edits.iter_mut() {
        let Edit::Move { from, to } = edit;
        remap(from);
        remap(to);
    }
    for a in ctx.output.allocs.iter_mut() {
        remap(a);
    }
    for (_, _, _, a) in ctx.output.debug_locations.iter_mut() {
        remap(a);
    }
    for sd in ctx.spillslots.iter_mut() {
        remap(&mut sd.alloc);
    }
    for class in 0..3 {
        for a in ctx.extra_spillslots_by_class[class].iter_mut() {
            remap(a);
        }
    }
}

/// PLIRON: bottom-up placement of `(slot word, word size, hotness)` entries.
/// Hottest first; equal-hot larger sizes first (less fragmentation), then the
/// old word for determinism. The result is an injective relocation inside
/// `[0, total)` respecting each slot's power-of-two size/alignment.
fn bottom_up_hot_layout(
    total: usize,
    slots: &[(u32, u32, f32)],
) -> Option<FxHashMap<u32, u32>> {
    let mut order = slots.to_vec();
    order.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then(b.1.cmp(&a.1))
            .then(a.0.cmp(&b.0))
    });
    let mut used = vec![false; total];
    let mut new_of: FxHashMap<u32, u32> = FxHashMap::default();
    for (slot, size, _) in order {
        let size = size as usize;
        let base = first_fit(&used, size, size)?;
        new_of.insert(slot, base as u32);
        for u in &mut used[base..base + size] {
            *u = true;
        }
    }
    Some(new_of)
}

/// PLIRON: on frameless rsp-relative x64 the low end of the spill area is the
/// cheap end (`disp8` covers the first sixteen 8-byte words), unlike AArch64's
/// fp-relative pairing window at the top. Rank every slot by frequency-weighted
/// references — both inserted spill/reload edits and stack operands of real
/// instructions — and pack the ranking bottom-up. This is a pure permutation,
/// just like the pairing layout below.
fn slot_hot_layout<F: Function>(func: &F, ctx: &mut Ctx, info: &FxHashMap<u32, (u32, u8)>) {
    let mut hot: FxHashMap<u32, f32> = FxHashMap::default();
    fn tally(
        a: &Allocation,
        info: &FxHashMap<u32, (u32, u8)>,
        hot: &mut FxHashMap<u32, f32>,
        weight: f32,
    ) {
        if let Some(sl) = a.as_stack() {
            let s = sl.index() as u32;
            if info.contains_key(&s) {
                *hot.entry(s).or_insert(0.0) += weight;
            }
        }
    }

    for inst in 0..func.num_insts() {
        let inst = Inst::new(inst);
        let block = ctx.cfginfo.insn_block[inst.index()].index();
        let weight = ctx.cfginfo.hot_bonus[block];
        for a in ctx.output.inst_allocs(inst) {
            tally(a, info, &mut hot, weight);
        }
    }
    for (p, edit) in &ctx.output.edits {
        let block = ctx.cfginfo.insn_block[p.inst().index()].index();
        let weight = ctx.cfginfo.hot_bonus[block];
        let Edit::Move { from, to } = edit;
        tally(from, info, &mut hot, weight);
        tally(to, info, &mut hot, weight);
    }

    let weighted: Vec<(u32, u32, f32)> = info
        .iter()
        .map(|(&slot, &(size, _))| (slot, size, hot.get(&slot).copied().unwrap_or(0.0)))
        .collect();
    if let Some(new_of) = bottom_up_hot_layout(ctx.output.num_spillslots, &weighted) {
        apply_slot_remap(ctx, &new_of);
    }
}

/// PLIRON (`PLIRON_RA2_SLOTPAIR=1`, opt-in): repack spill-slot word
/// indices so that same-direction spill/reload edits emitted at the
/// same program-point gap get adjacent slots, which lets ISA pair
/// fusion (`ldp`/`stp` on AArch64) fire in vcode emission. Slot word
/// indices otherwise follow allocation order, which has no relation to
/// emission order — almost no consecutive memory edits share adjacent
/// slots, so pair fusion never fires on spill traffic (LLVM emits ~100
/// `ldp`/`stp` in the motivating HqZopfli function; we emitted none).
///
/// The remap is a pure permutation of the allocated slot-word space
/// [0, num_spillslots): every `Allocation::stack` in the output is
/// rewritten consistently, so semantics are unchanged. Pairing edges
/// are weighted by `cfginfo.hot_bonus` of the edit's block so hot-loop
/// pairs win slots first.
pub fn slot_pair_layout<F: Function>(func: &F, ctx: &mut Ctx) {
    if !crate::slotpair_on()
        || func.multi_spillslot_named_by_last_slot()
        || ctx.output.edits.is_empty()
    {
        return;
    }

    // word index -> (word size, class) for every allocated spillslot.
    let mut info: FxHashMap<u32, (u32, u8)> = FxHashMap::default();
    for class in 0..3 {
        for &ssi in &ctx.slots_by_class[class].slots {
            let sd = &ctx.spillslots[ssi.index()];
            if let Some(sl) = sd.alloc.as_stack() {
                info.insert(sl.index() as u32, (sd.slots, class as u8));
            }
        }
        for &a in &ctx.extra_spillslots_by_class[class] {
            if let Some(sl) = a.as_stack() {
                let regclass = [RegClass::Int, RegClass::Float, RegClass::Vector][class];
                let size = func.spillslot_size(regclass) as u32;
                info.insert(sl.index() as u32, (size, class as u8));
            }
        }
    }
    if info.is_empty() {
        return;
    }

    // Refuse to remap if any stack allocation in the output refers to a
    // slot we do not know the extent of — a repacked slot could collide
    // with its original position.
    let all_known = |a: &Allocation| {
        !a.is_stack() || info.contains_key(&(a.as_stack().unwrap().index() as u32))
    };
    for (_, edit) in &ctx.output.edits {
        let Edit::Move { from, to } = edit;
        if !all_known(from) || !all_known(to) {
            return;
        }
    }
    if !ctx.output.allocs.iter().all(all_known)
        || !ctx
            .output
            .debug_locations
            .iter()
            .all(|(_, _, _, a)| all_known(a))
    {
        return;
    }

    if func.spillslots_prefer_low() {
        slot_hot_layout(func, ctx, &info);
        return;
    }

    // Two edits are emitted adjacently iff they sit at the same
    // program-point gap: inst index plus the After bit.
    let gap_of = |p: &crate::ProgPoint| {
        p.inst().index() + (p.pos() == InstPosition::After) as usize
    };

    // Collect weighted pairing edges between slot words.
    let mut edges: FxHashMap<(u32, u32), f32> = FxHashMap::default();
    for w in ctx.output.edits.windows(2) {
        let (p1, e1) = &w[0];
        let (p2, e2) = &w[1];
        if gap_of(p1) != gap_of(p2) {
            continue;
        }
        let (Edit::Move { from: f1, to: t1 }, Edit::Move { from: f2, to: t2 }) = (e1, e2);
        // Same direction only: both spills (to-stack) or both fills
        // (from-stack). A spill+fill pair cannot fuse anyway.
        let (a1, a2) = if t1.is_stack() && t2.is_stack() {
            (*t1, *t2)
        } else if f1.is_stack() && f2.is_stack() {
            (*f1, *f2)
        } else {
            continue;
        };
        let (s1, s2) = (
            a1.as_stack().unwrap().index() as u32,
            a2.as_stack().unwrap().index() as u32,
        );
        if s1 == s2 {
            continue;
        }
        let (Some(&(z1, c1)), Some(&(z2, c2))) = (info.get(&s1), info.get(&s2)) else {
            continue;
        };
        if z1 != z2 || c1 != c2 {
            continue;
        }
        let key = (s1.min(s2), s1.max(s2));
        let block = ctx.cfginfo.insn_block[p1.inst().index()].index();
        *edges.entry(key).or_default() += ctx.cfginfo.hot_bonus[block];
    }
    if edges.is_empty() {
        return;
    }

    // Greedily link slots into chains: heaviest edges first, each slot
    // gets at most two neighbors, no cycles (union-find).
    let mut order: Vec<(u32, u32, f32)> =
        edges.iter().map(|(&(a, b), &w)| (a, b, w)).collect();
    order.sort_by(|x, y| {
        y.2.partial_cmp(&x.2)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then(x.0.cmp(&y.0))
            .then(x.1.cmp(&y.1))
    });
    let mut nbr: FxHashMap<u32, SmallVec<[u32; 2]>> = FxHashMap::default();
    let mut parent: FxHashMap<u32, u32> = FxHashMap::default();
    fn find(parent: &mut FxHashMap<u32, u32>, mut x: u32) -> u32 {
        loop {
            let p = *parent.get(&x).unwrap_or(&x);
            if p == x {
                return x;
            }
            let gp = *parent.get(&p).unwrap_or(&p);
            if gp != p {
                parent.insert(x, gp);
            }
            x = p;
        }
    }
    for (a, b, _) in order {
        if nbr.get(&a).map_or(0, |v| v.len()) >= 2 || nbr.get(&b).map_or(0, |v| v.len()) >= 2 {
            continue;
        }
        let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
        if ra == rb {
            continue;
        }
        parent.insert(ra, rb);
        nbr.entry(a).or_default().push(b);
        nbr.entry(b).or_default().push(a);
    }

    // Extract chains. The union-find above prevented cycles, so every
    // component is a path; walk each from one end. Deterministic order:
    // sorted starts, then follow the single unvisited neighbor.
    let mut chains: Vec<Vec<u32>> = Vec::new();
    let mut seen: FxHashSet<u32> = FxHashSet::default();
    let mut starts: Vec<u32> = nbr.keys().copied().collect();
    starts.sort_unstable();
    for start in starts {
        if seen.contains(&start) {
            continue;
        }
        // Walk toward one end of the path containing `start`.
        let mut end = start;
        let mut prev = u32::MAX;
        while let Some(n) = nbr[&end].iter().copied().find(|&n| n != prev) {
            prev = end;
            end = n;
        }
        // Now walk from `end` to the other end.
        let mut chain = Vec::new();
        let mut prev = u32::MAX;
        let mut cur = end;
        loop {
            chain.push(cur);
            seen.insert(cur);
            match nbr[&cur].iter().copied().find(|&n| n != prev && !seen.contains(&n)) {
                Some(n) => {
                    prev = cur;
                    cur = n;
                }
                None => break,
            }
        }
        chains.push(chain);
    }

    // Repack [0, num_spillslots): chains first (heaviest total weight
    // first), then leftover slots. Chains take the HIGHEST aligned
    // bases — the top of the spillslot area sits just below the clobber
    // area, within `ldp`/`stp`'s simm7 reach of fp even when deep from
    // sp; unpaired slots fill bottom-up so they don't consume that
    // window.
    let total = ctx.output.num_spillslots;
    let mut used = vec![false; total];
    let mut new_of: FxHashMap<u32, u32> = FxHashMap::default();
    let first_fit_top = |used: &[bool], need: usize, align: usize| -> Option<usize> {
        if need > used.len() {
            return None;
        }
        let mut i = used.len() - need;
        loop {
            if i % align == 0 && used[i..i + need].iter().all(|&u| !u) {
                return Some(i);
            }
            if i == 0 {
                return None;
            }
            i -= 1;
        }
    };
    chains.sort_by(|a, b| {
        let wa: f32 = a
            .windows(2)
            .map(|w| edges[&(w[0].min(w[1]), w[0].max(w[1]))])
            .sum();
        let wb: f32 = b
            .windows(2)
            .map(|w| edges[&(w[0].min(w[1]), w[0].max(w[1]))])
            .sum();
        wb.partial_cmp(&wa)
            .unwrap_or(core::cmp::Ordering::Equal)
            .then(a[0].cmp(&b[0]))
    });
    for chain in &chains {
        let size = info[&chain[0]].0 as usize;
        let need = chain.len() * size;
        let Some(base) = first_fit_top(&used, need, size) else {
            return;
        };
        for (k, &s) in chain.iter().enumerate() {
            new_of.insert(s, (base + k * size) as u32);
        }
        for u in &mut used[base..base + need] {
            *u = true;
        }
    }
    // Leftover slots: larger sizes first for determinism and to keep
    // aligned space for multi-word slots.
    let mut singles: Vec<u32> = info
        .keys()
        .copied()
        .filter(|s| !new_of.contains_key(s))
        .collect();
    singles.sort_by(|a, b| info[b].0.cmp(&info[a].0).then(a.cmp(b)));
    for s in singles {
        let size = info[&s].0 as usize;
        let Some(base) = first_fit(&used, size, size) else {
            return;
        };
        new_of.insert(s, base as u32);
        for u in &mut used[base..base + size] {
            *u = true;
        }
    }

    apply_slot_remap(ctx, &new_of);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(total: usize, slots: &[(u32, u32, f32)]) -> Vec<(u32, u32)> {
        let map = bottom_up_hot_layout(total, slots).unwrap();
        let mut got: Vec<(u32, u32)> = map.into_iter().collect();
        got.sort_unstable();
        got
    }

    #[test]
    fn hot_slots_pack_bottom_up_by_weight() {
        // Old words are irrelevant: the hottest slot gets word 0, then the
        // next hottest, independently of allocation order.
        let got = placed(
            4,
            &[(0, 1, 1.0), (1, 1, 100.0), (2, 1, 50.0), (3, 1, 0.0)],
        );
        assert_eq!(got, vec![(0, 2), (1, 0), (2, 1), (3, 3)]);
    }

    #[test]
    fn multiword_slots_keep_alignment_without_blocking_hot_singles() {
        // Two hot one-word spills take words 0 and 1; the colder two-word
        // slot then takes the first aligned free pair at 2..3.
        let got = placed(
            8,
            &[(0, 2, 1.0), (2, 1, 10.0), (3, 1, 9.0), (4, 1, 0.0)],
        );
        assert_eq!(got, vec![(0, 2), (2, 0), (3, 1), (4, 4)]);
    }

    #[test]
    fn hot_layout_is_injective_and_in_range() {
        let input: Vec<(u32, u32, f32)> = (0..12)
            .map(|i| (i * 2, 2, (37 - i) as f32))
            .collect();
        let map = bottom_up_hot_layout(32, &input).unwrap();
        let mut words = vec![false; 32];
        for &(slot, size, _) in &input {
            let base = map[&slot] as usize;
            assert_eq!(base % size as usize, 0);
            assert!(base + size as usize <= 32);
            for w in base..base + size as usize {
                assert!(!words[w], "word {} reused", w);
                words[w] = true;
            }
        }
    }

    fn lr(from: u32, to: u32) -> CodeRange {
        CodeRange {
            from: crate::ProgPoint::from_index(from),
            to: crate::ProgPoint::from_index(to),
        }
    }

    #[test]
    fn slotlive_coalesces_overlap_but_preserves_holes() {
        let mut rs = vec![lr(30, 40), lr(0, 10), lr(5, 15), lr(20, 25)];
        coalesce_ranges(&mut rs);
        let got: Vec<(u32, u32)> = rs.iter().map(|r| (r.from.to_index(), r.to.to_index())).collect();
        assert_eq!(got, vec![(0, 15), (20, 25), (30, 40)]);
    }

    #[test]
    fn slotlive_btree_admits_exact_holes_and_rejects_overlap() {
        use alloc::collections::BTreeMap;
        let pieces = [lr(0, 10), lr(20, 30)];
        let mut bt: BTreeMap<LiveRangeKey, usize> = BTreeMap::new();
        for (i, r) in pieces.iter().enumerate() {
            assert!(bt.insert(LiveRangeKey::from_range(r), i).is_none());
        }
        // A range wholly in the hole fits; ranges touching either piece do not.
        for r in [lr(10, 20), lr(12, 18)] {
            assert!(!bt.contains_key(&LiveRangeKey::from_range(&r)));
        }
        for r in [lr(8, 12), lr(19, 21), lr(25, 35), lr(5, 25)] {
            assert!(bt.contains_key(&LiveRangeKey::from_range(&r)));
        }
        // Endpoints are half-open: abutting occupants may share the slot.
        assert!(!bt.contains_key(&LiveRangeKey::from_range(&lr(30, 35))));
    }

}
