//! PLIRON `PLIRON_RA2_FIXDETACH` (default `4`, `=0` off): cut the uses pinned to one
//! register out of a bundle that cannot have that register.
//!
//! One fixed-register use makes the whole bundle's requirement that
//! register (`Requirement::merge`: `Register` + `FixedReg(p)` is
//! `FixedReg(p)`), and a bundle holds every value merged over block
//! parameters. miniz_oxide's `decompress_fast` keeps its bit count in one
//! such bundle: 720 instructions, 31 uses, three of them the count of a
//! `shl %cl`. Once a heavier bundle takes `rcx` in the innermost loop the
//! bit count has nowhere to go: only `rcx` is probed, the region split does
//! not take fixed bundles, and the point split hoists its cut to the first
//! deeper loop between the bundle's start and the conflict, so every split
//! peels one loop level off the front, the remainder still wants `rcx` and
//! still meets the same conflict, and after the split budget the rest
//! (23 uses) becomes per-use reloads from the stack.
//!
//! Here such a bundle is cut just before its first fixed use when it has a
//! use ahead of that, or just after it when the fixed use comes first. The
//! piece ahead of a fixed use has no fixed use, so it takes any register
//! (and the region split); the fixed use ends up, after at most two cuts, in
//! a bundle of one instruction, which costs one register move: what a
//! compiler that copies into the fixed register at each such use starts
//! from. The remainder is requeued as it is and is cut again only if it
//! fails in turn.
//!
//! Modes: `=1` whenever such a bundle is about to be split; `=2` the same,
//! but only when the first fixed operand is a use, not a definition (an
//! argument at entry, a call's result); `=3` only when the spillset's split
//! budget is used up, in place of the fall back to per-use bundles; `=4`
//! only when the first fixed operand is a definition (entry arguments and
//! call results); `=5` only entry-inst definitions (`inst == 0`); `=6` only
//! non-entry definitions (e.g. call results).
//!
//! Termination: a cut either leaves a first piece with no fixed use, which
//! never comes back here, or isolates the first fixed use in a
//! one-instruction bundle, which cannot be split; the remainder holds the
//! same fixed uses or one fewer and starts later. A spillset is cut at most
//! `PLIRON_RA2_FIXDETACH_MAX` (8) times. The cuts do not count against the
//! spillset's ordinary split budget.

use super::{Env, LiveBundleIndex};
use crate::{Function, OperandConstraint, OperandKind, PReg, ProgPoint};

impl<'a, F: Function> Env<'a, F> {
    /// Cut `bundle`, whose requirement is a fixed register it did not get,
    /// around its first fixed use (see the module comment). Returns true
    /// when the bundle was split and its pieces requeued.
    ///
    /// `last_resort`: called from `split_and_requeue_bundle` with the
    /// spillset's split budget used up, in place of the fall back to
    /// per-use bundles (mode 3).
    pub(crate) fn try_fixed_detach(&mut self, bundle: LiveBundleIndex, last_resort: bool) -> bool {
        let spillset = self.ctx.bundles[bundle].spillset;
        {
            let ss = &self.ctx.spillsets[spillset];
            if ss.fixdetach_count >= crate::fixdetach_max()
                || (ss.splits >= crate::max_splits()) != last_resort
            {
                return false;
            }
        }
        if self.minimal_bundle(bundle) {
            return false;
        }
        // The first fixed use, whether a use precedes it, and whether the
        // bundle has any use that is not fixed.
        let mut first_fixed: Option<ProgPoint> = None;
        let mut first_is_def = false;
        let mut use_before = false;
        let mut free_uses = false;
        'scan: for entry in &self.ctx.bundles[bundle].ranges {
            for u in &self.ctx.ranges[entry.index].uses {
                let fixed = matches!(u.operand.constraint(), OperandConstraint::FixedReg(_));
                match first_fixed {
                    None if fixed => {
                        first_fixed = Some(u.pos);
                        first_is_def = u.operand.kind() == OperandKind::Def;
                    }
                    None => {
                        use_before = true;
                        free_uses = true;
                    }
                    Some(_) if !fixed => {
                        free_uses = true;
                        break 'scan;
                    }
                    Some(_) => {}
                }
            }
        }
        let Some(fixed_at) = first_fixed else {
            return false;
        };
        let mode = crate::fixdetach_mode();
        if !free_uses
            || (mode == 2 && first_is_def)
            || (mode == 4 && !first_is_def)
            || (mode == 5 && (!first_is_def || fixed_at.inst().index() != 0))
            || (mode == 6 && (!first_is_def || fixed_at.inst().index() == 0))
        {
            return false;
        }
        let bundle_start = self.ctx.bundles[bundle].ranges.first().unwrap().range.from;
        let bundle_end = self.ctx.bundles[bundle].ranges.last().unwrap().range.to;
        let before = ProgPoint::before(fixed_at.inst());
        let after = ProgPoint::before(fixed_at.inst().next());
        let split_at = if use_before && before > bundle_start {
            before
        } else if after > bundle_start && after < bundle_end {
            after
        } else {
            return false;
        };
        explain!("  fixdetach {:?}: first fixed use at {:?}, cut at {:?}", bundle, fixed_at, split_at);
        // No hint: the pieces follow the spillset's last register, not the
        // fixed one. No trim: the stretch between a piece's last use and
        // the cut would go through the stack.
        // The cut is not charged to the split budget: `split_and_requeue_bundle`
        // counts one, taken back here (ahead of the call when the budget
        // is used up, or it would fall back to per-use bundles again).
        self.ctx.spillsets[spillset].fixdetach_count += 1;
        if last_resort {
            self.ctx.spillsets[spillset].splits -= 1;
        }
        self.split_and_requeue_bundle(bundle, split_at, PReg::invalid(), false);
        if !last_resort {
            self.ctx.spillsets[spillset].splits -= 1;
        }
        true
    }
}
