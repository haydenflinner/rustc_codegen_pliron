//! PLIRON (`PLIRON_RA2_POSTOPT=<bits>`, default off): spill-traffic cleanup
//! over the finished allocation.
//!
//! The allocator's own redundant-move eliminator (`redundant_moves.rs`)
//! forgets everything at a block boundary, and a spilled bundle's uses each
//! reload on their own. This pass looks at the final `Output` (the edits
//! and the operand allocations) with two whole-function dataflows and
//! removes the moves that the spill slot staying the value's home makes
//! unnecessary. It never changes an operand's allocation, a slot or a
//! register assignment, so the frame and every instruction stay as they
//! were; only edits are deleted or turned from a load into a register copy.
//! (After relax's post-allocation "windows", `redundant_saves` and
//! `dead_spill_stores`: relax/libs/relax/backend/src/regalloc.rs.)
//!
//! Forward, "register `r` holds what slot `s` holds" (`mirror[r] = s`),
//! met by intersection over all predecessors, optimistic around loops:
//!
//! * bit 1: a reload `s -> r` where `r` already mirrors `s` is deleted
//!   (a loop body's reload when the preheader loaded the same register and
//!   nothing in the loop clobbers it; a reload after a diamond both arms
//!   left intact).
//! * bit 2: a reload `s -> r2` where another register `r1` mirrors `s`
//!   becomes the copy `r1 -> r2`: one load serves the run of uses.
//! * bit 4: a spill store `r -> s` where `r` already mirrors `s` is
//!   deleted: the slot is clean.
//!
//! Backward, slot liveness:
//!
//! * bit 8: a spill store to a slot no path reads before it is written
//!   again is deleted (bits 1 and 2 leave such stores behind; the allocator
//!   itself stores at every split boundary).
//!
//! Soundness rests on the edits and the instructions' def operands and
//! clobbers being the only writers of allocatable registers and spill
//! slots, which is the contract the regalloc2 checker verifies; the checker
//! (`PLIRON_RA_CHECK=1`) runs on the output this pass leaves.
//! `debug_locations` stay valid for bits 1, 2 and 4 (every location still
//! holds the value it was said to hold); bit 8 can leave a labeled value's
//! slot stale where nothing reads it.

use super::data_structures::Ctx;
use crate::{Allocation, Block, Edit, Function, InstPosition, OperandKind, PReg, ProgPoint, RegClass};
use alloc::vec;
use alloc::vec::Vec;

/// A spill slot extent: first word and word count.
type Slot = (u32, u32);
const NONE: Slot = (u32::MAX, 0);
/// Not computed yet (the optimistic start value): meets as the identity.
const TOP: Slot = (u32::MAX, 1);
/// PLIRON: `transfer`'s column of a preg no edit names.
const NO_COL: u16 = u16::MAX;

fn overlaps(a: Slot, b: Slot) -> bool {
    a.0 < b.0 + b.1 && b.0 < a.0 + a.1
}

struct Stats {
    reload: u32,
    fwd: u32,
    store: u32,
    dead: u32,
}

fn size_of<F: Function>(func: &F, class: RegClass) -> u32 {
    func.spillslot_size(class) as u32
}

/// One block's forward transfer over `state` (the mirror of every preg).
/// `on_edit(index, mirror state before the edit)` sees each edit in order.
fn transfer<F: Function>(
    func: &F,
    edits: &[(ProgPoint, Edit)],
    allocs: &[Allocation],
    offsets: &[u32],
    block: Block,
    first_edit: usize,
    pix: &[u16],
    state: &mut [Slot],
    mut on_edit: impl FnMut(usize, &[Slot]),
) -> usize {
    // PLIRON: `state` holds only the pregs some edit names, densely in
    // preg-index order (`pix[preg] = column`, `NO_COL` for the others):
    // no other preg ever mirrors a slot, so a def or clobber of one
    // changes nothing (`run_inner`).
    let col = |r: PReg| pix[r.index()] as usize;
    let kill_slot = |state: &mut [Slot], s: Slot| {
        for m in state.iter_mut() {
            if *m != NONE && overlaps(*m, s) {
                *m = NONE;
            }
        }
    };
    let mut e = first_edit;
    let mut apply = |state: &mut [Slot], e: usize| {
        on_edit(e, state);
        let Edit::Move { from, to } = edits[e].1;
        match (from.as_reg(), from.as_stack(), to.as_reg(), to.as_stack()) {
            (_, Some(s), Some(r), _) => {
                state[col(r)] = (s.index() as u32, size_of(func, r.class()));
            }
            (Some(r), _, _, Some(s)) => {
                let slot = (s.index() as u32, size_of(func, r.class()));
                kill_slot(state, slot);
                state[col(r)] = slot;
            }
            (Some(r1), _, Some(r2), _) => state[col(r2)] = state[col(r1)],
            (_, _, Some(r), _) => state[col(r)] = NONE,
            (_, _, _, Some(s)) => {
                // Slot to slot: the extent is unknown here, clear widely.
                kill_slot(state, (s.index() as u32, 4));
            }
            _ => {}
        }
    };
    for inst in func.block_insns(block).iter() {
        while e < edits.len() && edits[e].0 <= ProgPoint::new(inst, InstPosition::Before) {
            apply(state, e);
            e += 1;
        }
        let ops = func.inst_operands(inst);
        let base = offsets[inst.index()] as usize;
        for (i, op) in ops.iter().enumerate() {
            if op.kind() != OperandKind::Def {
                continue;
            }
            let a = allocs[base + i];
            if let Some(r) = a.as_reg() {
                if let Some(m) = state.get_mut(col(r)) {
                    *m = NONE;
                }
            } else if let Some(s) = a.as_stack() {
                kill_slot(state, (s.index() as u32, size_of(func, op.class())));
            }
        }
        for r in func.inst_clobbers(inst) {
            if let Some(m) = state.get_mut(col(r)) {
                *m = NONE;
            }
        }
        while e < edits.len() && edits[e].0 <= ProgPoint::new(inst, InstPosition::After) {
            apply(state, e);
            e += 1;
        }
    }
    e
}

pub fn run<F: Function>(func: &F, ctx: &mut Ctx) {
    let bits = crate::postopt_bits();
    if bits == 0 || ctx.output.edits.is_empty() || func.multi_spillslot_named_by_last_slot() {
        return;
    }
    // Fixed stack slots posing as registers (`MachineEnv::fixed_stack_slots`).
    let stack_preg: alloc::vec::Vec<bool> = ctx.pregs.iter().map(|p| p.is_stack).collect();
    run_inner(
        func,
        &mut ctx.output,
        &stack_preg,
        bits,
        crate::reloadcopy_on(),
        crate::storesink_on(),
        crate::postopt_stats(),
    );
}

fn run_inner<F: Function>(
    func: &F,
    out: &mut crate::Output,
    stack_preg: &[bool],
    bits: u32,
    reloadcopy: bool,
    storesink: bool,
    stats_on: bool,
) {
    let nb = func.num_blocks();
    let mut stats = Stats { reload: 0, fwd: 0, store: 0, dead: 0 };

    // First edit of each block (edits are sorted by program point, and
    // blocks' instruction ranges ascend with the block index in every
    // client we have; bail if not).
    let mut first = vec![0usize; nb + 1];
    {
        let mut e = 0;
        let mut prev_end = 0;
        for b in 0..nb {
            let r = func.block_insns(Block::new(b));
            if r.first().index() < prev_end {
                return;
            }
            prev_end = r.last().index() + 1;
            first[b] = e;
            while e < out.edits.len() && out.edits[e].0.inst().index() < prev_end {
                e += 1;
            }
        }
        first[nb] = e;
        if e != out.edits.len() {
            return;
        }
    }

    if bits & 7 != 0 {
        // PLIRON: the dataflow's columns are the pregs the edits name, in
        // preg-index order (see `transfer`), not all `PReg::NUM_INDEX`:
        // `ins`/`outs` were 4 KiB a block each, fresh pages every function.
        let mut pix = [NO_COL; PReg::NUM_INDEX];
        for (_, Edit::Move { from, to }) in &out.edits {
            for r in [from.as_reg(), to.as_reg()].into_iter().flatten() {
                pix[r.index()] = 0;
            }
        }
        let mut pregs: Vec<PReg> = Vec::new();
        for (i, c) in pix.iter_mut().enumerate() {
            if *c == 0 {
                *c = pregs.len() as u16;
                pregs.push(PReg::from_index(i));
            }
        }
        let np = pregs.len();
        let pix = &pix[..];
        // Forward dataflow. `ins[b]` is `TOP` until a predecessor reached it.
        let mut ins = vec![TOP; nb * np];
        let mut outs = vec![TOP; nb * np];
        let entry = func.entry_block().index();
        let mut state = vec![NONE; np];
        let meet_into = |ins: &mut [Slot], outs: &[Slot], b: usize, pessimistic: bool| {
            let dst = &mut ins[b * np..(b + 1) * np];
            if b == entry {
                dst.fill(NONE);
                return;
            }
            dst.fill(TOP);
            for &p in func.block_preds(Block::new(b)) {
                let src = &outs[p.index() * np..(p.index() + 1) * np];
                for (d, &s) in dst.iter_mut().zip(src) {
                    let s = if pessimistic && s == TOP { NONE } else { s };
                    if *d == TOP {
                        *d = s;
                    } else if s != TOP && *d != s {
                        *d = NONE;
                    }
                }
            }
            // No predecessor known yet (or unreachable): nothing is known.
            for d in dst.iter_mut() {
                if *d == TOP {
                    *d = NONE;
                }
            }
        };
        let mut converged = false;
        for _sweep in 0..8 {
            let mut changed = false;
            for b in 0..nb {
                meet_into(&mut ins, &outs, b, false);
                state.copy_from_slice(&ins[b * np..(b + 1) * np]);
                transfer(func, &out.edits, &out.allocs, &out.inst_alloc_offsets, Block::new(b), first[b], pix, &mut state, |_, _| {});
                let o = &mut outs[b * np..(b + 1) * np];
                if o != &state[..] {
                    o.copy_from_slice(&state);
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            // Give up on facts around back edges: one sweep in which a
            // predecessor not yet computed in this sweep knows nothing.
            outs.fill(TOP);
            for b in 0..nb {
                meet_into(&mut ins, &outs, b, true);
                state.copy_from_slice(&ins[b * np..(b + 1) * np]);
                transfer(func, &out.edits, &out.allocs, &out.inst_alloc_offsets, Block::new(b), first[b], pix, &mut state, |_, _| {});
                outs[b * np..(b + 1) * np].copy_from_slice(&state);
            }
            // `ins` of a block with a later predecessor used `TOP -> NONE`
            // for it, which is what the rewrite below must see too: keep
            // `ins` as computed in this sweep.
        }
        // When converged, the final `!changed` sweep already computed every
        // `ins[b]` against the final unchanged `outs`.

        // Decide per edit. A rewrite changes no location's value, so the
        // states computed above stay exact for the rewritten code.
        #[derive(Clone, Copy, PartialEq)]
        enum Act {
            Keep,
            Drop,
            From(PReg),
        }
        let mut acts = vec![Act::Keep; out.edits.len()];
        for b in 0..nb {
            state.copy_from_slice(&ins[b * np..(b + 1) * np]);
            let edits = &out.edits;
            transfer(func, edits, &out.allocs, &out.inst_alloc_offsets, Block::new(b), first[b], pix, &mut state, |e, st| {
                let Edit::Move { from, to } = edits[e].1;
                if let (Some(s), Some(r)) = (from.as_stack(), to.as_reg()) {
                    let slot = (s.index() as u32, size_of(func, r.class()));
                    if st[pix[r.index()] as usize] == slot {
                        if bits & 1 != 0 {
                            acts[e] = Act::Drop;
                            stats.reload += 1;
                        }
                    } else if bits & 2 != 0 {
                        // Any register of the same class that mirrors the slot.
                        for (i, &m) in st.iter().enumerate() {
                            if m == slot {
                                let r1 = pregs[i];
                                if r1.class() == r.class() {
                                    acts[e] = Act::From(r1);
                                    stats.fwd += 1;
                                    break;
                                }
                            }
                        }
                    }
                } else if let (Some(r), Some(s)) = (from.as_reg(), to.as_stack()) {
                    if bits & 4 != 0 && st[pix[r.index()] as usize] == (s.index() as u32, size_of(func, r.class())) {
                        acts[e] = Act::Drop;
                        stats.store += 1;
                    }
                }
            });
        }
        if stats.reload + stats.fwd + stats.store > 0 {
            let has_vregs = out.edit_vregs.len() == out.edits.len();
            let mut k = 0;
            for e in 0..out.edits.len() {
                match acts[e] {
                    Act::Drop => continue,
                    Act::From(r1) => {
                        let Edit::Move { to, .. } = out.edits[e].1;
                        out.edits[k] = (out.edits[e].0, Edit::Move { from: Allocation::reg(r1), to });
                    }
                    Act::Keep => out.edits.swap(k, e),
                }
                if has_vregs {
                    out.edit_vregs[k] = out.edit_vregs[e];
                }
                k += 1;
            }
            out.edits.truncate(k);
            if has_vregs {
                out.edit_vregs.truncate(k);
            }
            // Edit indices moved: recompute the per-block starts.
            compute_first(func, &out.edits, &mut first);
        }
    }

    if bits & 8 != 0 && out.num_spillslots > 0 {
        dead_stores(func, out, &first, &mut stats);
        if stats.dead > 0 {
            compute_first(func, &out.edits, &mut first);
        }
    }

    if storesink && out.num_spillslots > 0 {
        let sunk = sink_stores(func, out, stack_preg, &first);
        if sunk > 0 {
            compute_first(func, &out.edits, &mut first);
            if stats_on {
                #[cfg(feature = "std")]
                std::eprintln!("ra2post: storesink {sunk}");
            }
        }
    }

    if reloadcopy {
        let n = reload_into_copy(func, out, stack_preg);
        if stats_on && n > 0 {
            #[cfg(feature = "std")]
            std::eprintln!("ra2post: reloadcopy {n}");
        }
    }

    if crate::edgesink_on() {
        let n = edge_sink(func, out);
        if stats_on && n > 0 {
            #[cfg(feature = "std")]
            std::eprintln!("ra2post: edgesink {n}");
        }
        if n > 0 {
            compute_first(func, &out.edits, &mut first);
        }
    }

    if stats_on {
        region_census(func, out, &first);
    }

    if stats_on && stats.reload + stats.fwd + stats.store + stats.dead > 0 {
        #[cfg(feature = "std")]
        std::eprintln!(
            "ra2post: reload {} fwd {} store {} dead {} left {}",
            stats.reload,
            stats.fwd,
            stats.store,
            stats.dead,
            out.edits.len()
        );
    }
}

/// Bit 8: delete stores to slots that no path reads before the next write.
fn dead_stores<F: Function>(func: &F, out: &mut crate::Output, first: &[usize], stats: &mut Stats) {
    let nb = func.num_blocks();
    // Slot words; `num_spillslots` counts words. One spare word block for
    // extents that run past it.
    let nw = out.num_spillslots + 8;
    let words = (nw + 63) / 64;
    let set = |v: &mut [u64], s: Slot, on: bool| {
        for w in s.0..(s.0 + s.1).min(nw as u32) {
            let (i, m) = ((w / 64) as usize, 1u64 << (w % 64));
            if on {
                v[i] |= m;
            } else {
                v[i] &= !m;
            }
        }
    };
    let any = |v: &[u64], s: Slot| (s.0..(s.0 + s.1).min(nw as u32)).any(|w| v[(w / 64) as usize] & (1u64 << (w % 64)) != 0);

    // Backward transfer of one block; `on_store(edit, live after it)`.
    let walk = |live: &mut [u64], b: usize, out: &crate::Output, on_store: &mut dyn FnMut(usize, bool)| {
        let edits = &out.edits;
        let mut e = first[b + 1];
        let mut apply = |live: &mut [u64], e: usize| {
            let Edit::Move { from, to } = edits[e].1;
            if let Some(s) = to.as_stack() {
                let n = from.as_reg().map_or(4, |r| size_of(func, r.class()));
                let slot = (s.index() as u32, n);
                on_store(e, any(live, slot));
                if from.is_reg() {
                    set(live, slot, false);
                }
            }
            if let Some(s) = from.as_stack() {
                let n = to.as_reg().map_or(4, |r| size_of(func, r.class()));
                set(live, (s.index() as u32, n), true);
            }
        };
        for inst in func.block_insns(Block::new(b)).iter().rev() {
            while e > first[b] && edits[e - 1].0 >= ProgPoint::new(inst, InstPosition::After) {
                e -= 1;
                apply(live, e);
            }
            let ops = func.inst_operands(inst);
            let base = out.inst_alloc_offsets[inst.index()] as usize;
            // Defs first (they come after the uses in time), then uses.
            for (i, op) in ops.iter().enumerate() {
                if op.kind() == OperandKind::Def {
                    if let Some(s) = out.allocs[base + i].as_stack() {
                        set(live, (s.index() as u32, size_of(func, op.class())), false);
                    }
                }
            }
            for (i, op) in ops.iter().enumerate() {
                if op.kind() != OperandKind::Def {
                    if let Some(s) = out.allocs[base + i].as_stack() {
                        set(live, (s.index() as u32, size_of(func, op.class())), true);
                    }
                }
            }
            while e > first[b] && edits[e - 1].0 >= ProgPoint::new(inst, InstPosition::Before) {
                e -= 1;
                apply(live, e);
            }
        }
    };

    let mut live_in = vec![0u64; nb * words];
    let mut live = vec![0u64; words];
    let live_out = |live: &mut [u64], live_in: &[u64], b: usize| {
        live.fill(0);
        for &s in func.block_succs(Block::new(b)) {
            for (d, &x) in live.iter_mut().zip(&live_in[s.index() * words..(s.index() + 1) * words]) {
                *d |= x;
            }
        }
    };
    loop {
        let mut changed = false;
        for b in (0..nb).rev() {
            live_out(&mut live, &live_in, b);
            walk(&mut live, b, out, &mut |_, _| {});
            let dst = &mut live_in[b * words..(b + 1) * words];
            if dst != &live[..] {
                dst.copy_from_slice(&live);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut dead = vec![false; out.edits.len()];
    let mut n = 0;
    for b in 0..nb {
        live_out(&mut live, &live_in, b);
        let edits = &out.edits;
        walk(&mut live, b, out, &mut |e, live_after| {
            let Edit::Move { from, .. } = edits[e].1;
            if !live_after && from.is_reg() {
                dead[e] = true;
                n += 1;
            }
        });
    }
    if n == 0 {
        return;
    }
    stats.dead = n;
    let has_vregs = out.edit_vregs.len() == out.edits.len();
    let mut k = 0;
    for e in 0..out.edits.len() {
        if dead[e] {
            continue;
        }
        out.edits.swap(k, e);
        if has_vregs {
            out.edit_vregs[k] = out.edit_vregs[e];
        }
        k += 1;
    }
    out.edits.truncate(k);
    if has_vregs {
        out.edit_vregs.truncate(k);
    }
}

/// `PLIRON_RA2_STORESINK=1`: sink a spill store `r -> s` at `Before(term)`
/// of block `b` into the head of its unique live successor `t` when `t` has
/// `b` as its sole predecessor and every other successor of `b` is dead for
/// `s` (zero code-size growth: one store moves to one edge block).
fn sink_stores<F: Function>(
    func: &F,
    out: &mut crate::Output,
    stack_preg: &[bool],
    first: &[usize],
) -> usize {
    let nb = func.num_blocks();
    let nw = out.num_spillslots + 8;
    let words = (nw + 63) / 64;
    let set = |v: &mut [u64], s: Slot, on: bool| {
        for w in s.0..(s.0 + s.1).min(nw as u32) {
            let (i, m) = ((w / 64) as usize, 1u64 << (w % 64));
            if on {
                v[i] |= m;
            } else {
                v[i] &= !m;
            }
        }
    };
    let any = |v: &[u64], s: Slot| {
        s.0 + s.1 > nw as u32
            || (s.0..s.0 + s.1).any(|w| v[(w / 64) as usize] & (1u64 << (w % 64)) != 0)
    };
    let slot_overlaps = |a: Slot, b: Slot| overlaps(a, b);

    let walk = |live: &mut [u64], b: usize, out: &crate::Output| {
        let edits = &out.edits;
        let mut e = first[b + 1];
        let apply = |live: &mut [u64], e: usize| {
            let Edit::Move { from, to } = edits[e].1;
            if let Some(s) = to.as_stack() {
                let n = from.as_reg().map_or(4, |r| size_of(func, r.class()));
                let slot = (s.index() as u32, n);
                if from.is_reg() {
                    set(live, slot, false);
                }
            }
            if let Some(s) = from.as_stack() {
                let n = to.as_reg().map_or(4, |r| size_of(func, r.class()));
                set(live, (s.index() as u32, n), true);
            }
        };
        for inst in func.block_insns(Block::new(b)).iter().rev() {
            while e > first[b] && edits[e - 1].0 >= ProgPoint::new(inst, InstPosition::After) {
                e -= 1;
                apply(live, e);
            }
            let ops = func.inst_operands(inst);
            let base = out.inst_alloc_offsets[inst.index()] as usize;
            for (i, op) in ops.iter().enumerate() {
                if op.kind() == OperandKind::Def {
                    if let Some(s) = out.allocs[base + i].as_stack() {
                        set(live, (s.index() as u32, size_of(func, op.class())), false);
                    }
                }
            }
            for (i, op) in ops.iter().enumerate() {
                if op.kind() != OperandKind::Def {
                    if let Some(s) = out.allocs[base + i].as_stack() {
                        set(live, (s.index() as u32, size_of(func, op.class())), true);
                    }
                }
            }
            while e > first[b] && edits[e - 1].0 >= ProgPoint::new(inst, InstPosition::Before) {
                e -= 1;
                apply(live, e);
            }
        }
    };

    let mut live_in = vec![0u64; nb * words];
    let mut live = vec![0u64; words];
    let live_out = |live: &mut [u64], live_in: &[u64], b: usize| {
        live.fill(0);
        for &s in func.block_succs(Block::new(b)) {
            for (d, &x) in live.iter_mut().zip(&live_in[s.index() * words..(s.index() + 1) * words]) {
                *d |= x;
            }
        }
    };
    loop {
        let mut changed = false;
        for b in (0..nb).rev() {
            live_out(&mut live, &live_in, b);
            walk(&mut live, b, out);
            let dst = &mut live_in[b * words..(b + 1) * words];
            if dst != &live[..] {
                dst.copy_from_slice(&live);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let entry = func.entry_block();
    let has_vregs = out.edit_vregs.len() == out.edits.len();
    let mut del = vec![false; out.edits.len()];
    let mut add: Vec<(ProgPoint, Edit, Option<crate::VReg>, usize)> = Vec::new();
    let mut sunk_order = 0usize;

    for b in 0..nb {
        let blk = Block::new(b);
        let succs = func.block_succs(blk);
        if succs.len() < 2 {
            continue;
        }
        let term = func.block_insns(blk).last();
        if !func.is_branch(term) || func.is_ret(term) {
            continue;
        }
        if func.inst_clobbers(term) != crate::PRegSet::empty() {
            continue;
        }
        let (lo, hi) = (first[b], first[b + 1]);
        if lo == hi {
            continue;
        }
        let pt = ProgPoint::new(term, InstPosition::Before);
        let after_pt = ProgPoint::new(term, InstPosition::After);
        if out.edits[hi - 1].0 >= after_pt {
            continue;
        }
        let mut e_lo = hi;
        while e_lo > lo && out.edits[e_lo - 1].0 == pt {
            e_lo -= 1;
        }
        if e_lo == hi {
            continue;
        }
        let term_ops = func.inst_operands(term);
        let term_base = out.inst_alloc_offsets[term.index()] as usize;
        for e in e_lo..hi {
            let Edit::Move { from, to } = out.edits[e].1;
            let (Some(r), Some(s)) = (from.as_reg(), to.as_stack()) else {
                continue;
            };
            if stack_preg.get(r.index()).copied().unwrap_or(true) {
                continue;
            }
            let slot = (s.index() as u32, size_of(func, r.class()));
            if slot.0 + slot.1 > nw as u32 {
                continue;
            }
            // No later edit at `Before(term)` may overwrite `r` or touch `slot`.
            let blocked_edit = (e + 1..hi).any(|k| {
                if del[k] {
                    return false;
                }
                let Edit::Move { from: kf, to: kt } = out.edits[k].1;
                if kt.as_reg() == Some(r) {
                    return true;
                }
                if let Some(ks) = kf.as_stack() {
                    let kn = kt.as_reg().map_or(4, |tr| size_of(func, tr.class()));
                    if slot_overlaps(slot, (ks.index() as u32, kn)) {
                        return true;
                    }
                }
                if let Some(ks) = kt.as_stack() {
                    let kn = kf.as_reg().map_or(4, |fr| size_of(func, fr.class()));
                    if slot_overlaps(slot, (ks.index() as u32, kn)) {
                        return true;
                    }
                }
                false
            });
            if blocked_edit {
                continue;
            }
            // `term` must not overwrite `r` or access `slot`.
            let blocked_term = term_ops.iter().enumerate().any(|(i, op)| {
                let a = out.allocs[term_base + i];
                if op.kind() == OperandKind::Def && a.as_reg() == Some(r) {
                    return true;
                }
                if let Some(ts) = a.as_stack() {
                    if slot_overlaps(slot, (ts.index() as u32, size_of(func, op.class()))) {
                        return true;
                    }
                }
                false
            });
            if blocked_term {
                continue;
            }
            // Collect unique live successors; sink only when exactly one
            // successor needs `slot` (zero code-size growth).
            let mut live_target: Option<Block> = None;
            let mut ok = true;
            let mut saw_dead = false;
            for &succ in succs {
                let is_live = any(&live_in[succ.index() * words..(succ.index() + 1) * words], slot);
                if !is_live {
                    saw_dead = true;
                    continue;
                }
                match live_target {
                    None => live_target = Some(succ),
                    Some(prev) if prev == succ => {}
                    Some(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            let (true, true, Some(target)) = (ok, saw_dead, live_target) else {
                continue;
            };
            if target == blk || target == entry {
                continue;
            }
            let preds = func.block_preds(target);
            if preds.len() != 1 || preds[0] != blk {
                continue;
            }
            let tpt = ProgPoint::new(func.block_insns(target).first(), InstPosition::Before);
            let vr = if has_vregs { out.edit_vregs[e] } else { None };
            del[e] = true;
            add.push((tpt, Edit::Move { from, to }, vr, sunk_order));
            sunk_order += 1;
        }
    }

    if add.is_empty() {
        return 0;
    }
    let count = add.len();
    add.sort_by_key(|x| (x.0, x.3));
    let old_edits = core::mem::take(&mut out.edits);
    let old_vregs = core::mem::take(&mut out.edit_vregs);
    let mut edits = Vec::with_capacity(old_edits.len());
    let mut vregs = if has_vregs { Vec::with_capacity(old_vregs.len()) } else { Vec::new() };
    let mut j = 0;
    for (i, (pos, e)) in old_edits.into_iter().enumerate() {
        // Sunk stores run ahead of existing edits at the successor's entry.
        while j < add.len() && add[j].0 <= pos {
            edits.push((add[j].0, add[j].1.clone()));
            if has_vregs {
                vregs.push(add[j].2);
            }
            j += 1;
        }
        if !del[i] {
            edits.push((pos, e));
            if has_vregs {
                vregs.push(old_vregs[i]);
            }
        }
    }
    while j < add.len() {
        edits.push((add[j].0, add[j].1.clone()));
        if has_vregs {
            vregs.push(add[j].2);
        }
        j += 1;
    }
    out.edits = edits;
    if has_vregs {
        out.edit_vregs = vregs;
    }
    count
}

/// Recompute per-block start indices into `edits` after compaction.
/// `PLIRON_RA2_EDGESINK=1`: a block `b` with two or more predecessors,
/// each of which has `b` as its only successor and ends in an
/// operand-free, clobber-free jump preceded by the same move group (the
/// edits after the instruction ahead of the jump and before the jump: the
/// parallel move of `b`'s block parameters, or a split's move, the same
/// sequence), gets the group once, ahead
/// of everything else at its first instruction, and the predecessors lose
/// theirs. Every path into `b` ran the group just before entering it, so
/// running it on entry instead is the same state. A call result that every
/// arm of a `match` copies into the join's callee-saved register is one
/// `mov` instead of one per arm (LLVM copies after the join). Returns the
/// number of moves removed. Linear in edits plus blocks.
fn edge_sink<F: Function>(func: &F, out: &mut crate::Output) -> usize {
    let nb = func.num_blocks();
    let edits = &out.edits;
    // The edit range at `before(last inst)` of each block.
    let mut tail: Vec<(usize, usize)> = vec![(0, 0); nb];
    {
        let mut e = 0;
        for b in 0..nb {
            let r = func.block_insns(Block::new(b));
            // `after(prev)` and `before(last)` both run between the jump's
            // predecessor instruction and the jump, in that order.
            let from = if r.len() >= 2 {
                ProgPoint::after(crate::Inst::new(r.last().index() - 1))
            } else {
                ProgPoint::before(r.last())
            };
            let at = ProgPoint::before(r.last());
            while e < edits.len() && edits[e].0 < from {
                e += 1;
            }
            let s = e;
            while e < edits.len() && edits[e].0 <= at {
                e += 1;
            }
            tail[b] = (s, e);
            let end = r.last().index() + 1;
            while e < edits.len() && edits[e].0.inst().index() < end {
                e += 1;
            }
        }
    }
    let has_vregs = out.edit_vregs.len() == edits.len();
    #[derive(Clone, Copy, PartialEq)]
    enum Act {
        Keep,
        Drop,
        SelfMove,
    }
    let mut remove = vec![Act::Keep; edits.len()];
    // The group's first copy: its edits and their `edit_vregs` labels,
    // dropped where the predecessors' labels differ (`differs`, indexed
    // by the first copy's edits).
    let mut add: Vec<(ProgPoint, usize, usize)> = Vec::new();
    let mut differs = vec![false; edits.len()];
    let mut removed = 0;
    for b in 0..nb {
        let blk = Block::new(b);
        let preds = func.block_preds(blk);
        if preds.len() < 2 || blk == func.entry_block() {
            continue;
        }
        let mut group: Option<(usize, usize)> = None;
        let ok = preds.iter().all(|&p| {
            if func.block_succs(p).len() != 1 {
                return false;
            }
            let last = func.block_insns(p).last();
            if !func.is_branch(last)
                || !func.inst_operands(last).is_empty()
                || func.inst_clobbers(last) != crate::PRegSet::empty()
            {
                return false;
            }
            let (s, e) = tail[p.index()];
            if s == e {
                return false;
            }
            match group {
                None => {
                    group = Some((s, e));
                    true
                }
                Some((gs, ge)) => {
                    ge - gs == e - s && (0..e - s).all(|i| {
                            let (Edit::Move { from: f1, to: t1 }, Edit::Move { from: f2, to: t2 }) =
                                (&edits[gs + i].1, &edits[s + i].1);
                            if f1 != f2 || t1 != t2 {
                                return false;
                            }
                            if !has_vregs || out.edit_vregs[gs + i] == out.edit_vregs[s + i] {
                                return true;
                            }
                            // Labels differ (each arm passes its own value
                            // in the same register). A label on a stack
                            // move decides rematerialization and whether
                            // the slot's store is dead: refuse. A
                            // register move is emitted as a plain `mov`
                            // whatever its label, so the sunk copy goes
                            // unlabelled; the labels are still read as
                            // uses (`PLIRON_CSETBR`'s dead-cset count), so
                            // each predecessor keeps its edit as a
                            // labelled self-move, which emits nothing.
                            if f1.is_reg() && t1.is_reg() {
                                differs[gs + i] = true;
                                true
                            } else {
                                false
                            }
                        })
                }
            }
        });
        if !ok {
            continue;
        }
        let (gs, ge) = group.unwrap();
        add.push((ProgPoint::before(func.block_insns(blk).first()), gs, ge));
        for &p in preds {
            let (s, e) = tail[p.index()];
            for k in s..e {
                remove[k] = if differs[gs + k - s] { Act::SelfMove } else { Act::Drop };
            }
            removed += e - s;
        }
        removed -= ge - gs;
    }
    if add.is_empty() {
        return 0;
    }
    // Rebuild: the sunk groups go first among the edits at their point.
    // `edit_vregs` (one label per edit) is rebuilt in step.
    add.sort_by_key(|x| x.0);
    let old = core::mem::take(&mut out.edits);
    let old_vregs = core::mem::take(&mut out.edit_vregs);
    let mut vregs = Vec::with_capacity(old_vregs.len());
    let mut ai = 0;
    let push_group = |out: &mut crate::Output,
                      vregs: &mut Vec<Option<crate::VReg>>,
                      (pt, gs, ge): (ProgPoint, usize, usize)| {
        for k in gs..ge {
            out.edits.push((pt, old[k].1.clone()));
            if has_vregs {
                vregs.push(if differs[k] { None } else { old_vregs[k] });
            }
        }
    };
    for i in 0..old.len() {
        while ai < add.len() && add[ai].0 <= old[i].0 {
            push_group(out, &mut vregs, add[ai]);
            ai += 1;
        }
        match remove[i] {
            Act::Drop => {}
            Act::Keep => {
                out.edits.push(old[i].clone());
                if has_vregs {
                    vregs.push(old_vregs[i]);
                }
            }
            Act::SelfMove => {
                let Edit::Move { from, .. } = old[i].1;
                out.edits.push((old[i].0, Edit::Move { from, to: from }));
                if has_vregs {
                    vregs.push(old_vregs[i]);
                }
            }
        }
    }
    while ai < add.len() {
        push_group(out, &mut vregs, add[ai]);
        ai += 1;
    }
    out.edit_vregs = vregs;
    removed
}

fn compute_first<F: Function>(func: &F, edits: &[(ProgPoint, Edit)], first: &mut [usize]) {
    let nb = func.num_blocks();
    let mut e = 0;
    for b in 0..nb {
        first[b] = e;
        let end = func.block_insns(Block::new(b)).last().index() + 1;
        while e < edits.len() && edits[e].0.inst().index() < end {
            e += 1;
        }
    }
    first[nb] = e;
}

/// `PLIRON_RA2_POSTOPT_STATS=1` diagnostic: for every loop (a back edge
/// `u -> h`, taken as the block range `h..=u`), the reloads of slots the
/// range never writes, and how many integer registers the range never
/// touches at all (no operand, no clobber, no edit). A range with
/// invariant reloads and an untouched register could keep the value in
/// that register for the whole loop.
fn region_census<F: Function>(func: &F, out: &crate::Output, first: &[usize]) {
    let nb = func.num_blocks();
    let mut lines = 0;
    for u in 0..nb {
        for &h in func.block_succs(Block::new(u)) {
            let h = h.index();
            if h > u {
                continue;
            }
            let mut touched = crate::PRegSet::empty();
            let mut written: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
            let mut reloads: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
            let mut calls = 0;
            for b in h..=u {
                for inst in func.block_insns(Block::new(b)).iter() {
                    let base = out.inst_alloc_offsets[inst.index()] as usize;
                    for (i, op) in func.inst_operands(inst).iter().enumerate() {
                        let a = out.allocs[base + i];
                        if let Some(r) = a.as_reg() {
                            touched.add(r);
                        } else if let (Some(s), OperandKind::Def) = (a.as_stack(), op.kind()) {
                            written.push(s.index() as u32);
                        }
                    }
                    let cl = func.inst_clobbers(inst);
                    if cl != crate::PRegSet::empty() {
                        calls += 1;
                    }
                    touched.union_from(cl);
                }
                for e in first[b]..first[b + 1] {
                    let Edit::Move { from, to } = out.edits[e].1;
                    for a in [from, to] {
                        if let Some(r) = a.as_reg() {
                            touched.add(r);
                        }
                    }
                    if let Some(s) = to.as_stack() {
                        written.push(s.index() as u32);
                    }
                    if let (Some(s), true) = (from.as_stack(), to.is_reg()) {
                        reloads.push(s.index() as u32);
                    }
                }
            }
            let inv = reloads.iter().filter(|s| !written.contains(s)).count();
            let mut slots: alloc::vec::Vec<u32> = reloads.iter().copied().filter(|s| !written.contains(s)).collect();
            slots.sort();
            slots.dedup();
            let free_int = (0..31).filter(|&i| !touched.contains(PReg::new(i, RegClass::Int))).count();
            if inv >= 2 && lines < 6 {
                lines += 1;
                #[cfg(feature = "std")]
                std::eprintln!(
                    "ra2region: blocks {h}..={u} calls {calls} invariant-reloads {inv} of {} slots, int regs untouched {free_int}",
                    slots.len()
                );
            }
        }
    }
}

/// `PLIRON_RA2_RELOADCOPY=1`: an edit that fills `r` just before a register
/// copy `mov d, r`, where nothing reads `r` afterwards, fills `d` instead,
/// and the copy reads `d`: `mov d, d`, which emission drops. A spilled
/// call argument was reloaded into a scratch register and copied into the
/// argument register (`ldr x11, [sp, #k]; mov x1, x11`, 776 sites in
/// rust-compression against LLVM's 142).
///
/// Conditions: neither of the copy's operands is pinned to a register (a
/// fixed one may be a stack slot posing as a register); the edit is the last one at the copy's `Before` point that writes
/// `r`, and no later edit at that point reads or writes `r` or `d`; `r` is
/// written (a def, a clobber or an edit) before anything reads it, later in
/// the same block. The copy's definition of `d` and every other location
/// are unchanged, so the checker's view of each value stays the same.
fn reload_into_copy<F: Function>(func: &F, out: &mut crate::Output, stack_preg: &[bool]) -> usize {
    let nb = func.num_blocks();
    // Per-block edit starts (the earlier bits deleted edits).
    let mut first = vec![0usize; nb + 1];
    compute_first(func, &out.edits, &mut first);
    let mut n = 0;
    for b in 0..nb {
        let insts = func.block_insns(Block::new(b));
        let (lo, hi) = (first[b], first[b + 1]);
        let mut e0 = lo;
        for inst in insts.iter() {
            // Edits at `Before(inst)`: `e0..e1`.
            while e0 < hi && out.edits[e0].0 < ProgPoint::new(inst, InstPosition::Before) {
                e0 += 1;
            }
            let mut e1 = e0;
            while e1 < hi && out.edits[e1].0 == ProgPoint::new(inst, InstPosition::Before) {
                e1 += 1;
            }
            if e1 == e0 || func.pliron_move(inst).is_none() {
                continue;
            }
            let ops = func.inst_operands(inst);
            let base = out.inst_alloc_offsets[inst.index()] as usize;
            let (mut ui, mut di) = (None, None);
            for (i, op) in ops.iter().enumerate() {
                match op.kind() {
                    OperandKind::Use => ui = Some(i),
                    OperandKind::Def => di = Some(i),
                }
            }
            let (Some(ui), Some(di)) = (ui, di) else { continue };
            // Neither side pinned: a fixed destination may be a stack slot
            // posing as a register (`fixed_stack_slots`), and a fixed
            // source must stay where it is.
            let free = |c: crate::OperandConstraint| matches!(c, crate::OperandConstraint::Reg | crate::OperandConstraint::Any);
            if ops.len() != 2 || !free(ops[ui].constraint()) || !free(ops[di].constraint()) {
                continue;
            }
            let (Some(r), Some(d)) = (out.allocs[base + ui].as_reg(), out.allocs[base + di].as_reg()) else {
                continue;
            };
            let is_stack = |p: PReg| stack_preg.get(p.index()).copied().unwrap_or(true);
            if r == d || r.class() != d.class() || is_stack(r) || is_stack(d) {
                continue;
            }
            // The last edit at this point writing `r`; nothing after it
            // here may touch `r` or `d`.
            let Some(e) = (e0..e1).rev().find(|&e| {
                let Edit::Move { to, .. } = out.edits[e].1;
                to.as_reg() == Some(r)
            }) else {
                continue;
            };
            let touches = |a: Allocation| a.as_reg() == Some(r) || a.as_reg() == Some(d);
            if (e + 1..e1).any(|k| {
                let Edit::Move { from, to } = out.edits[k].1;
                touches(from) || touches(to)
            }) {
                continue;
            }
            let Edit::Move { from, .. } = out.edits[e].1;
            if from.as_reg() == Some(d) {
                continue;
            }
            if !reg_dead_after(func, out, inst, insts.last(), e1, hi, r) {
                continue;
            }
            out.edits[e].1 = Edit::Move { from, to: Allocation::reg(d) };
            out.allocs[base + ui] = Allocation::reg(d);
            n += 1;
        }
    }
    n
}

/// `r` is written before it is read after `inst`, within `inst`'s block
/// (ending at `block_end`; `e` is the first edit after `inst`'s `Before`
/// point, `hi` the block's edit end). Leaving the block undecided counts
/// as read.
fn reg_dead_after<F: Function>(
    func: &F,
    out: &crate::Output,
    inst: crate::Inst,
    block_end: crate::Inst,
    mut e: usize,
    hi: usize,
    r: PReg,
) -> bool {
    // Edit effects at one point: a read of `r` decides "live", a write
    // "dead"; edits run in order.
    let edits_at = |e: &mut usize, pt: ProgPoint| -> Option<bool> {
        while *e < hi && out.edits[*e].0 == pt {
            let Edit::Move { from, to } = out.edits[*e].1;
            *e += 1;
            if from.as_reg() == Some(r) {
                return Some(false);
            }
            if to.as_reg() == Some(r) {
                return Some(true);
            }
        }
        None
    };
    // The copy's own `After` edits first.
    if let Some(d) = edits_at(&mut e, ProgPoint::new(inst, InstPosition::After)) {
        return d;
    }
    let mut i = inst.index() + 1;
    while i <= block_end.index() {
        let ii = crate::Inst::new(i);
        // Skip edits strictly before this point (none should remain).
        while e < hi && out.edits[e].0 < ProgPoint::new(ii, InstPosition::Before) {
            e += 1;
        }
        if let Some(d) = edits_at(&mut e, ProgPoint::new(ii, InstPosition::Before)) {
            return d;
        }
        let ops = func.inst_operands(ii);
        let base = out.inst_alloc_offsets[ii.index()] as usize;
        if ops.iter().enumerate().any(|(k, op)| op.kind() == OperandKind::Use && out.allocs[base + k].as_reg() == Some(r)) {
            return false;
        }
        if ops.iter().enumerate().any(|(k, op)| op.kind() == OperandKind::Def && out.allocs[base + k].as_reg() == Some(r))
            || func.inst_clobbers(ii).contains(r)
        {
            return true;
        }
        if func.is_ret(ii) {
            return false;
        }
        if let Some(d) = edits_at(&mut e, ProgPoint::new(ii, InstPosition::After)) {
            return d;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inst, InstRange, Operand, Output, PRegSet, SpillSlot, VReg};
    use alloc::vec::Vec;

    struct LoopFunc {
        preds: Vec<Vec<Block>>,
        succs: Vec<Vec<Block>>,
        ranges: Vec<InstRange>,
    }

    impl Function for LoopFunc {
        fn num_insts(&self) -> usize { self.ranges.len() }
        fn num_blocks(&self) -> usize { self.ranges.len() }
        fn block_insns(&self, b: Block) -> InstRange { self.ranges[b.index()] }
        fn block_preds(&self, b: Block) -> &[Block] { &self.preds[b.index()] }
        fn block_succs(&self, b: Block) -> &[Block] { &self.succs[b.index()] }
        fn entry_block(&self) -> Block { Block::new(0) }
        fn is_branch(&self, _i: Inst) -> bool { true }
        fn is_ret(&self, _i: Inst) -> bool { false }
        fn num_vregs(&self) -> usize { 0 }
        fn inst_operands(&self, _i: Inst) -> &[Operand] { &[] }
        fn inst_clobbers(&self, _i: Inst) -> PRegSet { PRegSet::empty() }
        fn spillslot_size(&self, _c: RegClass) -> usize { 1 }
        fn multi_spillslot_named_by_last_slot(&self) -> bool { false }
        fn block_params(&self, _b: Block) -> &[VReg] { &[] }
        fn branch_blockparams(&self, _b: Block, _i: Inst, _s: usize) -> &[VReg] { &[] }
    }

    #[test]
    fn postopt_stats_after_dead_store_truncation() {
        let f = LoopFunc {
            preds: vec![vec![], vec![Block::new(0), Block::new(1)]],
            succs: vec![vec![Block::new(1)], vec![Block::new(1)]],
            ranges: vec![
                InstRange::new(Inst::new(0), Inst::new(1)),
                InstRange::new(Inst::new(1), Inst::new(2)),
            ],
        };
        let r0 = Allocation::reg(PReg::new(0, RegClass::Int));
        let s0 = Allocation::stack(SpillSlot::new(0));
        let mut out = Output {
            edits: vec![(
                ProgPoint::new(Inst::new(1), InstPosition::Before),
                Edit::Move { from: r0, to: s0 },
            )],
            allocs: vec![],
            inst_alloc_offsets: vec![0, 0],
            num_spillslots: 1,
            debug_locations: vec![],
            stats: Default::default(),
            edit_vregs: vec![],
        };
        // Dead spill store in a self-loop block is truncated; `region_census`
        // must see recomputed `first` indices and not index past `out.edits`.
        run_inner(&f, &mut out, &[], 8, false, false, true);
        assert!(out.edits.is_empty());
    }

    #[test]
    fn storesink_moves_branch_spill_into_unique_live_succ() {
        // b0 -> {b1, b2}; b1 reloads s0, b2 loops back to b0.
        let r0 = Allocation::reg(PReg::new(0, RegClass::Int));
        let s0 = Allocation::stack(SpillSlot::new(0));
        let f = LoopFunc {
            preds: vec![vec![Block::new(2)], vec![Block::new(0)], vec![Block::new(0)]],
            succs: vec![vec![Block::new(1), Block::new(2)], vec![], vec![Block::new(0)]],
            ranges: vec![
                InstRange::new(Inst::new(0), Inst::new(1)),
                InstRange::new(Inst::new(1), Inst::new(2)),
                InstRange::new(Inst::new(2), Inst::new(3)),
            ],
        };
        let mut out = Output {
            edits: vec![
                (ProgPoint::new(Inst::new(0), InstPosition::Before), Edit::Move { from: r0, to: s0 }),
                (ProgPoint::new(Inst::new(1), InstPosition::Before), Edit::Move { from: s0, to: r0 }),
            ],
            allocs: vec![],
            inst_alloc_offsets: vec![0, 0, 0],
            num_spillslots: 1,
            debug_locations: vec![],
            stats: Default::default(),
            edit_vregs: vec![],
        };
        run_inner(&f, &mut out, &[false], 8, false, true, false);
        assert_eq!(out.edits.len(), 2);
        assert_eq!(out.edits[0].0, ProgPoint::new(Inst::new(1), InstPosition::Before));
        let Edit::Move { from: f0, to: t0 } = out.edits[0].1;
        assert_eq!((f0, t0), (r0, s0));
        assert_eq!(out.edits[1].0, ProgPoint::new(Inst::new(1), InstPosition::Before));
        let Edit::Move { from: f1, to: t1 } = out.edits[1].1;
        assert_eq!((f1, t1), (s0, r0));
    }
}
