//! Loads of a non-escaping stack slot that a store in the same block wrote
//! read the stored value instead, narrowing pun included; then stores to a
//! slot nothing reads go (`PLIRON_VEC_NNTHREAD`, the `vecprep` step ahead of
//! loopvec, in lane-typed innermost loops only).
//!
//! image's luma loop copies its `[f32; 2]` coefficient pair into a closure
//! slot as one `i64` on every trip and reads it back as two `f32`s. Each
//! read is a load from an address loopvec cannot stream (`addr`), so the
//! loop stays scalar. `loadfwd`'s general narrowing pun took it too, but
//! there it changed `horizontal_sample`'s tap loop (+34M instructions), so
//! this one runs only where loopvec is about to look.
//!
//! A slot is a candidate when its address goes only into `iadd` of
//! constants and into the address operand of loads and stores (no call, no
//! branch argument, no stored value: nothing else can name its bytes, so
//! only its own stores may change them). A forward scan of each block keeps
//! the stores to such slots; a load wholly inside one becomes that value,
//! a `bitcast` of it (same size, other kind) or, from a wider integer, an
//! `ireduce` of it shifted down by the byte offset (little-endian only:
//! the caller says). Linear in the function.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Block, Endianness, Function, InstBuilder, InstructionData, MemFlagsData, Opcode, StackSlot, Type, Value, types,
};
use rustc_hash::{FxHashMap, FxHashSet};

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

/// Every value that is `stack_addr ss + k` (through `iadd` of constants),
/// as `(ss, k)`, and the slots whose address escapes anywhere else.
fn slot_addrs(func: &Function) -> (FxHashMap<Value, (StackSlot, i64)>, FxHashSet<StackSlot>) {
    let mut addr: FxHashMap<Value, (StackSlot, i64)> = FxHashMap::default();
    // Two rounds: an `iadd` laid out ahead of its base's `stack_addr`.
    for _ in 0..2 {
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i] {
                    InstructionData::StackAddr { opcode: Opcode::StackAddr, stack_slot, offset } => {
                        addr.insert(func.dfg.first_result(i), (stack_slot, i64::from(i32::from(offset))));
                    }
                    InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                        let (a, c) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
                        let (base, k) = match (iconst(func, a), iconst(func, c)) {
                            (_, Some(k)) => (a, k),
                            (Some(k), None) => (c, k),
                            _ => continue,
                        };
                        if let Some(&(ss, o)) = addr.get(&base) {
                            addr.insert(func.dfg.first_result(i), (ss, o.wrapping_add(k)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let mut escaped: FxHashSet<StackSlot> = FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let slot_of = |v: Value| addr.get(&func.dfg.resolve_aliases(v)).map(|&(ss, _)| ss);
            match func.dfg.insts[i] {
                InstructionData::Load { opcode: Opcode::Load, .. } => {}
                InstructionData::Store { opcode: Opcode::Store, args, .. } => {
                    if let Some(ss) = slot_of(args[0]) {
                        escaped.insert(ss);
                    }
                }
                InstructionData::StackAddr { .. } => {}
                InstructionData::Binary { opcode: Opcode::Iadd, .. }
                    if addr.contains_key(&func.dfg.first_result(i)) => {}
                _ => {
                    for v in func.dfg.inst_values(i) {
                        if let Some(ss) = slot_of(v) {
                            escaped.insert(ss);
                        }
                    }
                }
            }
        }
    }
    (addr, escaped)
}

fn int_of(bytes: u32) -> Option<Type> {
    match bytes {
        1 => Some(types::I8),
        2 => Some(types::I16),
        4 => Some(types::I32),
        8 => Some(types::I64),
        _ => None,
    }
}

/// Forward slot loads in `blocks`, then drop stores to slots no load reads.
/// `le`: the target is little-endian (the narrowing pun reads the low bytes
/// first). Returns the loads forwarded plus the stores removed.
pub fn run(func: &mut Function, blocks: &FxHashSet<Block>, le: bool) -> usize {
    let (addr, escaped) = slot_addrs(func);
    if addr.is_empty() {
        return 0;
    }
    let ok = |ss: StackSlot| !escaped.contains(&ss);
    let at = |func: &Function, v: Value, off: i32| -> Option<(StackSlot, i64)> {
        let &(ss, k) = addr.get(&func.dfg.resolve_aliases(v))?;
        ok(ss).then_some((ss, k.wrapping_add(i64::from(off))))
    };
    let mut n = 0usize;
    let order: Vec<Block> = func.layout.blocks().filter(|b| blocks.contains(b)).collect();
    for b in order {
        // (slot, offset, bytes, value) of the stores seen in the block.
        let mut live: Vec<(StackSlot, i64, i64, Value)> = Vec::new();
        let mut pos = FuncCursor::new(func).at_top(b);
        while let Some(inst) = pos.next_inst() {
            match pos.func.dfg.insts[inst] {
                InstructionData::Store { opcode: Opcode::Store, args, offset, .. } => {
                    let Some((ss, o)) = at(pos.func, args[1], i32::from(offset)) else { continue };
                    let v = pos.func.dfg.resolve_aliases(args[0]);
                    let sz = i64::from(pos.func.dfg.value_type(v).bytes());
                    live.retain(|&(s, lo, len, _)| s != ss || lo + len <= o || o + sz <= lo);
                    live.push((ss, o, sz, v));
                }
                InstructionData::Load { opcode: Opcode::Load, arg, offset, .. } => {
                    let Some((ss, o)) = at(pos.func, arg, i32::from(offset)) else { continue };
                    let r = pos.func.dfg.first_result(inst);
                    let ty = pos.func.dfg.value_type(r);
                    if ty.is_vector() {
                        continue;
                    }
                    let sz = i64::from(ty.bytes());
                    let Some(&(_, lo, len, v)) =
                        live.iter().rev().find(|&&(s, lo, len, _)| s == ss && lo <= o && o + sz <= lo + len)
                    else {
                        continue;
                    };
                    let vt = pos.func.dfg.value_type(v);
                    if vt.is_vector() {
                        continue;
                    }
                    let flags = MemFlagsData::new().with_endianness(Endianness::Little);
                    // Build the pun where `v` is defined: an invariant
                    // stays out of the loop.
                    if sz != len || vt != ty {
                        match pos.func.dfg.value_def(v) {
                            cranelift_codegen::ir::ValueDef::Result(d, _) => pos.goto_after_inst(d),
                            cranelift_codegen::ir::ValueDef::Param(pb, _) => pos.goto_first_insertion_point(pb),
                            _ => continue,
                        }
                    }
                    let new = if sz == len {
                        if vt == ty {
                            v
                        } else if vt.bits() == ty.bits() && (vt.is_float() != ty.is_float()) {
                            pos.ins().bitcast(ty, flags, v)
                        } else {
                            continue;
                        }
                    } else {
                        // A narrower piece of a wider integer store.
                        if !le || !vt.is_int() || vt.bits() > 64 {
                            continue;
                        }
                        let Some(it) = int_of(sz as u32) else { continue };
                        if ty.is_float() && ty.bits() != it.bits() {
                            continue;
                        }
                        let d = o - lo;
                        let mut x = v;
                        if d > 0 {
                            let sh = pos.ins().iconst(vt, d * 8);
                            x = pos.ins().ushr(x, sh);
                        }
                        let x = pos.ins().ireduce(it, x);
                        if ty.is_float() { pos.ins().bitcast(ty, flags, x) } else { x }
                    };
                    pos.goto_inst(inst);
                    pos.func.dfg.clear_results(inst);
                    pos.func.dfg.change_to_alias(r, new);
                    pos.remove_inst_and_step_back();
                    n += 1;
                }
                _ => {}
            }
        }
    }
    if n == 0 {
        return 0;
    }
    // Slots no load reads any more: their stores write bytes nobody names.
    let mut read: FxHashSet<StackSlot> = FxHashSet::default();
    let mut stores: Vec<(cranelift_codegen::ir::Inst, StackSlot)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::Load { opcode: Opcode::Load, arg, .. } => {
                    if let Some(&(ss, _)) = addr.get(&func.dfg.resolve_aliases(arg)) {
                        read.insert(ss);
                    }
                }
                InstructionData::Store { opcode: Opcode::Store, args, .. } => {
                    if let Some(&(ss, _)) = addr.get(&func.dfg.resolve_aliases(args[1])) {
                        stores.push((i, ss));
                    }
                }
                _ => {}
            }
        }
    }
    for (i, ss) in stores {
        if ok(ss) && !read.contains(&ss) {
            func.layout.remove_inst(i);
            n += 1;
        }
    }
    n
}
