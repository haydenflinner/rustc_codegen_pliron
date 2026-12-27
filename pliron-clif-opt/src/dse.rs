//! Dead store elimination on Cranelift IR (a narrow `dse`): a plain
//! `store`/`istoreK` is removed when no read of its bytes can happen before
//! another write covers them. The analysis is a backward may-read dataflow:
//! the state at each program point is the set of locations that may be read
//! before being rewritten (`Demands`). Two top flags bound who can still
//! observe memory: `top_non_iso` for barriers (calls, atomics, fences,
//! other side-effecting ops) that read anything reachable, and
//! `top_non_stack` for returns, which expose every `Root::V` — including
//! isolated noalias params, whose pointee is caller memory — but not
//! `Root::S` slots, which die with the frame. Loads add their location,
//! live stores clear the demands their bytes satisfy, and a store whose
//! range meets no demand is dead. Dead stores do not clear demands, so a
//! chain `st A; st B` collapses one link per pass.
//!
//! Locations reuse `loadfwd`'s root+offset model: `(Root, offset, width)`.
//! Anything that isn't a plain load/store — calls that may write, atomics,
//! fences, volatile accesses, traps — is a barrier: it may read every
//! non-isolated location and may write them too, so earlier non-isolated
//! demands are both added and satisfied there. Atomic and volatile stores
//! are never candidates (different inst formats / no `notrap` flags);
//! volatile accesses still read/write their own location like any access
//! (they just can't be removed).

use cranelift_codegen::entity::SecondaryMap;
use cranelift_codegen::ir::{Block, FuncRef, Function, Inst, InstructionData, Opcode, Value};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;

use crate::loadfwd::{self, Root};
use crate::pmap::{Meet, PKey, PMap, Weight};

impl PKey for Root {
    #[inline]
    fn code(&self) -> u64 {
        match *self {
            Root::V(v) => u64::from(v.as_u32()) << 1,
            Root::S(s) => (u64::from(s.as_u32()) << 1) | 1,
        }
    }
}

/// A read demand: root, byte offset, byte width.
type DLoc = (Root, i64, i64);

/// Byte ranges `(off, width)` under one root, kept sorted and deduped so
/// `Demands`'s `PartialEq` is insensitive to union order.
type Ranges = smallvec::SmallVec<[(i64, i64); 2]>;

impl Weight for Ranges {
    #[inline]
    fn weight(&self) -> u32 {
        self.len() as u32
    }
}

/// Insert `(o, w)` into a sorted `Ranges`; false if already present.
fn rput(v: &mut Ranges, o: i64, w: i64) -> bool {
    match v.binary_search(&(o, w)) {
        Ok(_) => false,
        Err(i) => {
            v.insert(i, (o, w));
            true
        }
    }
}

/// Drop entries covered by a write of `[o, o+w)`; returns how many went.
fn rkill(v: &mut Ranges, o: i64, w: i64) -> usize {
    let n = v.len();
    // End offsets in i128: generated code can use offsets near i64::MAX.
    v.retain(|&mut (o2, w2)| o2 < o || o2 as i128 + w2 as i128 > o as i128 + w as i128);
    n - v.len()
}

/// Subtract `[o, o+w)` from every overlapping entry in sorted/deduped `v`,
/// keeping `v` sorted/deduped. Returns `(changed, new_len - old_len)` (signed).
/// When subtracting would grow `v` by more than `room`, falls back to `rkill`.
fn rsub(v: &mut Ranges, o: i64, w: i64, room: usize) -> (bool, isize) {
    if w <= 0 {
        return (false, 0);
    }
    let (wo, we) = (o as i128, o as i128 + w as i128);
    let mut out = Ranges::new();
    let mut changed = false;
    let mut extra = 0usize;
    for &(o2, w2) in v.iter() {
        let (lo, hi) = (o2 as i128, o2 as i128 + w2 as i128);
        if hi <= wo || lo >= we {
            out.push((o2, w2));
            continue;
        }
        changed = true;
        if lo < wo {
            out.push((o2, (wo - lo) as i64));
        }
        if hi > we {
            if lo < wo {
                extra += 1;
            }
            out.push((we as i64, (hi - we) as i64));
        }
    }
    if !changed {
        return (false, 0);
    }
    if extra > room {
        let k = rkill(v, o, w);
        return (k > 0, -(k as isize));
    }
    out.sort_unstable();
    out.dedup();
    let delta = out.len() as isize - v.len() as isize;
    *v = out;
    (true, delta)
}

/// `PLIRON_DSE_PARTIAL=1` (opt-in): subtract partial writes from wider
/// backward read demands instead of only dropping wholly covered entries.
static PARTIAL: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_DSE_PARTIAL", "1"));

/// `PLIRON_DSE_COV_MERGE=1` (opt-in): coalesce adjacent/overlapping ranges in
/// `Demands::cov` (and intersect `cov` by interval overlap at merges) so
/// consecutive narrower writes (`store.i64 +0; store.i64 +8`) cover an earlier
/// wider store (`store.i8x16 +0`, e.g. `Option::take` followed by overwrite).
static COV_MERGE: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_DSE_COV_MERGE", "1"));

/// Insert `[o, o+w)` into a sorted, disjoint `Ranges`, coalescing any
/// overlapping or directly adjacent intervals (guarded against `i64` width
/// overflow). Returns `(changed, signed_len_delta)`. Only adds a brand-new
/// disjoint entry when `can_grow` is true.
fn rput_coalesce(v: &mut Ranges, o: i64, w: i64, can_grow: bool) -> (bool, isize) {
    if w <= 0 {
        return (false, 0);
    }
    let (mut lo, mut hi) = (o as i128, o as i128 + w as i128);
    let mut out = Ranges::new();
    let mut placed = false;
    let mut merged_any = false;
    for &(o2, w2) in v.iter() {
        let (lo2, hi2) = (o2 as i128, o2 as i128 + w2 as i128);
        if hi2 < lo {
            out.push((o2, w2));
        } else if hi < lo2 {
            if !placed {
                out.push((lo as i64, (hi - lo) as i64));
                placed = true;
            }
            out.push((o2, w2));
        } else {
            let nlo = lo.min(lo2);
            let nhi = hi.max(hi2);
            if nhi - nlo <= i64::MAX as i128 {
                lo = nlo;
                hi = nhi;
                merged_any = true;
            } else {
                // Width would overflow `i64`; keep existing interval separate.
                out.push((o2, w2));
            }
        }
    }
    if !placed {
        if !merged_any && !can_grow {
            return (false, 0);
        }
        out.push((lo as i64, (hi - lo) as i64));
    } else if !merged_any && !can_grow {
        return (false, 0);
    }
    if out == *v {
        return (false, 0);
    }
    let delta = out.len() as isize - v.len() as isize;
    *v = out;
    (true, delta)
}

/// `a ∩= b` on per-root range maps (entry-wise set intersection, or interval
/// intersection when `COV_MERGE` is enabled).
fn isect(a: &mut PMap<Root, Ranges>, b: &PMap<Root, Ranges>) {
    if *COV_MERGE {
        a.intersect_with(b, |v, bv| {
            let mut nv = Ranges::new();
            let (mut i, mut j) = (0usize, 0usize);
            while i < v.len() && j < bv.len() {
                let (o1, w1) = v[i];
                let (o2, w2) = bv[j];
                let (lo1, hi1) = (o1 as i128, o1 as i128 + w1 as i128);
                let (lo2, hi2) = (o2 as i128, o2 as i128 + w2 as i128);
                let lo = lo1.max(lo2);
                let hi = hi1.min(hi2);
                if lo < hi {
                    nv.push((lo as i64, (hi - lo) as i64));
                }
                if hi1 <= hi2 {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            if nv.is_empty() {
                Meet::Empty
            } else if nv == *v {
                Meet::Same
            } else {
                Meet::New(nv)
            }
        });
        return;
    }
    a.intersect_with(b, |v, bv| {
        if v.iter().all(|x| bv.binary_search(x).is_ok()) {
            return Meet::Same;
        }
        let nv: Ranges = v.iter().copied().filter(|x| bv.binary_search(x).is_ok()).collect();
        if nv.is_empty() { Meet::Empty } else { Meet::New(nv) }
    });
}

const MAX_LOCS: usize = 256;
/// Fixpoint pop budget as a multiple of the reachable block count.
/// Convergence is ~1.8 pops/block on real code; the far tail (~6-12x,
/// giant stage2 functions) is merge-point churn that almost never kills
/// a store, and bailing is conservative — the function keeps them.
const MAX_POP_ROUNDS: usize = 6;

/// Locations a later read may observe before an intervening write. Two
/// "top" flags distinguish who can still observe memory:
/// - `top_non_iso`: a barrier (call/atomic/volatile-family op) may read any
///   reachable — i.e. non-isolated — memory;
/// - `top_non_stack`: a `return` lets the caller observe any memory that
///   outlives the frame — every `Root::V` including isolated noalias
///   params (they are caller memory), but not `Root::S` stack slots,
///   which die with the frame.
/// `locs`/`roots` are explicit per-location demands — the only way an
/// isolated root accumulates demand. `cov` tracks byte ranges a live store
/// definitely rewrites later: it satisfies the blanket top demands on
/// exactly those bytes, so a store chain `st A; st A` collapses even when
/// the only pending demand is a return or barrier.
///
/// `locs`/`cov` index ranges by root: stores consult only their own
/// root's vec instead of scanning every pending demand, and the
/// cross-root may-alias rule for non-isolated roots reduces to "any
/// non-iso root key present". `nlocs`/`ncov` cache the entry counts for
/// the `MAX_LOCS` overflow accounting.
#[derive(Clone, PartialEq, Eq, Default)]
struct Demands {
    top_non_iso: bool,
    top_non_stack: bool,
    locs: PMap<Root, Ranges>,
    nlocs: usize,
    /// Whole-root demands for when `locs` overflows: conservative, never
    /// cleared (a store covers one range, not a whole root).
    roots: PMap<Root, ()>,
    /// Bytes a live store provably rewrites before any still-pending read.
    /// Satisfies top demands per-range; `roots` demands stay unsatisfiable
    /// (the lost precision means the read may predate the covering store).
    cov: PMap<Root, Ranges>,
    ncov: usize,
}

impl Demands {
    /// Union demand-side state. `cov` is handled separately at merge
    /// points: it must hold on every incoming path, so merges intersect it
    /// rather than union.
    fn union(&mut self, o: &Demands) {
        self.top_non_iso |= o.top_non_iso;
        self.top_non_stack |= o.top_non_stack;
        if !o.locs.is_empty() {
            // Both range lists are sorted and deduped: a linear merge.
            let added = self.locs.union_with(&o.locs, |dst, v| {
                if dst == v {
                    return None;
                }
                let mut merged = Ranges::new();
                merged.reserve(dst.len() + v.len());
                let (mut i, mut j) = (0usize, 0usize);
                while i < dst.len() && j < v.len() {
                    match dst[i].cmp(&v[j]) {
                        std::cmp::Ordering::Less => {
                            merged.push(dst[i]);
                            i += 1;
                        }
                        std::cmp::Ordering::Greater => {
                            merged.push(v[j]);
                            j += 1;
                        }
                        std::cmp::Ordering::Equal => {
                            merged.push(dst[i]);
                            i += 1;
                            j += 1;
                        }
                    }
                }
                merged.extend_from_slice(&dst[i..]);
                merged.extend_from_slice(&v[j..]);
                (merged.len() > dst.len()).then_some(merged)
            });
            self.nlocs += added as usize;
            if self.nlocs > MAX_LOCS {
                for r in self.locs.keys() {
                    self.roots.insert(*r, ());
                }
                self.locs.clear();
                self.nlocs = 0;
            }
        }
        self.roots.union_with(&o.roots, |_, _| None);
    }

    /// Does some live read demand a byte of `[o, o+w)` on root `r`?
    fn read(&self, r: Root, o: i64, w: i64, iso: &FxHashSet<Root>) -> bool {
        let (o_, e_) = (o as i128, o as i128 + w as i128);
        let overlap = |v: &Ranges| {
            v.iter()
                .any(|&(o2, w2)| o_ < o2 as i128 + w2 as i128 && (o2 as i128) < e_)
        };
        // Same-root ranges need the byte check; a non-isolated `r` also
        // may-aliases any demand on another non-isolated root unless `cov`
        // proves every path overwrites `[o, o+w)` before any such read.
        let covered = self.cov.get(&r).is_some_and(|v| {
            v.iter()
                .any(|&(o2, w2)| o2 <= o && e_ <= o2 as i128 + w2 as i128)
        });
        if self.locs.get(&r).is_some_and(overlap) || self.roots.contains_key(&r) {
            return true;
        }
        if !*PARTIAL {
            let other_hit =
                !iso.contains(&r) && self.locs.keys().any(|r2| *r2 != r && !iso.contains(r2));
            if other_hit {
                return true;
            }
            return ((self.top_non_iso && !iso.contains(&r))
                || (self.top_non_stack && matches!(r, Root::V(_))))
                && !covered;
        }
        let other_hit =
            !iso.contains(&r) && self.locs.keys().any(|r2| *r2 != r && !iso.contains(r2));
        (other_hit
            || (self.top_non_iso && !iso.contains(&r))
            || (self.top_non_stack && matches!(r, Root::V(_))))
            && !covered
    }

    /// A write of `[o, o+w)` on `r` satisfies the demands it provably
    /// covers: same root, demand range inside the store range. The store's
    /// own range also joins `cov` so earlier stores under a blanket demand
    /// can die.
    fn written(&mut self, r: Root, o: i64, w: i64) {
        if let Some(v) = self.locs.get(&r) {
            let mut v = v.clone();
            let (changed, delta) = if *PARTIAL {
                let room = MAX_LOCS.saturating_sub(self.nlocs);
                rsub(&mut v, o, w, room)
            } else {
                let k = rkill(&mut v, o, w);
                (k > 0, -(k as isize))
            };
            if changed {
                self.nlocs = (self.nlocs as isize + delta).max(0) as usize;
                if v.is_empty() {
                    self.locs.remove(&r);
                } else {
                    self.locs.insert(r, v);
                }
            }
        }
        let mut cv = self.cov.get(&r).cloned();
        if *COV_MERGE {
            let v = cv.get_or_insert_with(Ranges::new);
            let (_, delta) = rput_coalesce(v, o, w, self.ncov < MAX_LOCS);
            self.ncov = (self.ncov as isize + delta).max(0) as usize;
        } else {
            if let Some(v) = cv.as_mut() {
                let k = rkill(v, o, w);
                self.ncov -= k;
            }
            if self.ncov < MAX_LOCS {
                let v = cv.get_or_insert_with(Ranges::new);
                if rput(v, o, w) {
                    self.ncov += 1;
                }
            }
        }
        // Write back only what changed, so an untouched entry stays shared.
        match cv {
            Some(v) if v.is_empty() => {
                if self.cov.contains_key(&r) {
                    self.cov.remove(&r);
                }
            }
            Some(v) => {
                if self.cov.get(&r) != Some(&v) {
                    self.cov.insert(r, v);
                }
            }
            None => {}
        }
    }

    /// A read of a non-isolated root `r` may observe any other non-isolated
    /// root, so earlier coverage of those roots cannot satisfy it.
    fn clear_cov_may_alias(&mut self, r: Root, iso: &FxHashSet<Root>) {
        if !*PARTIAL || iso.contains(&r) || self.cov.is_empty() {
            return;
        }
        self.cov.retain(|k, _| *k == r || iso.contains(k));
        self.ncov = self.cov.sum();
    }

    /// Add a read of `[o, o+w)` on `r`.
    fn demand(&mut self, r: Root, o: i64, w: i64) {
        if self.nlocs >= MAX_LOCS {
            self.roots.insert(r, ());
            return;
        }
        let mut v = self.locs.get(&r).cloned().unwrap_or_default();
        if rput(&mut v, o, w) {
            self.nlocs += 1;
            self.locs.insert(r, v);
        }
    }

    /// A call that may unwind ([`Op::Exit`]): the caller can read every
    /// `Root::V` once the frame unwinds, and no later store in this
    /// function runs on that path, so their coverage of `Root::V` bytes
    /// doesn't satisfy it. Stack-slot coverage stays: slots die with the
    /// frame.
    fn exit(&mut self) {
        self.top_non_stack = true;
        self.cov.retain(|r, _| !matches!(r, Root::V(_)));
        self.ncov = self.cov.sum();
    }

    /// A may-read barrier (call/atomic/other side effect): observes any
    /// reachable memory, so coverage a later store provides is no help to
    /// earlier non-isolated stores — the barrier's own reads see the
    /// pre-store values. Isolated roots stay precisely tracked.
    fn read_barrier(&mut self, iso: &FxHashSet<Root>) {
        self.top_non_iso = true;
        if iso.is_empty() {
            self.cov.clear();
            self.ncov = 0;
        } else {
            self.cov.retain(|r, _| iso.contains(r));
            self.ncov = self.cov.sum();
        }
    }

    /// An unknown writer (call that may write, atomic/fence/other side
    /// effects): reads everything reachable and may satisfy any
    /// non-isolated pending read. Isolated roots stay precisely tracked —
    /// barriers can't reach them.
    fn barrier(&mut self, iso: &FxHashSet<Root>) {
        self.read_barrier(iso);
        if iso.is_empty() {
            self.locs.clear();
            self.nlocs = 0;
            self.roots.clear();
        } else {
            self.locs.retain(|r, _| iso.contains(r));
            self.nlocs = self.locs.sum();
            self.roots.retain(|r, _| iso.contains(r));
        }
    }
}

/// Byte width of a load/store instruction (narrow ops included); `None` for
/// insts that aren't in the plain load/store family.
fn mem_width(func: &Function, i: Inst) -> Option<i64> {
    match func.dfg.insts[i] {
        InstructionData::Load { opcode, .. } => Some(match opcode {
            Opcode::Load => i64::from(func.dfg.value_type(func.dfg.first_result(i)).bytes()),
            Opcode::Uload8 | Opcode::Sload8 => 1,
            Opcode::Uload16 | Opcode::Sload16 => 2,
            Opcode::Uload32 | Opcode::Sload32 => 4,
            _ => return None,
        }),
        InstructionData::Store { opcode, args, .. } => Some(match opcode {
            Opcode::Store => i64::from(
                func.dfg
                    .value_type(func.dfg.resolve_aliases(args[0]))
                    .bytes(),
            ),
            Opcode::Istore8 => 1,
            Opcode::Istore16 => 2,
            Opcode::Istore32 => 4,
            _ => return None,
        }),
        _ => None,
    }
}

/// Location `(root, offset, width)` touched by a plain load/store inst.
/// `memo` caches `root` per address value — the same base pointer feeds
/// many accesses, and `root` re-peels the alias/`iadd` chain each call.
fn mem_loc(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    memo: &mut FxHashMap<Value, (Root, i64)>,
    i: Inst,
) -> Option<(Root, i64, i64)> {
    let (addr, off) = match func.dfg.insts[i] {
        InstructionData::Load { arg, offset, .. } => (arg, i32::from(offset)),
        InstructionData::Store { args, offset, .. } => (args[1], i32::from(offset)),
        _ => return None,
    };
    let w = mem_width(func, i)?;
    // The demand must key under the *normalized* root: a `noalias`-marked
    // `stack_addr` (scope name) peels to its slot, matching stores that
    // reach the same slot through unmarked `stack_addr`s. With the raw
    // root the two key differently — a load's demand lands under `V(v)`
    // while the slot's stores sit under `S(ss)`, so a live store dies.
    let (r, o) = *memo
        .entry(addr)
        .or_insert_with(|| loadfwd::norm_root(func, ps, na, addr));
    Some((r, o.wrapping_add(i64::from(off)), w))
}

/// One inst's effect on the demand state, decoded once per run so the
/// fixpoint replays `Demands` ops instead of re-reading the DFG.
#[derive(Clone, Copy)]
enum Op {
    /// Plain load: add its loc to `locs`.
    Read(DLoc),
    /// Dynamic-offset load into a contained stack slot (`slotprov`):
    /// conservatively demand the whole slot without polluting other roots.
    ReadRoot(Root),
    /// Plain store: `killable` = notrap + plain-opcode family (the
    /// dead-store candidate test); otherwise it just `written`s.
    Store(Inst, DLoc, bool),
    /// `read_barrier` — reads everything reachable, satisfies nothing.
    ReadAll,
    /// `barrier` — reads and may write everything reachable.
    RwAll,
    /// A plain call that may unwind: the unwind leaves this frame like a
    /// `return`, so the caller (e.g. one that catches the panic) can read
    /// every `Root::V` — including isolated noalias params like `&mut
    /// self` that calls can't otherwise reach. `try_call`s don't need it:
    /// their unwind edge stays in this function and reaches the resume
    /// call, which is itself a plain call.
    Exit,
}

/// `PLIRON_UNSAFE_DSE_UNWIND=1`: treat calls as never unwinding (the
/// pre-fix, unsound behavior) — only for measuring what the unwind exits
/// cost. The unwind-exit guard is unconditional otherwise; the old
/// `PLIRON_DSE_UNWIND=0` bypass is gone deliberately.
fn no_unwind_env() -> bool {
    static V: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::unsafe_enabled("PLIRON_UNSAFE_DSE_UNWIND"));
    *V
}

/// If `i` loads `w` bytes from `stack_addr(s, sa_off) + (idx << sh)` where
/// `1 << sh == w` and `b`'s sole predecessor branches to `b` only when
/// `idx <u bound` (`bound <= 16`), return `(base_off, bound)` so DSE can
/// emit exact element demands instead of poisoning the whole slot.
fn bounded_slot_reads(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    b: Block,
    i: Inst,
    s: cranelift_codegen::ir::StackSlot,
    w: i64,
) -> Option<(i64, u64)> {
    use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
    if w <= 0 || !(w as u64).is_power_of_two() {
        return None;
    }
    let mut preds = cfg.pred_iter(b);
    let pred = preds.next()?;
    if preds.next().is_some() {
        return None;
    }
    let InstructionData::Brif {
        arg: cond,
        blocks: [bt, be],
        ..
    } = func.dfg.insts[pred.inst]
    else {
        return None;
    };
    let then_b = bt.block(&func.dfg.value_lists);
    let else_b = be.block(&func.dfg.value_lists);
    if then_b == else_b {
        return None;
    }
    let want_true = if then_b == b {
        true
    } else if else_b == b {
        false
    } else {
        return None;
    };
    let ci = func.dfg.value_def(func.dfg.resolve_aliases(cond)).inst()?;
    let InstructionData::IntCompare {
        cond: cc,
        args: [lhs, rhs],
        ..
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let cc = if want_true { cc } else { cc.complement() };
    let rconst = match func.dfg.insts[func.dfg.value_def(func.dfg.resolve_aliases(rhs)).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => imm.bits() as u64,
        _ => return None,
    };
    let bound = match cc {
        IntCC::UnsignedLessThan => rconst,
        IntCC::UnsignedLessThanOrEqual => rconst.checked_add(1)?,
        _ => return None,
    };
    if bound == 0 || bound > 16 {
        return None;
    }
    let idx_want = func.dfg.resolve_aliases(lhs);
    let InstructionData::Load { arg, offset, .. } = func.dfg.insts[i] else {
        return None;
    };
    let add_i = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()?;
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args: [a0, a1],
    } = func.dfg.insts[add_i]
    else {
        return None;
    };
    let want_sh = (w as u64).trailing_zeros() as i64;
    let is_slot = |v: Value| -> Option<i64> {
        let di = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        match func.dfg.insts[di] {
            InstructionData::StackAddr {
                stack_slot,
                offset: so,
                ..
            } if stack_slot == s => Some(i64::from(i32::from(so))),
            _ => None,
        }
    };
    let is_scaled_idx = |v: Value| -> bool {
        let Some(di) = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst() else {
            return false;
        };
        let InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [x, shv],
        } = func.dfg.insts[di]
        else {
            return false;
        };
        if func.dfg.resolve_aliases(x) != idx_want {
            return false;
        }
        let Some(si) = func.dfg.value_def(func.dfg.resolve_aliases(shv)).inst() else {
            return false;
        };
        matches!(
            func.dfg.insts[si],
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } if imm.bits() == want_sh
        )
    };
    let sa_off = if let Some(so) = is_slot(a0)
        && is_scaled_idx(a1)
    {
        so
    } else if let Some(so) = is_slot(a1)
        && is_scaled_idx(a0)
    {
        so
    } else {
        return None;
    };
    let base_off = sa_off.checked_add(i64::from(i32::from(offset)))?;
    let last_off = base_off.checked_add(((bound - 1) as i64).checked_mul(w)?)?;
    last_off.checked_add(w)?;
    Some((base_off, bound))
}

/// Resolve every inst's demand effect in `order`'s reachable blocks.
/// `store_blks` collects the blocks holding a killable store — the only
/// blocks the kill sweep can produce dead insts in.
fn decode(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    nw: &FxHashMap<FuncRef, bool>,
    nounwind: &FxHashSet<FuncRef>,
    eh: bool,
    order: &[Block],
    sp: Option<&crate::slotprov::SlotProv>,
) -> (SecondaryMap<Block, Vec<Op>>, Vec<Block>) {
    let mut ops: SecondaryMap<Block, Vec<Op>> = SecondaryMap::new();
    let mut memo: FxHashMap<Value, (Root, i64)> = FxHashMap::default();
    let mut store_blks = Vec::new();
    for &b in order {
        let mut v = Vec::new();
        let mut killable = false;
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::Load { .. } => match mem_loc(func, ps, na, &mut memo, i) {
                    Some(l @ (r, _, w)) => {
                        if let Some(s) = sp
                            .filter(|_| matches!(r, Root::V(_)))
                            .and_then(|sp| sp.slot_of(func, r))
                        {
                            if let Some((base_off, bound)) = bounded_slot_reads(func, cfg, b, i, s, w) {
                                for k in 0..bound {
                                    v.push(Op::Read((Root::S(s), base_off + (k as i64) * w, w)));
                                }
                            } else {
                                v.push(Op::ReadRoot(Root::S(s)));
                            }
                        } else {
                            v.push(Op::Read(l));
                        }
                    }
                    None => v.push(Op::RwAll),
                },
                InstructionData::Store { opcode, .. } => {
                    match mem_loc(func, ps, na, &mut memo, i) {
                        Some(l @ (r, _, _)) => {
                            let plain = loadfwd::notrap(func, i)
                                && matches!(
                                    opcode,
                                    Opcode::Store
                                        | Opcode::Istore8
                                        | Opcode::Istore16
                                        | Opcode::Istore32
                                );
                            if sp
                                .filter(|_| matches!(r, Root::V(_)))
                                .and_then(|sp| sp.slot_of(func, r))
                                .is_some()
                            {
                                // Unknown-offset write inside a contained slot:
                                // cannot be killed, satisfies no known-offset
                                // demand, and touches no other root.
                                if !plain {
                                    v.push(Op::RwAll);
                                }
                            } else {
                                killable |= plain;
                                v.push(Op::Store(i, l, plain));
                            }
                        }
                        None => v.push(Op::RwAll),
                    }
                }
                _ => {
                    let op = func.dfg.insts[i].opcode();
                    if op.is_call() {
                        // Readonly calls still read anything reachable;
                        // writing calls also satisfy pending reads.
                        v.push(if loadfwd::write_free(func, i, nw, eh) {
                            Op::ReadAll
                        } else {
                            Op::RwAll
                        });
                        let unwinds = match func.dfg.insts[i] {
                            InstructionData::Call { func_ref, .. } => !nounwind.contains(&func_ref),
                            InstructionData::CallIndirect { .. } => true,
                            _ => false,
                        };
                        if unwinds && !no_unwind_env() {
                            v.push(Op::Exit);
                        }
                    } else if op.can_load()
                        || op.can_store()
                        || op.other_side_effects()
                        || matches!(op, Opcode::AtomicLoad | Opcode::Fence)
                    {
                        v.push(Op::RwAll);
                    }
                }
            }
        }
        if killable {
            store_blks.push(b);
        }
        ops[b] = v;
    }
    (ops, store_blks)
}

/// Backward transfer through `b`'s decoded ops given `d` = demands at
/// block end. `dead`, when given, collects stores proven dead on this
/// walk.
fn transfer(ops: &[Op], d: &mut Demands, iso: &FxHashSet<Root>, mut dead: Option<&mut Vec<Inst>>) {
    for op in ops.iter().rev() {
        match *op {
            Op::Read((r, o, w)) => {
                d.clear_cov_may_alias(r, iso);
                d.demand(r, o, w);
            }
            Op::ReadRoot(r) => {
                d.clear_cov_may_alias(r, iso);
                d.roots.insert(r, ());
            }
            Op::ReadAll => d.read_barrier(iso),
            Op::Exit => d.exit(),
            Op::RwAll => d.barrier(iso),
            Op::Store(i, (r, o, w), killable) => {
                // A dead store hides nothing: demands pass through it to
                // earlier stores so a store-store chain collapses. A live
                // store (and stores we may never kill — volatile,
                // untrusted) satisfies the covered demands. The same rule
                // runs in both phases: don't clear on a killable store
                // even when `dead` isn't collecting.
                if !d.read(r, o, w, iso) && killable {
                    if let Some(ds) = dead.as_deref_mut() {
                        ds.push(i);
                    }
                } else {
                    d.written(r, o, w);
                }
            }
        }
    }
}

/// Remove dead stores in `func`; returns the number removed. `step` and
/// `fname` label the `PLIRON_DSE_PROF` line (the pipeline step that
/// invoked us and the function's real symbol — `func.name` is just
/// `u0:0` for every function we build).
pub fn run(
    func: &mut Function,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    nw: &FxHashMap<FuncRef, bool>,
    cfrozen: &FxHashMap<FuncRef, u64>,
    nounwind: &FxHashSet<FuncRef>,
    an: &mut crate::pipeline::Analysis,
    step: &str,
    fname: &str,
) -> usize {
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let prof =
        pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::dse", tracing::Level::INFO);
    // Only a plain notrap store is killable, and `decode` can only
    // demote candidates to `RwAll`, never create them — a function with
    // no candidate skips the whole CFG/alias/iso setup and the dataflow.
    // Likewise, without any stack slot (exit-dead `Root::S`), a single
    // store to a `Root::V` is always exposed on return and cannot be
    // overwritten by itself, so at least 2 stores are required.
    let no_slots = func.sized_stack_slots.is_empty();
    let mut candidate = false;
    let mut stores = 0u32;
    'scan: for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::Store { opcode, .. } = func.dfg.insts[i] {
                stores += 1;
                if !candidate
                    && matches!(
                        opcode,
                        Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32
                    )
                    && loadfwd::notrap(func, i)
                {
                    candidate = true;
                }
                if candidate && (!no_slots || stores >= 2) {
                    break 'scan;
                }
            }
        }
    }
    if !candidate || (no_slots && stores < 2) {
        return 0;
    }
    // Shared per-`ver` inputs: the three pipeline runs (and any other
    // pass wired to `Analysis`) build these at most once per IR state.
    // The pipeline's `Uses` if already built for this IR state (`func` is
    // unchanged since the step began); taken before `dse_inputs` borrows
    // `an`.
    let uses = an.uses_cached(func);
    let (cfg, ps, iso, t_ps, t_iso) = an.dse_inputs(func, noalias, scoped_na, cfrozen);
    // `PLIRON_DSE_SLOTPROV=1`: keep contained stack slots isolated in DSE
    // when their only non-benign uses are dynamic-offset loads/stores.
    let sp: Option<crate::slotprov::SlotProv> =
        if crate::env_is("PLIRON_DSE_SLOTPROV", "1")
            && func.sized_stack_slots.keys().any(|s| !iso.contains(&Root::S(s)))
        {
            match &uses {
                Some(u) => crate::slotprov::compute(func, u),
                None => crate::slotprov::compute_lite(func)
                    .unwrap_or_else(|| crate::slotprov::compute(func, &crate::uses::Uses::new(func))),
            }
        } else {
            None
        };
    let iso_owned: Option<FxHashSet<Root>> = sp.as_ref().and_then(|sp| {
        let cs = sp.contained();
        if cs.is_empty() {
            return None;
        }
        let mut s = iso.clone();
        for slot in cs {
            s.insert(Root::S(slot));
        }
        Some(s)
    });
    let iso = iso_owned.as_ref().unwrap_or(iso);
    let eh = crate::pass_enabled("PLIRON_NOWRITE_EH");
    let t = prof.then(std::time::Instant::now);
    let mut order = Vec::new();
    let mut seen: SecondaryMap<Block, bool> = SecondaryMap::new();
    let mut stack = vec![entry];
    while let Some(b) = stack.pop() {
        if seen[b] {
            continue;
        }
        seen[b] = true;
        order.push(b);
        for s in cfg.succ_iter(b) {
            stack.push(s);
        }
    }
    // Decode each inst's demand effect once: the fixpoint and the kill
    // sweep then replay `Demands` ops instead of re-reading the DFG and
    // re-peeling `root` chains.
    let (ops, store_blks) = decode(func, cfg, ps, noalias, nw, nounwind, eh, &order, sp.as_ref());
    let t_dec = t.map_or(std::time::Duration::ZERO, |t| t.elapsed());
    if store_blks.is_empty() {
        // Every candidate's address failed `mem_loc` — the fixpoint and
        // sweep can only ever report `dead = []`.
        if prof {
            let ninst: usize = order.iter().map(|&b| ops[b].len()).sum();
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::dse", "dseprof {step} {fname} blocks={} ops={ninst} pops=0 ps={t_ps:?} iso={t_iso:?} dec={t_dec:?} fix=0ns sweep=0ns dead=0",
                    order.len(),
                )
            };
        }
        return 0;
    }
    // Caller-observable memory at function exits: returns demand every
    // `Root::V` — including isolated noalias params, whose pointee is
    // caller memory — but not stack slots, which die with the frame.
    // Unreachable/tarpit ends demand nothing.
    // States are shared, not copied: a block with one successor starts
    // from that successor's `inn` as is, and a block without memory ops
    // passes it through unchanged. On regex-automata's 2k-block PikeVM
    // bodies the two deep copies per pop were most of the fixpoint.
    let mut inn: SecondaryMap<Block, Rc<Demands>> = SecondaryMap::new();
    let mut out: SecondaryMap<Block, Rc<Demands>> = SecondaryMap::new();
    // `done[b]`: `inn[b]` already includes `transfer(out[b])` — so a pop
    // where `out[b]` is unchanged needs no re-transfer, just the merge
    // check. Without it the fixpoint re-transfers every block on every
    // round, even ones whose successor states never moved.
    let mut done: SecondaryMap<Block, bool> = SecondaryMap::new();
    // Worklist over predecessors: seeding with `order` and popping gives
    // the old loop's successors-first sweep; afterwards only preds of
    // blocks whose `inn` actually changed are revisited. States only grow
    // (demands union, coverage intersects) so this terminates; `budget`
    // bounds the total pops exactly like the old iteration cap.
    let mut inq: SecondaryMap<Block, bool> = SecondaryMap::new();
    let mut stack: Vec<Block> = order.clone();
    for &b in &order {
        inq[b] = true;
    }
    let mut pops = 0usize;
    let mut budget = MAX_POP_ROUNDS * order.len();
    let mut stable = true;
    while let Some(b) = stack.pop() {
        inq[b] = false;
        pops += 1;
        if budget == 0 {
            stable = false;
            break;
        }
        budget -= 1;
        let ret_exit = func.layout.last_inst(b).is_some_and(|t| {
            matches!(
                func.dfg.insts[t].opcode(),
                Opcode::Return | Opcode::ReturnCall | Opcode::ReturnCallIndirect
            )
        });
        // Demands union over successors; coverage intersects — a byte
        // counts covered only when every successor path rewrites it. A
        // successor with no recorded state claims no coverage — a
        // never-written `inn` entry is the empty `Demands`, same thing.
        // Clone the first successor directly instead of rehashing every
        // entry from an empty `Demands`.
        let mut succs = cfg.succ_iter(b).peekable();
        let d: Rc<Demands> = if let Some(s0) = succs.next() {
            if succs.peek().is_none() && (!ret_exit || inn[s0].top_non_stack) {
                // One successor and nothing to add: its state as is.
                inn[s0].clone()
            } else {
                let mut d = (*inn[s0]).clone();
                d.top_non_stack |= ret_exit;
                let mut cov_changed = false;
                for s in succs {
                    let i = &*inn[s];
                    isect(&mut d.cov, &i.cov);
                    cov_changed = true;
                    d.union(i);
                }
                if cov_changed {
                    d.ncov = d.cov.sum();
                }
                Rc::new(d)
            }
        } else {
            Rc::new(Demands {
                top_non_stack: ret_exit,
                ..Demands::default()
            })
        };
        // The old sweep also unioned `out[b]` back in (widen demands,
        // intersect coverage) to stop a store-demand flip-flop from
        // oscillating (hashmap's loop-carried `&key` slot). The worklist
        // gets the same monotonicity from the `inn` update below —
        // `din.union(old)`/`cov.retain(old)` — and since every `inn`
        // entry only grows demands and shrinks coverage, the succ merge
        // already subsumes the old `out[b]`: re-unioning it is a no-op.
        if done[b] && (Rc::ptr_eq(&out[b], &d) || *out[b] == *d) {
            continue;
        }
        // `done` is also "inn[b] was computed": only then does the old
        // state widen this result — the flip-flop guard. A first visit
        // keeps its coverage whole, else `∩ empty` would erase it.
        let din: Rc<Demands> = if ops[b].is_empty() && !done[b] {
            // `transfer` of no ops is the identity.
            d.clone()
        } else {
            let mut din = (*d).clone();
            transfer(&ops[b], &mut din, iso, None);
            if done[b] {
                din.union(&inn[b]);
                isect(&mut din.cov, &inn[b].cov);
                din.ncov = din.cov.sum();
            }
            Rc::new(din)
        };
        out[b] = d;
        done[b] = true;
        if !Rc::ptr_eq(&din, &inn[b]) && *din != *inn[b] {
            inn[b] = din;
            for p in cfg.pred_iter(b) {
                if seen[p.block] && !inq[p.block] {
                    inq[p.block] = true;
                    stack.push(p.block);
                }
            }
        }
    }
    if !stable {
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::dse", tracing::Level::DEBUG)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::dse", "dse: fixpoint over pop budget ({MAX_POP_ROUNDS}x blocks), bailing ({fname})"
                )
            };
        }
        return 0;
    }
    let t_fix = t.map_or(std::time::Duration::ZERO, |t| t.elapsed() - t_dec);
    let dump =
        pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::dse", tracing::Level::INFO);
    if dump {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::dse", "dse-dump {fname} iso={iso:?}")
        };
        for &b in &order {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::dse", "  {b:?} inn tops={}/{} locs={:?} roots={:?} cov={:?}",
                    inn[b].top_non_iso,
                    inn[b].top_non_stack,
                    inn[b].locs,
                    inn[b].roots,
                    inn[b].cov
                )
            };
        }
    }
    let mut dead = Vec::new();
    // Only a block holding a killable store can produce a dead inst —
    // skip the re-transfer for every other reachable block.
    for &b in &store_blks {
        let mut d = (*out[b]).clone();
        if dump {
            if pliron_cfg::tracing_on() {
                tracing::info!(target: "pliron::dse", "  sweep {b:?} out locs={:?} tops={}/{}", d.locs, d.top_non_iso, d.top_non_stack)
            };
        }
        transfer(&ops[b], &mut d, iso, Some(&mut dead));
    }
    if dump {
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::dse", "  dead={dead:?}")
        };
    }
    for i in &dead {
        func.layout.remove_inst(*i);
    }
    if prof {
        let t_sweep = t.map_or(std::time::Duration::ZERO, |t| t.elapsed() - t_fix - t_dec);
        let ninst: usize = order.iter().map(|&b| ops[b].len()).sum();
        if pliron_cfg::tracing_on() {
            tracing::info!(target: "pliron::dse", "dseprof {step} {fname} blocks={} ops={ninst} pops={pops} ps={t_ps:?} iso={t_iso:?} dec={t_dec:?} fix={t_fix:?} sweep={t_sweep:?} dead={}",
                order.len(),
                dead.len(),
            )
        };
    }
    dead.len()
}

/// Same-block redundant-store cleanup (`PLIRON_LOCAL_STORE_DSE=1`, opt-in).
///
/// Runs linearly per block with no global alias analysis, eliminating two
/// patterns missed by the global `dse` pass:
///
/// - **Rule A (overwritten store):** a plain `notrap` store to `(base, off, w)`
///   followed (with no intervening load, call, barrier, or other-base store)
///   by a plain `notrap` store to `(base, off2, w2)` covering `[off, off+w)`.
///   `canon_addr` normalizes commutative `iadd` trees (up to 3 non-constant
///   terms) and folds `iadd` constants into `off`, catching e.g. `fastcpy`'s
///   `dst + (len - 4)` vs `(len + dst) - 4`.
/// - **Rule B (redundant narrow byte re-store, little-endian):** a plain
///   `notrap` 1-byte store to `(base, off + k, 1)` following a still-live
///   little-endian plain `notrap` wide store `val` (`2|4|8` bytes) at
///   `(base, off, w)` where `is_byte_of(byte_val, val, k)` holds (including
///   modular `iadd`/`isub` low-byte matches such as `push_u16`'s `to_le_bytes`
///   after `slice_copy`).
pub fn local_redundant_stores(func: &mut Function) -> usize {
    use cranelift_codegen::ir::Endianness;

    const MAX_TERMS: usize = 3;
    const MAX_LIVE: usize = 16;
    const MAX_OFF_SPAN: i128 = 1i128 << 30;

    #[derive(Clone, Copy)]
    struct BaseKey {
        terms: [Value; MAX_TERMS],
        len: usize,
    }

    impl PartialEq for BaseKey {
        fn eq(&self, other: &Self) -> bool {
            self.len == other.len && self.terms[..self.len] == other.terms[..other.len]
        }
    }

    impl Eq for BaseKey {}

    impl BaseKey {
        fn new(mut terms: [Value; MAX_TERMS], len: usize) -> Self {
            terms[..len].sort_by_key(|v| v.as_u32());
            Self { terms, len }
        }
    }

    struct LiveStore {
        inst: Inst,
        base: BaseKey,
        off: i64,
        w: i64,
        val: Value,
        /// Whether this wide store is known little-endian (eligible for Rule B).
        le_wide: bool,
    }

    let iconst_of = |f: &Function, v: Value| -> Option<i64> {
        let di = f.dfg.value_def(f.dfg.resolve_aliases(v)).inst()?;
        match f.dfg.insts[di] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    };

    // Flatten up to `MAX_TERMS` non-constant additive terms and fold constants.
    let canon_addr = |f: &Function, addr: Value, mem_off: i32| -> Option<(BaseKey, i64)> {
        let mut off = i64::from(mem_off);
        let mut terms = [addr; MAX_TERMS];
        let mut len = 0usize;
        let mut work = [(addr, 0u8); 8];
        let mut wlen = 1usize;
        while wlen > 0 {
            wlen -= 1;
            let (cur, depth) = work[wlen];
            let cur = f.dfg.resolve_aliases(cur);
            if let Some(c) = iconst_of(f, cur) {
                off = off.wrapping_add(c);
                continue;
            }
            if depth < 4
                && let Some(di) = f.dfg.value_def(cur).inst()
                && let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args,
                } = f.dfg.insts[di]
                && wlen + 2 <= work.len()
            {
                work[wlen] = (args[0], depth + 1);
                work[wlen + 1] = (args[1], depth + 1);
                wlen += 2;
                continue;
            }
            if len >= MAX_TERMS {
                return None;
            }
            terms[len] = cur;
            len += 1;
        }
        if len == 0 {
            return None;
        }
        Some((BaseKey::new(terms, len), off))
    };

    fn is_byte_of(
        f: &Function,
        byte_v: Value,
        wide_v: Value,
        k: u32,
        depth: u8,
    ) -> bool {
        let byte_v = f.dfg.resolve_aliases(byte_v);
        let wide_v = f.dfg.resolve_aliases(wide_v);
        let wbits = f.dfg.value_type(wide_v).bits();
        if !f.dfg.value_type(wide_v).is_int()
            || f.dfg.value_type(wide_v).is_vector()
            || !f.dfg.value_type(byte_v).is_int()
            || f.dfg.value_type(byte_v).bytes() != 1
        {
            return false;
        }
        if k == 0 && byte_v == wide_v {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let iconst = |v: Value| -> Option<i64> {
            let di = f.dfg.value_def(f.dfg.resolve_aliases(v)).inst()?;
            match f.dfg.insts[di] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            }
        };
        let Some(bi) = f.dfg.value_def(byte_v).inst() else {
            return false;
        };
        if k == 0 {
            match f.dfg.insts[bi] {
                InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg,
                } => {
                    let arg = f.dfg.resolve_aliases(arg);
                    if arg == wide_v {
                        return true;
                    }
                    // `ireduce.i8(x)` matches `ireduce.iW(x)` mod 2^8.
                    if let Some(wi) = f.dfg.value_def(wide_v).inst()
                        && let InstructionData::Unary {
                            opcode: Opcode::Ireduce,
                            arg: warg,
                        } = f.dfg.insts[wi]
                    {
                        return f.dfg.resolve_aliases(warg) == arg;
                    }
                    false
                }
                InstructionData::Binary { opcode, args }
                    if matches!(opcode, Opcode::Iadd | Opcode::Isub) =>
                {
                    let Some(wi) = f.dfg.value_def(wide_v).inst() else {
                        return false;
                    };
                    let InstructionData::Binary {
                        opcode: wop,
                        args: wargs,
                    } = f.dfg.insts[wi]
                    else {
                        return false;
                    };
                    if wop != opcode {
                        return false;
                    }
                    (is_byte_of(f, args[0], wargs[0], 0, depth - 1)
                        && is_byte_of(f, args[1], wargs[1], 0, depth - 1))
                        || (opcode == Opcode::Iadd
                            && is_byte_of(f, args[0], wargs[1], 0, depth - 1)
                            && is_byte_of(f, args[1], wargs[0], 0, depth - 1))
                }
                _ => false,
            }
        } else {
            let need_sh = i64::from(k * 8);
            if wbits < (k + 1) * 8 {
                return false;
            }
            let InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } = f.dfg.insts[bi]
            else {
                return false;
            };
            let arg = f.dfg.resolve_aliases(arg);
            let Some(si) = f.dfg.value_def(arg).inst() else {
                return false;
            };
            let InstructionData::Binary {
                opcode: Opcode::Ushr,
                args: [src, sh],
            } = f.dfg.insts[si]
            else {
                return false;
            };
            let src = f.dfg.resolve_aliases(src);
            src == wide_v && iconst(sh) == Some(need_sh)
        }
    }

    let mut dead: Vec<Inst> = Vec::new();
    let mut live: Vec<LiveStore> = Vec::new();
    for b in func.layout.blocks() {
        live.clear();
        for inst in func.layout.block_insts(b) {
            match func.dfg.insts[inst] {
                InstructionData::Store {
                    opcode,
                    args,
                    flags,
                    offset,
                } => {
                    let plain = loadfwd::notrap(func, inst)
                        && matches!(
                            opcode,
                            Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32
                        );
                    let Some(w) = mem_width(func, inst) else {
                        live.clear();
                        continue;
                    };
                    let val = func.dfg.resolve_aliases(args[0]);
                    let val_ty = func.dfg.value_type(val);
                    if !plain
                        || !val_ty.is_int()
                        || val_ty.is_vector()
                        || !matches!(w, 1 | 2 | 4 | 8)
                    {
                        live.clear();
                        continue;
                    }
                    let Some((base, off)) = canon_addr(func, args[1], i32::from(offset)) else {
                        live.clear();
                        continue;
                    };
                    // Drop entries that may alias on another base or huge span.
                    if live.iter().any(|s| {
                        s.base != base
                            || ((off as i128) - (s.off as i128)).abs() >= MAX_OFF_SPAN
                    }) {
                        live.clear();
                    }

                    // Rule B: redundant 1-byte re-store matching a live little-endian wide store.
                    let explicit_end = func.dfg.mem_flags[flags].explicit_endianness();
                    if w == 1 && explicit_end != Some(Endianness::Big) {
                        let redundant = live.iter().any(|s| {
                            if !s.le_wide || s.base != base {
                                return false;
                            }
                            let delta = (off as i128) - (s.off as i128);
                            delta >= 0
                                && delta < s.w as i128
                                && is_byte_of(func, val, s.val, delta as u32, 6)
                        });
                        if redundant {
                            dead.push(inst);
                            continue;
                        }
                    }

                    // Rule A: kill earlier stores covered by `[off, off+w)`;
                    // drop any partially overlapping live store so Rule B stays sound.
                    let (lo2, hi2) = (off as i128, off as i128 + w as i128);
                    let mut idx = 0;
                    while idx < live.len() {
                        let (lo1, hi1) =
                            (live[idx].off as i128, live[idx].off as i128 + live[idx].w as i128);
                        if lo2 <= lo1 && hi1 <= hi2 {
                            dead.push(live[idx].inst);
                            live.swap_remove(idx);
                        } else if lo2 < hi1 && lo1 < hi2 {
                            live.swap_remove(idx);
                        } else {
                            idx += 1;
                        }
                    }

                    let le_wide = matches!(w, 2 | 4 | 8)
                        && explicit_end != Some(Endianness::Big);
                    if live.len() >= MAX_LIVE {
                        live.clear();
                    }
                    live.push(LiveStore {
                        inst,
                        base,
                        off,
                        w,
                        val,
                        le_wide,
                    });
                }
                InstructionData::Load { .. } => {
                    // Any load invalidates tracked stores conservatively.
                    // (Same-block store-to-load forwarding runs earlier.)
                    live.clear();
                }
                _ => {
                    let op = func.dfg.insts[inst].opcode();
                    if op.can_load()
                        || op.can_store()
                        || op.is_call()
                        || op.other_side_effects()
                        || matches!(op, Opcode::AtomicLoad | Opcode::Fence)
                    {
                        live.clear();
                    }
                }
            }
        }
    }
    let k = dead.len();
    for i in dead {
        func.layout.remove_inst(i);
    }
    k
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::types;
    use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;

    /// One-entry-block function `fn(p: i64)`; `body` fills the block, then
    /// it returns. Stores go through the param pointer so the return's
    /// blanket caller-memory demand is the only read in play.
    fn func_with(body: impl Fn(&mut cranelift_codegen::cursor::FuncCursor, Value)) -> Function {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        body(&mut cur, p);
        cur.ins().return_(&[]);
        func
    }

    fn dse(func: &mut Function) -> usize {
        dse_with(func, &FxHashSet::default(), &FxHashSet::default())
    }

    fn dse_with(func: &mut Function, noalias: &FxHashSet<Value>, nounwind: &FxHashSet<FuncRef>) -> usize {
        run(
            func,
            noalias,
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            nounwind,
            &mut crate::pipeline::Analysis::default(),
            "dse",
            "t",
        )
    }

    /// `fn(p noalias)`: `st p; call f(); st p; ret`. Returns the function,
    /// the param and `f`'s FuncRef.
    fn store_call_store() -> (Function, Value, FuncRef) {
        use cranelift_codegen::ir::{ExtFuncData, ExternalName, UserExternalNameRef};
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let sref = func.import_signature(Signature::new(CallConv::Fast));
        let fr = func.import_function(ExtFuncData {
            name: ExternalName::user(UserExternalNameRef::from_u32(0)),
            signature: sref,
            colocated: false,
            patchable: false,
        });
        let entry = func.dfg.make_block();
        func.layout.append_block(entry);
        let p = func.dfg.append_block_param(entry, types::I64);
        let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
        let one = cur.ins().iconst(types::I64, 1);
        let two = cur.ins().iconst(types::I64, 2);
        cur.ins().store(MemFlagsData::new().with_notrap(), one, p, 0);
        cur.ins().call(fr, &[]);
        cur.ins().store(MemFlagsData::new().with_notrap(), two, p, 0);
        cur.ins().return_(&[]);
        (func, p, fr)
    }

    /// A call that may unwind exits to the caller, which can read `*p`
    /// (noalias, so the call itself can't): the first store stays even
    /// though the second rewrites it on the normal path.
    #[test]
    fn store_before_unwinding_call_stays() {
        let (mut func, p, _) = store_call_store();
        let na: FxHashSet<Value> = [p].into_iter().collect();
        assert_eq!(dse_with(&mut func, &na, &FxHashSet::default()), 0);
    }

    /// The same shape with a callee known not to unwind: the call can't
    /// see `*p` and can't leave, so the first store is dead.
    #[test]
    fn store_before_nounwind_call_dies() {
        let (mut func, p, fr) = store_call_store();
        let na: FxHashSet<Value> = [p].into_iter().collect();
        let nu: FxHashSet<FuncRef> = [fr].into_iter().collect();
        assert_eq!(dse_with(&mut func, &na, &nu), 1);
    }

    /// `st p; st p; ret`: the second store's coverage satisfies the
    /// return demand on those bytes, so the first dies — previously the
    /// blanket `top_non_stack` demand kept every store to caller memory
    /// alive.
    #[test]
    fn store_chain_kills_earlier() {
        let mut func = func_with(|cur, p| {
            let one = cur.ins().iconst(types::I64, 1);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, p, 0);
            let two = cur.ins().iconst(types::I64, 2);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), two, p, 0);
        });
        assert_eq!(dse(&mut func), 1);
    }

    /// `st p; ld p; st p; ret`: the load between the stores reads the
    /// first store's bytes, so it stays live.
    #[test]
    fn load_between_stores_keeps_earlier() {
        let mut func = func_with(|cur, p| {
            let one = cur.ins().iconst(types::I64, 1);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, p, 0);
            cur.ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), p, 0);
            let two = cur.ins().iconst(types::I64, 2);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), two, p, 0);
        });
        assert_eq!(dse(&mut func), 0);
    }

    /// `st p; st p+8; ret`: disjoint ranges don't cover each other — the
    /// first store is still reachable by the return's demand.
    #[test]
    fn disjoint_store_survives() {
        let mut func = func_with(|cur, p| {
            let one = cur.ins().iconst(types::I64, 1);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, p, 0);
            let two = cur.ins().iconst(types::I64, 2);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), two, p, 8);
        });
        assert_eq!(dse(&mut func), 0);
    }

    /// `st ss; ld (ss + p*16); ret`: a slot read through a dynamic-offset
    /// pointer must keep its stores — the load's demand keys under the
    /// computed `V` root, not `S(ss)`, so the slot must not count as
    /// isolated for that to be safe.
    #[test]
    fn dynamic_offset_load_keeps_slot_store() {
        use cranelift_codegen::ir::stackslot::{StackSlotData, StackSlotKind};
        let mut func = func_with(|cur, p| {
            let ss = cur.func.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                32,
                3,
            ));
            let base = cur.ins().stack_addr(types::I64, ss, 0);
            let one = cur.ins().iconst(types::I64, 1);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, base, 0);
            let off = cur.ins().imul_imm(p, 16);
            let addr = cur.ins().iadd(base, off);
            cur.ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), addr, 0);
        });
        assert_eq!(dse(&mut func), 0);
    }

    /// Store in one block, dynamic-offset load in a successor loop block:
    /// the slot must escape (the demand keys under `V(addr)`), so neither
    /// store may die.
    #[test]
    fn dynamic_offset_load_in_loop_keeps_slot_store() {
        use cranelift_codegen::ir::stackslot::{StackSlotData, StackSlotKind};
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let ss = func.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            32,
            3,
        ));
        let entry = func.dfg.make_block();
        let looop = func.dfg.make_block();
        let exit = func.dfg.make_block();
        func.layout.append_block(entry);
        func.layout.append_block(looop);
        func.layout.append_block(exit);
        let i = func.dfg.append_block_param(looop, types::I64);
        let p = func.dfg.append_block_param(entry, types::I64);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let base = cur.ins().stack_addr(types::I64, ss, 0);
            let one = cur.ins().iconst(types::I64, 1);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, base, 0);
            let eight = cur.ins().iconst(types::I64, 8);
            let hi = cur.ins().iadd(base, eight);
            cur.ins()
                .store(MemFlagsData::new().with_notrap(), one, hi, 0);
            let zero = cur.ins().iconst(types::I64, 0);
            cur.ins().jump(looop, &[zero.into()]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(looop);
            let base = cur.ins().stack_addr(types::I64, ss, 0);
            let off = cur.ins().imul_imm(i, 16);
            let addr = cur.ins().iadd(base, off);
            let x = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), addr, 0);
            let addr8 = cur.ins().iadd_imm(addr, 8);
            let y = cur
                .ins()
                .load(types::I64, MemFlagsData::new().with_notrap(), addr8, 0);
            let i2 = cur.ins().iadd_imm(i, 1);
            let useit = cur.ins().iadd(x, y);
            let done = cur.ins().icmp_imm_s(cranelift_codegen::ir::condcodes::IntCC::Equal, useit, 3);
            cur.ins().brif(done, exit, &[], looop, &[i2.into()]);
        }
        FuncCursor::new(&mut func)
            .at_bottom(exit)
            .ins()
            .return_(&[]);
        let _ = p;
        assert_eq!(dse(&mut func), 0);
    }
}
