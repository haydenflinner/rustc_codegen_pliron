//! Sink values computed ahead of a loop's zero-trip guard into the
//! guarded side (`PLIRON_GUARDSINK=1`, opt-in).
//!
//! `licm` hoists loop invariants into the preheader; `looprot` then turns
//! that preheader into the zero-trip guard (`brif n == 0, exit, pre`) and
//! the invariants sit above the test, paid on every call even when the
//! loop is skipped. hashbrown's `reserve_rehash` (lol_html, 6.5k calls,
//! zero items on that path) loaded foldhash's seed address five times and
//! built sponge constants before branching past the rehash loop.
//!
//! Rule, per block `b` ending in `brif`: walking up from the branch, a
//! single-result instruction moves to the top of successor `s` when every
//! use lies in a block `s` dominates (or in an instruction already moving
//! to `s`), `s`'s only predecessor is `b`, `s` is not a loop header and is
//! in `b`'s innermost loop. Pure, non-trapping instructions move freely; a
//! `notrap` load moves only when nothing between it and the branch may
//! write memory. One walk per block, uses from `uses::Uses`.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, Function, Inst, InstructionData, Opcode, StackSlot, Value};
use cranelift_codegen::loop_analysis::LoopAnalysis;
use rustc_hash::{FxHashMap, FxHashSet};

fn movable(func: &Function, i: Inst, loads_only: bool) -> Option<bool> {
    let d = &func.dfg.insts[i];
    let op = d.opcode();
    if func.dfg.inst_results(i).len() != 1 || op.is_branch() || op.is_call() || op.can_store() || op.other_side_effects() {
        return None;
    }
    if loads_only && !op.can_load() {
        return None;
    }
    if op.can_load() {
        // A load may move only past code that writes no memory.
        return match d {
            InstructionData::Load { flags, .. } if func.dfg.mem_flags[*flags].notrap() => Some(true),
            _ => None,
        };
    }
    if op.can_trap() || op == Opcode::BlackBox {
        return None;
    }
    Some(false)
}

pub fn run_loads(func: &mut Function) -> usize {
    run_with(func, true, false)
}

/// `PLIRON_LOADSINK_RET=1` (step `loadsink_ret`): `run_loads`, restricted to
/// branches where the sibling successor returns immediately without calls or
/// loops. Avoids splitting live work across non-returning arms (such as
/// `zstd`'s `encode_sequences`) while still eliminating wasted loads on early
/// returns (such as tokio's `<RestoreOnPending as Drop>::drop`).
pub fn run_loads_ret(func: &mut Function) -> usize {
    run_with(func, true, true)
}

pub fn run(func: &mut Function) -> usize {
    run_with(func, false, false)
}

/// Loads of `b` that have a pair partner in `b`: same base value, same
/// access width of 4, 8 or 16 bytes, offsets exactly one width apart.
fn pair_loads(func: &Function, b: Block) -> FxHashSet<Inst> {
    let mut by_key: FxHashMap<(Value, u32), Vec<(i64, Inst)>> = FxHashMap::default();
    for i in func.layout.block_insts(b) {
        let InstructionData::Load { opcode, arg, offset, .. } = func.dfg.insts[i] else { continue };
        let bytes = match opcode {
            Opcode::Load => func.dfg.value_type(func.dfg.first_result(i)).bytes(),
            Opcode::Uload32 | Opcode::Sload32 => 4,
            _ => continue,
        };
        if !matches!(bytes, 4 | 8 | 16) {
            continue;
        }
        let base = func.dfg.resolve_aliases(arg);
        by_key.entry((base, bytes)).or_default().push((i64::from(i32::from(offset)), i));
    }
    let mut out = FxHashSet::default();
    for ((_, bytes), mut v) in by_key {
        if v.len() < 2 {
            continue;
        }
        v.sort_unstable_by_key(|&(o, _)| o);
        for w in v.windows(2) {
            if w[1].0 - w[0].0 == i64::from(bytes) {
                out.insert(w[0].1);
                out.insert(w[1].1);
            }
        }
    }
    out
}

/// `PLIRON_LOADSINK=1` (step `loadsink`): the same walk for `notrap` loads
/// alone, pure values staying where they are. tokio's
/// `<RestoreOnPending as Drop>::drop` reads its `Cell<Budget>` (two bytes)
/// on entry and the payload byte only on the arm that stores it back: the
/// `ldrb` ran on the 440k of 560k calls that return at once, and its value
/// held a register across the arm. LLVM loads it in the arm.
fn is_leaf_return(func: &Function, b: Block) -> bool {
    let Some(last) = func.layout.last_inst(b) else {
        return false;
    };
    if func.dfg.insts[last].opcode() != Opcode::Return {
        return false;
    }
    func.layout.block_insts(b).all(|i| {
        let op = func.dfg.insts[i].opcode();
        !op.is_call() && !op.can_store() && !op.other_side_effects()
    })
}

fn run_with(func: &mut Function, loads_only: bool, ret_sibling_only: bool) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let mut la = LoopAnalysis::new();
    la.compute(func, &cfg, &dt);
    let uses = crate::uses::Uses::new(func);
    let single_pred = |s: Block| -> Option<Block> {
        let mut it = cfg.pred_iter(s);
        match (it.next(), it.next()) {
            (Some(p), None) => Some(p.block),
            _ => None,
        }
    };
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut n = 0;
    for b in blocks {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let InstructionData::Brif { blocks: bs, .. } = func.dfg.insts[t] else { continue };
        let succ = [bs[0].block(&func.dfg.value_lists), bs[1].block(&func.dfg.value_lists)];
        if succ[0] == succ[1] {
            continue;
        }
        let target_ok: Vec<bool> = (0..2)
            .map(|k| {
                let s = succ[k];
                single_pred(s) == Some(b)
                    && la.is_loop_header(s).is_none()
                    && la.innermost_loop(s) == la.innermost_loop(b)
                    && (!ret_sibling_only || is_leaf_return(func, succ[1 - k]))
            })
            .collect();
        if !target_ok.iter().any(|&x| x) {
            continue;
        }
        // Loads only: a load that could pair with another load of `b`
        // (`ldp`: same base, same 4/8/16-byte width, offsets one width
        // apart) stays: sinking one of a pair split zstd's
        // `BitReaderReversed::refill` `ldp` into two `ldr`s on the path that
        // reads both.
        let paired: FxHashSet<Inst> = if loads_only { pair_loads(func, b) } else { FxHashSet::default() };
        // Loads only: outside loops. Inside them, sunk loads cost zstd's
        // `encode_sequences` spill traffic (+2.6M with the pair rule).
        if loads_only && la.innermost_loop(b).is_some() {
            continue;
        }
        // Bottom-up: users later in `b` are decided before their defs.
        let mut dest: FxHashMap<Inst, usize> = FxHashMap::default();
        let mut mem_below = false;
        let mut cur = func.layout.prev_inst(t);
        while let Some(i) = cur {
            cur = func.layout.prev_inst(i);
            let Some(is_load) = movable(func, i, loads_only) else {
                let op = func.dfg.insts[i].opcode();
                if op.can_store() || op.is_call() || op.other_side_effects() {
                    mem_below = true;
                }
                continue;
            };
            if is_load && (mem_below || paired.contains(&i)) {
                continue;
            }
            let r = func.dfg.first_result(i);
            let sites = uses.sites(r);
            if sites.is_empty() {
                continue;
            }
            // The one successor every use sits under.
            let mut pick: Option<usize> = None;
            let ok = sites.iter().all(|&(_, u)| {
                let k = if let Some(&k) = dest.get(&u) {
                    k
                } else {
                    let Some(ub) = func.layout.inst_block(u) else { return true };
                    if ub == b {
                        return false;
                    }
                    match (0..2).find(|&k| target_ok[k] && dt.block_dominates(succ[k], ub)) {
                        Some(k) => k,
                        None => return false,
                    }
                };
                match pick {
                    None => {
                        pick = Some(k);
                        true
                    }
                    Some(p) => p == k,
                }
            });
            if !ok {
                continue;
            }
            let Some(k) = pick else { continue };
            if !pliron_cfg::bisect(if loads_only { "loadsink" } else { "guardsink" }) {
                continue;
            }
            dest.insert(i, k);
        }
        if dest.is_empty() {
            continue;
        }
        // Move in original order to the top of each target.
        let order: Vec<Inst> = func.layout.block_insts(b).filter(|i| dest.contains_key(i)).collect();
        let tops: [Option<Inst>; 2] = [func.layout.first_inst(succ[0]), func.layout.first_inst(succ[1])];
        for i in order {
            let k = dest[&i];
            let Some(top) = tops[k] else { continue };
            func.layout.remove_inst(i);
            func.layout.insert_inst(i, top);
            n += 1;
        }
    }
    n
}

/// Sink stores to a local `explicit_slot` into a cold single-predecessor
/// successor block when every read or escape of the slot is dominated by
/// that cold block (`PLIRON_COLDSTORE_SINK=1`, opt-in).
///
/// Rust bounds checks materialize the failing index into a stack slot
/// right above `brif in_bounds, hot, cold_panic` so the cold arm can hand
/// `&idx` to `panic_fmt`. Because the slot's address escapes inside the
/// cold arm, `slotprom` leaves the slot on memory and the hot loop pays a
/// stack store on every iteration (`petgraph::algo::toposort` stores into
/// `ss34`/`ss45`/`ss48` on every node and edge check).
///
/// Soundness: for a slot `ss`, every instruction referencing `ss` outside
/// blocks dominated by a single cold block `cold` (with `single_pred(cold)
/// == Some(b)` and `func.layout.is_cold(cold)`) must be a direct non-offset
/// `Store` through `stack_addr(ss)` in `b`. On the hot edge `ss` is never
/// observed before being overwritten or returning; on the cold edge the
/// sunk stores execute in their original order at the top of `cold` before
/// any read or escape of `ss`.
pub fn cold_stores(func: &mut Function) -> usize {
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::InstBuilder;

    let cfg = ControlFlowGraph::with_function(func);
    let dt = DominatorTree::with_function(func, &cfg);
    let uses = crate::uses::Uses::new(func);

    let single_pred = |s: Block| -> Option<Block> {
        let mut it = cfg.pred_iter(s);
        match (it.next(), it.next()) {
            (Some(p), None) => Some(p.block),
            _ => None,
        }
    };

    // Map each `stack_addr(ss)` value to `(def_inst, def_block, ss)`.
    let mut slot_addrs: FxHashMap<StackSlot, Vec<(Inst, Block, Value)>> = FxHashMap::default();
    let mut banned: FxHashSet<StackSlot> = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::StackAddr {
                    opcode: Opcode::StackAddr,
                    stack_slot,
                    offset,
                } => {
                    if i32::from(offset) != 0 {
                        banned.insert(stack_slot);
                        continue;
                    }
                    let v = func.dfg.first_result(i);
                    slot_addrs.entry(stack_slot).or_default().push((i, b, v));
                }
                _ => {}
            }
        }
    }

    let mut moved: FxHashSet<Inst> = FxHashSet::default();
    let mut n = 0usize;
    let mut slots: Vec<StackSlot> = slot_addrs.keys().copied().collect();
    slots.sort_by_key(|s| s.as_u32());

    for ss in slots {
        if banned.contains(&ss) {
            continue;
        }
        let addrs = &slot_addrs[&ss];
        // Identify direct non-escaping stores vs all other (read/escape) uses.
        let mut store_uses: Vec<(Inst, Block, Value, i32)> = Vec::new();
        let mut other_blocks: Vec<Block> = Vec::new();
        let mut ok = true;
        for &(_ai, _ab, av) in addrs {
            for &(_, u) in uses.sites(av) {
                let Some(ub) = func.layout.inst_block(u) else { continue };
                if let InstructionData::Store {
                    opcode: Opcode::Store,
                    flags,
                    args: [val, addr],
                    offset,
                } = func.dfg.insts[u]
                    && func.dfg.resolve_aliases(addr) == av
                    && func.dfg.resolve_aliases(val) != av
                    && func.dfg.mem_flags[flags].notrap()
                {
                    // Could `ub` be a cold block that already runs after a
                    // chosen `cold`? We check below once we know `cold`.
                    store_uses.push((u, ub, val, i32::from(offset)));
                } else {
                    other_blocks.push(ub);
                }
            }
        }
        if !ok || store_uses.is_empty() || other_blocks.is_empty() {
            continue;
        }
        // Pick a unique `(pred, cold)` pair from `store_uses` that lie in a
        // non-cold block ending in `brif` to a single-pred cold block.
        let mut candidate: Option<(Block, Block)> = None;
        for &(_u, ub, _val, _off) in &store_uses {
            if func.layout.is_cold(ub) {
                continue;
            }
            let Some(t) = func.layout.last_inst(ub) else {
                ok = false;
                break;
            };
            let InstructionData::Brif { blocks: bs, .. } = func.dfg.insts[t] else {
                continue;
            };
            let s0 = bs[0].block(&func.dfg.value_lists);
            let s1 = bs[1].block(&func.dfg.value_lists);
            if s0 == s1 {
                continue;
            }
            let c0 = func.layout.is_cold(s0) && single_pred(s0) == Some(ub);
            let c1 = func.layout.is_cold(s1) && single_pred(s1) == Some(ub);
            let cold = match (c0, c1) {
                (true, false) => s0,
                (false, true) => s1,
                _ => continue,
            };
            match candidate {
                None => candidate = Some((ub, cold)),
                Some((pb, pc)) if pb == ub && pc == cold => {}
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let Some((src, cold)) = candidate else { continue };
        if !dt.is_reachable(src) || !dt.is_reachable(cold) {
            continue;
        }
        // Every non-sunk use (and every store not in `src`) must be dominated
        // by `cold`, so skipping the stores on the hot arm is unobservable.
        if !other_blocks.iter().all(|&eb| dt.block_dominates(cold, eb)) {
            continue;
        }
        let mut to_sink: Vec<(Inst, Value, i32)> = Vec::new();
        for &(u, ub, val, off) in &store_uses {
            if ub == src {
                let rv = func.dfg.resolve_aliases(val);
                if moved.contains(&u) {
                    continue;
                }
                // `val` must dominate `cold` (true whenever defined before `src`'s terminator).
                to_sink.push((u, rv, off));
            } else if !dt.block_dominates(cold, ub) {
                ok = false;
                break;
            }
        }
        if !ok || to_sink.is_empty() {
            continue;
        }
        if !pliron_cfg::bisect("coldstore") {
            continue;
        }
        // Preserve original block order when inserting at the top of `cold`.
        let sink_set: FxHashSet<Inst> = to_sink.iter().map(|&(i, _, _)| i).collect();
        let ordered: Vec<(Inst, Value, i32)> = func
            .layout
            .block_insts(src)
            .filter_map(|i| {
                sink_set
                    .contains(&i)
                    .then(|| to_sink.iter().copied().find(|&(si, _, _)| si == i).unwrap())
            })
            .collect();
        let Some(top) = func.layout.first_inst(cold) else { continue };
        // Materialize a single `stack_addr` at the top of `cold` for the sunk stores.
        let addr_ty = func.dfg.value_type(addrs[0].2);
        let mut cur = FuncCursor::new(func).at_inst(top);
        let cold_addr = cur.ins().stack_addr(addr_ty, ss, 0);
        for (si, val, off) in ordered {
            let flags = match func.dfg.insts[si] {
                InstructionData::Store { flags, .. } => func.dfg.mem_flags[flags],
                _ => unreachable!(),
            };
            let mut cur = FuncCursor::new(func).at_inst(top);
            cur.ins().store(flags, val, cold_addr, off);
            func.layout.remove_inst(si);
            moved.insert(si);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::{
        AbiParam, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, UserFuncName, types,
    };
    use cranelift_codegen::isa::CallConv;

    fn make_fn(other_in_hot: bool, second_store_outside: bool) -> (Function, Block, Block, Block) {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::testcase("cs"), sig);
        let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let b0 = func.dfg.make_block();
        let b_mid = func.dfg.make_block();
        let b_hot = func.dfg.make_block();
        let b_cold = func.dfg.make_block();
        for b in [b0, b_mid, b_hot, b_cold] {
            func.layout.append_block(b);
        }
        func.layout.set_cold(b_cold);
        let x = func.dfg.append_block_param(b0, types::I64);
        let len = func.dfg.append_block_param(b0, types::I64);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
            if second_store_outside {
                let a = cur.ins().stack_addr(types::I64, ss, 0);
                cur.ins().store(MemFlagsData::trusted(), x, a, 0);
            }
            cur.ins().jump(b_mid, &[]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(b_mid);
            let a = cur.ins().stack_addr(types::I64, ss, 0);
            cur.ins().store(MemFlagsData::trusted(), x, a, 0);
            let c = cur.ins().icmp(
                cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThan,
                x,
                len,
            );
            cur.ins().brif(c, b_hot, &[], b_cold, &[]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(b_hot);
            if other_in_hot {
                let a = cur.ins().stack_addr(types::I64, ss, 0);
                let _ = cur.ins().load(types::I64, MemFlagsData::trusted(), a, 0);
            }
            cur.ins().return_(&[]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(b_cold);
            let a = cur.ins().stack_addr(types::I64, ss, 0);
            let _ = cur.ins().load(types::I64, MemFlagsData::trusted(), a, 0);
            cur.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        }
        (func, b_mid, b_hot, b_cold)
    }

    fn count_stores(func: &Function, b: Block) -> usize {
        func.layout
            .block_insts(b)
            .filter(|&i| matches!(func.dfg.insts[i], InstructionData::Store { .. }))
            .count()
    }

    #[test]
    fn cold_store_sinks_into_cold_panic_block() {
        let (mut func, b_mid, _b_hot, b_cold) = make_fn(false, false);
        assert_eq!(count_stores(&func, b_mid), 1);
        assert_eq!(count_stores(&func, b_cold), 0);
        assert_eq!(cold_stores(&mut func), 1);
        assert_eq!(count_stores(&func, b_mid), 0);
        assert_eq!(count_stores(&func, b_cold), 1);
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(&func, &flags).unwrap();
    }

    #[test]
    fn cold_store_bails_when_hot_or_outside_touches_slot() {
        let (mut func, b_mid, _b_hot, _b_cold) = make_fn(true, false);
        assert_eq!(cold_stores(&mut func), 0);
        assert_eq!(count_stores(&func, b_mid), 1);

        let (mut func, b_mid, _b_hot, _b_cold) = make_fn(false, true);
        assert_eq!(cold_stores(&mut func), 0);
        assert_eq!(count_stores(&func, b_mid), 1);
    }
}
