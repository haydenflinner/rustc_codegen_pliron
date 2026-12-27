//! Eliminate dead copies of uninitialized `explicit_slot` bytes
//! (`PLIRON_UNINITCOPY=1`, opt-in).
//!
//! Rust async state machines and enums routinely write a 1-byte discriminant
//! and a couple of fields into a large local `alloca` temporary (e.g. 96-192
//! bytes) and then copy the entire temporary into `&mut self` as a sequence
//! of `load.i64x2; store` (or scalar `load; store`) pairs. The untouched
//! bytes of a fresh `explicit_slot` are undefined, so leaving the
//! destination's corresponding bytes untouched is a valid refinement
//! regardless of destination aliasing.
//!
//! Analysis: forward may-write dataflow over `ExplicitSlot` stack slots.
//! - Entry state: every slot has `Written::Empty` (no byte written yet).
//! - Join (predecessor union): byte-interval union (`Written::All` absorbs).
//! - Any store of `[off, off+w)` to `(ss, off)` adds `[off, off+w)` to `ss`.
//! - Any opaque use of a value derived from `ss` (call arg, atomic,
//!   variable-offset access, address stored to memory, non-constant `iadd`)
//!   sets `ss` to `Written::All` from that point forward.
//! - Any plain `store(load(ss+off, w), dst)` (both `notrap`, neither
//!   volatile/atomic, `dst` not derived from `ss`) whose `[off, off+w)` is
//!   strictly disjoint from `W[ss]` is erased (and the `load` is erased when
//!   dead).
//!
//! Runs before `slotmerge` so disjoint slot lifetimes have not yet been
//! merged onto a single `explicit_slot`.

use cranelift_codegen::entity::SecondaryMap;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, Function, Inst, InstructionData, Opcode, StackSlot, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::collections::VecDeque;

use crate::loadfwd;
use crate::uses::Uses;

const MAX_BLOCKS: usize = 8192;
const MAX_RANGES: usize = 16;

#[derive(Clone, PartialEq, Eq)]
enum Written {
    Empty,
    /// Sorted, non-overlapping, non-empty `[lo, hi)` byte intervals.
    Ranges(SmallVec<[(i64, i64); 4]>),
    All,
}

impl Written {
    fn is_all(&self) -> bool {
        matches!(self, Written::All)
    }

    fn overlaps(&self, lo: i64, hi: i64) -> bool {
        if hi <= lo {
            return false;
        }
        match self {
            Written::Empty => false,
            Written::All => true,
            Written::Ranges(rs) => rs.iter().any(|&(l, h)| lo < h && l < hi),
        }
    }

    fn add_range(&mut self, lo: i64, hi: i64) -> bool {
        if hi <= lo || self.is_all() {
            return false;
        }
        let rs = match self {
            Written::Empty => {
                let mut v = SmallVec::new();
                v.push((lo, hi));
                *self = Written::Ranges(v);
                return true;
            }
            Written::Ranges(v) => v,
            Written::All => unreachable!(),
        };
        let old = rs.clone();
        rs.push((lo, hi));
        rs.sort_unstable();
        let mut merged: SmallVec<[(i64, i64); 4]> = SmallVec::new();
        for (l, h) in rs.iter().copied() {
            if let Some(last) = merged.last_mut()
                && l <= last.1
            {
                last.1 = last.1.max(h);
            } else {
                merged.push((l, h));
            }
        }
        if merged.len() > MAX_RANGES {
            *self = Written::All;
            return true;
        }
        let changed = merged != old;
        *rs = merged;
        changed
    }

    fn join(&mut self, other: &Written) -> bool {
        match other {
            Written::Empty => false,
            Written::All => {
                if self.is_all() {
                    false
                } else {
                    *self = Written::All;
                    true
                }
            }
            Written::Ranges(rs) => {
                let mut changed = false;
                for &(l, h) in rs {
                    changed |= self.add_range(l, h);
                }
                changed
            }
        }
    }
}

/// Base slot + constant byte offset for a value derived solely from
/// `stack_addr` and constant `iadd`s (`iconst`).
fn slot_off(func: &Function, mut v: Value, depth: usize) -> Option<(StackSlot, i64)> {
    if depth == 0 {
        return None;
    }
    let mut off = 0i64;
    for _ in 0..depth {
        v = func.dfg.resolve_aliases(v);
        let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
            return None;
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
                ..
            } => {
                return Some((stack_slot, off.checked_add(i64::from(offset))?));
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                if let Some(k) = const_i64(func, b) {
                    off = off.checked_add(k)?;
                    v = a;
                } else if let Some(k) = const_i64(func, a) {
                    off = off.checked_add(k)?;
                    v = b;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

fn const_i64(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// All `ExplicitSlot`s referenced anywhere in `func`, plus any slot whose
/// address escapes via a block param or non-linear op (conservatively
/// handled by marking those slots `Written::All` when that value is used).
fn trackable_slots(func: &Function) -> FxHashSet<StackSlot> {
    let mut s = FxHashSet::default();
    for (ss, data) in func.sized_stack_slots.iter() {
        if data.kind == cranelift_codegen::ir::StackSlotKind::ExplicitSlot && data.size >= 16 {
            s.insert(ss);
        }
    }
    s
}

/// Slots whose address might be carried by `v` (follows `stack_addr`,
/// `iadd`, `iadd_imm`; returns `None` if `v` is unrelated to tracked slots).
fn maybe_slot_value(
    func: &Function,
    tracked: &FxHashSet<StackSlot>,
    v: Value,
) -> Option<(StackSlot, Option<i64>)> {
    if let Some((ss, off)) = slot_off(func, v, 8) {
        return tracked.contains(&ss).then_some((ss, Some(off)));
    }
    None
}

fn load_width(func: &Function, i: Inst) -> Option<i64> {
    match func.dfg.insts[i] {
        InstructionData::Load { opcode, .. } => Some(match opcode {
            Opcode::Load => i64::from(func.dfg.value_type(func.dfg.first_result(i)).bytes()),
            Opcode::Uload8 | Opcode::Sload8 => 1,
            Opcode::Uload16 | Opcode::Sload16 => 2,
            Opcode::Uload32 | Opcode::Sload32 => 4,
            _ => return None,
        }),
        _ => None,
    }
}

fn store_width(func: &Function, i: Inst) -> Option<i64> {
    match func.dfg.insts[i] {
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

/// Check if an instruction is a pure address-forming op (`iadd`/`iadd_imm`)
/// whose result is still tracked via `slot_off`.
fn is_addr_step(func: &Function, i: Inst, op_idx: usize) -> bool {
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            (op_idx == 0 && const_i64(func, b).is_some())
                || (op_idx == 1 && const_i64(func, a).is_some())
        }
        _ => false,
    }
}

/// Mark every tracked slot reachable from a value in `op`'s operands as
/// `Written::All` when `op` is an opaque consumer (call, variable offset,
/// address stored as data, branch param, etc.).
fn poison_all_slots_if_opaque(
    func: &Function,
    tracked: &FxHashSet<StackSlot>,
    i: Inst,
    state: &mut FxHashMap<StackSlot, Written>,
    all_poison: &FxHashSet<StackSlot>,
) {
    let id = &func.dfg.insts[i];
    // Fast skip for common pure ops that can never pass a slot address.
    if matches!(
        id,
        InstructionData::UnaryImm { .. }
            | InstructionData::IntCompare { .. }
            | InstructionData::Trap { .. }
    ) {
        return;
    }
    let _ = IntCC::Equal;
    // Plain load: operand 0 is only a read address, does not write or escape.
    if matches!(id, InstructionData::Load { .. }) {
        return;
    }
    // Plain store: operand 0 is VALUE (if it's a slot addr, that slot escapes!);
    // operand 1 is STORE ADDRESS (handled as exact range write when trackable).
    if let InstructionData::Store {
        args: [val, addr],
        offset,
        ..
    } = *id
    {
        if let Some((ss, _)) = maybe_slot_value(func, tracked, val) {
            state.insert(ss, Written::All);
        }
        if let Some((ss, Some(boff))) = maybe_slot_value(func, tracked, addr) {
            if let (Some(w), Some(o)) = (store_width(func, i), boff.checked_add(i64::from(offset)))
            {
                if let Some(hi) = o.checked_add(w) {
                    state.entry(ss).or_insert(Written::Empty).add_range(o, hi);
                } else {
                    state.insert(ss, Written::All);
                }
            } else {
                state.insert(ss, Written::All);
            }
        }
        return;
    }
    // StackAddr (stack_addr): harmless definition itself.
    if matches!(id, InstructionData::StackAddr { .. }) {
        return;
    }
    // Any other op (calls, try_calls, atomics, variable iadd, jump args, ...):
    // poison any tracked slot operand it touches.
    for (op_idx, v) in func.dfg.inst_values(i).enumerate() {
        if is_addr_step(func, i, op_idx) {
            continue;
        }
        if let Some((ss, _)) = maybe_slot_value(func, tracked, v) {
            state.insert(ss, Written::All);
        }
    }
    // A call when some slot has ALREADY escaped (`all_poison` contains it) —
    // already `Written::All` in `state`.
    let _ = all_poison;
}

fn slot_uses_untracked(
    func: &Function,
    tracked: &FxHashSet<StackSlot>,
    uses: &Uses,
) -> FxHashSet<StackSlot> {
    // Any slot whose address escapes through a block param or non-const
    // arithmetic anywhere in the function is dropped from tracking entirely
    // so our per-inst `slot_off` check can never miss a derived alias.
    let mut bad = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                ..
            } = func.dfg.insts[i]
                && tracked.contains(&stack_slot)
            {
                let mut seen = FxHashSet::default();
                let mut work = vec![func.dfg.resolve_aliases(func.dfg.first_result(i))];
                while let Some(v) = work.pop() {
                    if !seen.insert(v) {
                        continue;
                    }
                    for &(_, u) in uses.sites(v) {
                        match func.dfg.insts[u] {
                            InstructionData::Binary {
                                opcode: Opcode::Iadd,
                                args: [a, b],
                            } => {
                                if (func.dfg.resolve_aliases(a) == v && const_i64(func, b).is_some())
                                    || (func.dfg.resolve_aliases(b) == v
                                        && const_i64(func, a).is_some())
                                {
                                    work.push(func.dfg.resolve_aliases(func.dfg.first_result(u)));
                                } else {
                                    bad.insert(stack_slot);
                                }
                            }
                            InstructionData::Load { .. } | InstructionData::Store { .. } => {}
                            InstructionData::Call { .. }
                            | InstructionData::TryCall { .. }
                            | InstructionData::CallIndirect { .. }
                            | InstructionData::TryCallIndirect { .. } => {
                                // Handled flow-sensitively by `poison_all_slots_if_opaque`!
                            }
                            _ => {
                                // Block-arg escape, return, atomic, etc.: drop globally.
                                bad.insert(stack_slot);
                            }
                        }
                    }
                }
            }
        }
    }
    bad
}

fn transfer_block(
    func: &Function,
    b: Block,
    tracked: &FxHashSet<StackSlot>,
    state: &mut FxHashMap<StackSlot, Written>,
    all_poison: &FxHashSet<StackSlot>,
    mut collect: Option<&mut Vec<(Inst, Inst)>>,
) {
    // Track loads we've seen in this block (only needed during collection).
    let mut uninit_loads: FxHashMap<Value, (Inst, StackSlot)> = FxHashMap::default();
    for i in func.layout.block_insts(b) {
        if let Some(ref mut dead) = collect {
            // 1. Check if this is a plain store of an uninit load.
            if let InstructionData::Store {
                args: [val, addr], ..
            } = func.dfg.insts[i]
                && loadfwd::notrap(func, i)
                && store_width(func, i).is_some()
            {
                let rv = func.dfg.resolve_aliases(val);
                if let Some(&(li, lss)) = uninit_loads.get(&rv) {
                    let dst_same =
                        maybe_slot_value(func, tracked, addr).is_some_and(|(dss, _)| dss == lss);
                    if !dst_same {
                        dead.push((i, li));
                    }
                }
            }
            // 2. Check if this is a plain `notrap` load of strictly unwritten bytes.
            if let InstructionData::Load {
                arg: addr,
                offset,
                ..
            } = func.dfg.insts[i]
                && loadfwd::notrap(func, i)
                && let Some(w) = load_width(func, i)
                && let Some((ss, Some(boff))) = maybe_slot_value(func, tracked, addr)
                && let Some(o) = boff.checked_add(i64::from(offset))
                && let Some(hi) = o.checked_add(w)
            {
                let ws = state.get(&ss).unwrap_or(&Written::Empty);
                if !ws.overlaps(o, hi) {
                    uninit_loads.insert(func.dfg.resolve_aliases(func.dfg.first_result(i)), (i, ss));
                }
            }
        }
        poison_all_slots_if_opaque(func, tracked, i, state, all_poison);
    }
}

/// Remove dead `store(load(uninit_slot), dst)` copy pairs. Returns the
/// number of store instructions erased.
pub fn run(func: &mut Function, cfg: &ControlFlowGraph) -> usize {
    if func.layout.num_blocks() > MAX_BLOCKS || func.sized_stack_slots.is_empty() {
        return 0;
    }
    let Some(entry) = func.layout.entry_block() else {
        return 0;
    };
    let mut tracked = trackable_slots(func);
    if tracked.is_empty() {
        return 0;
    }
    // `transfer_block` only emits a candidate pair for a plain `notrap`
    // `store(load(ss+off, w), dst)` in the same block where `ss` is in
    // `tracked` and `dst` is not derived from `ss`. Functions without
    // even one such pair skip `Uses::new`, escape analysis, and the
    // forward may-write fixpoint entirely.
    let mut has_pair = false;
    'pair_scan: for b in func.layout.blocks() {
        let mut block_loads: SmallVec<[(Value, StackSlot); 4]> = SmallVec::new();
        for i in func.layout.block_insts(b) {
            if !block_loads.is_empty()
                && let InstructionData::Store {
                    args: [val, addr], ..
                } = func.dfg.insts[i]
                && loadfwd::notrap(func, i)
                && store_width(func, i).is_some()
            {
                let rv = func.dfg.resolve_aliases(val);
                if let Some(&(_, lss)) = block_loads.iter().find(|&&(v, _)| v == rv)
                    && !maybe_slot_value(func, &tracked, addr).is_some_and(|(dss, _)| dss == lss)
                {
                    has_pair = true;
                    break 'pair_scan;
                }
            }
            if let InstructionData::Load {
                arg: addr,
                offset,
                ..
            } = func.dfg.insts[i]
                && loadfwd::notrap(func, i)
                && let Some(w) = load_width(func, i)
                && let Some((ss, Some(boff))) = maybe_slot_value(func, &tracked, addr)
                && let Some(o) = boff.checked_add(i64::from(offset))
                && o.checked_add(w).is_some()
            {
                block_loads.push((func.dfg.resolve_aliases(func.dfg.first_result(i)), ss));
            }
        }
    }
    if !has_pair {
        return 0;
    }
    let uses = Uses::new(func);
    let bad = slot_uses_untracked(func, &tracked, &uses);
    for ss in &bad {
        tracked.remove(ss);
    }
    if tracked.is_empty() {
        return 0;
    }
    let all_poison = FxHashSet::default();

    // Forward may-write fixpoint.
    let mut in_state: SecondaryMap<Block, Option<FxHashMap<StackSlot, Written>>> =
        SecondaryMap::new();
    let mut out_state: SecondaryMap<Block, FxHashMap<StackSlot, Written>> = SecondaryMap::new();
    in_state[entry] = Some(FxHashMap::default());
    let mut q = VecDeque::new();
    let mut inq: SecondaryMap<Block, bool> = SecondaryMap::new();
    q.push_back(entry);
    inq[entry] = true;
    let budget = func.layout.num_blocks().saturating_mul(8).max(64);
    let mut pops = 0usize;
    while let Some(b) = q.pop_front() {
        inq[b] = false;
        pops += 1;
        if pops > budget {
            return 0;
        }
        let Some(mut st) = in_state[b].clone() else {
            continue;
        };
        transfer_block(func, b, &tracked, &mut st, &all_poison, None);
        out_state[b] = st;
        for s in cfg.succ_iter(b) {
            let changed = match in_state[s].as_mut() {
                None => {
                    in_state[s] = Some(out_state[b].clone());
                    true
                }
                Some(dst) => {
                    let mut c = false;
                    for (&ss, w) in &out_state[b] {
                        c |= dst.entry(ss).or_insert(Written::Empty).join(w);
                    }
                    c
                }
            };
            if changed && !inq[s] {
                q.push_back(s);
                inq[s] = true;
            }
        }
    }

    // Collect dead store/load pairs.
    let mut pairs: Vec<(Inst, Inst)> = Vec::new();
    for b in func.layout.blocks() {
        let Some(mut st) = in_state[b].clone() else {
            continue;
        };
        transfer_block(func, b, &tracked, &mut st, &all_poison, Some(&mut pairs));
    }
    if pairs.is_empty() {
        return 0;
    }

    // Remove dead stores; remove their loads only if they have no other uses.
    let mut killed_stores: FxHashSet<Inst> = FxHashSet::default();
    let mut candidate_loads: FxHashSet<Inst> = FxHashSet::default();
    for &(si, li) in &pairs {
        if killed_stores.insert(si) {
            func.layout.remove_inst(si);
        }
        candidate_loads.insert(li);
    }
    // Check live uses of candidate loads (ignoring removed stores).
    let mut live_loads: FxHashSet<Inst> = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                let rv = func.dfg.resolve_aliases(v);
                if let ValueDef::Result(li, 0) = func.dfg.value_def(rv)
                    && candidate_loads.contains(&li)
                {
                    live_loads.insert(li);
                }
            }
        }
    }
    for li in candidate_loads {
        if !live_loads.contains(&li) {
            func.layout.remove_inst(li);
        }
    }
    killed_stores.len()
}
