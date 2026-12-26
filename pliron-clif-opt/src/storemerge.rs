//! `storemerge` (`PLIRON_STOREMERGE=1`, opt-in): coalesce adjacent constant
//! narrow integer stores in a basic block into wider little-endian constant
//! stores (e.g. `istore8 1, p+0x3c; istore8 0x80, p+0x3d` -> `istore16 0x8001,
//! p+0x3c`, or runs of 3/4/8 constant byte/word/dword stores into wider
//! `i64`/`i32`/`i16` stores).
//!
//! Only runs on targets where unaligned accesses are cheap and non-trapping
//! (`target.is_x64()`), and drops `aligned` on any widened store whose width
//! exceeds 1 byte so alignment traps cannot be introduced. Pure `iconst`
//! instructions may sit between stores of the same run; any other instruction
//! that may read/write memory, trap, call, or define the run's base flushes
//! the run.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    Endianness, Function, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, StackSlot,
    Type, Value, ValueDef, types,
};
use crate::target::Target;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    S(StackSlot),
    V(Value),
}

#[derive(Clone)]
struct ConstStore {
    inst: Inst,
    root: Root,
    base: Value,
    /// Offset relative to `root`.
    root_off: i64,
    /// Offset immediate as written relative to `base`.
    imm: i32,
    width: usize,
    val: u64,
    flags: MemFlagsData,
}

fn iconst(func: &Function, v: Value) -> Option<i64> {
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

fn root_of(func: &Function, v: Value) -> (Root, i64) {
    let mut v = func.dfg.resolve_aliases(v);
    let mut off = 0i64;
    for _ in 0..8 {
        let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
            break;
        };
        match func.dfg.insts[i] {
            InstructionData::StackAddr {
                opcode: Opcode::StackAddr,
                stack_slot,
                offset,
            } => return (Root::S(stack_slot), off.wrapping_add(i64::from(i32::from(offset)))),
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                if let Some(c) = iconst(func, args[1]) {
                    off = off.wrapping_add(c);
                    v = func.dfg.resolve_aliases(args[0]);
                } else if let Some(c) = iconst(func, args[0]) {
                    off = off.wrapping_add(c);
                    v = func.dfg.resolve_aliases(args[1]);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (Root::V(v), off)
}

fn as_const_store(func: &Function, inst: Inst) -> Option<ConstStore> {
    let InstructionData::Store {
        opcode,
        args,
        flags,
        offset,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let flags = func.dfg.mem_flags[flags];
    if !flags.notrap() || flags.volatile() || flags.explicit_endianness() == Some(Endianness::Big) {
        return None;
    }
    let ty = func.dfg.value_type(args[0]);
    let width = match opcode {
        Opcode::Istore8 => 1,
        Opcode::Istore16 => 2,
        Opcode::Istore32 => 4,
        Opcode::Store if ty.is_int() && !ty.is_vector() => match ty.bits() {
            8 => 1,
            16 => 2,
            32 => 4,
            _ => return None,
        },
        _ => return None,
    };
    let raw = iconst(func, args[0])? as u64;
    let mask = if width >= 8 {
        u64::MAX
    } else {
        (1u64 << (width * 8)) - 1
    };
    let base = func.dfg.resolve_aliases(args[1]);
    let imm = i32::from(offset);
    let (root, base_off) = root_of(func, base);
    let root_off = base_off.checked_add(i64::from(imm))?;
    Some(ConstStore {
        inst,
        root,
        base,
        root_off,
        imm,
        width,
        val: raw & mask,
        flags,
    })
}

fn store_ty(width: usize) -> Type {
    match width {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        8 => types::I64,
        _ => unreachable!(),
    }
}

fn emit_merged_run(func: &mut Function, run: &[ConstStore]) -> usize {
    if run.len() < 2 {
        return 0;
    }
    // Check total byte span and build a byte map in program order (later
    // writes overwrite earlier writes to the same byte).
    let mut min_off = i64::MAX;
    let mut max_off = i64::MIN;
    for s in run {
        min_off = min_off.min(s.root_off);
        let Some(end) = s.root_off.checked_add(s.width as i64) else {
            return 0;
        };
        max_off = max_off.max(end);
    }
    let span = (max_off - min_off) as usize;
    if span == 0 || span > 64 {
        return 0;
    }
    let mut bytes: Vec<Option<u8>> = vec![None; span];
    for s in run {
        let start = (s.root_off - min_off) as usize;
        for b in 0..s.width {
            bytes[start + b] = Some(((s.val >> (8 * b)) & 0xff) as u8);
        }
    }
    // Pick the store in the run whose base gives the lowest relative offset
    // fitting in `i32` for the entire span.
    let anchor = run.last().unwrap();
    let base_delta = anchor.root_off - i64::from(anchor.imm);
    let rel_base = min_off - base_delta;
    if i32::try_from(rel_base).is_err()
        || i32::try_from(rel_base + (span as i64)).is_err()
    {
        return 0;
    }
    // Also verify all stores share the same trap/endian/region flags (only
    // `aligned` may differ; widened stores clear `aligned`).
    let mut merged_flags = anchor.flags;
    merged_flags.set_aligned(false);
    let base_flags = merged_flags;
    for s in run {
        let mut sf = s.flags;
        sf.set_aligned(false);
        if sf != base_flags {
            return 0;
        }
    }
    // Partition contiguous populated slices into power-of-two widths.
    let mut plan: Vec<(usize, usize, u64)> = Vec::new();
    let mut i = 0usize;
    while i < span {
        if bytes[i].is_none() {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < span && bytes[j].is_some() {
            j += 1;
        }
        let mut k = i;
        while k < j {
            let rem = j - k;
            let w = if rem >= 8 {
                8
            } else if rem >= 4 {
                4
            } else if rem >= 2 {
                2
            } else {
                1
            };
            let mut val = 0u64;
            for b in 0..w {
                val |= u64::from(bytes[k + b].unwrap()) << (8 * b);
            }
            plan.push((k, w, val));
            k += w;
        }
        i = j;
    }
    if plan.len() >= run.len() {
        return 0;
    }
    let anchor_inst = anchor.inst;
    let anchor_base = anchor.base;
    let mut pos = FuncCursor::new(func);
    pos.goto_inst(anchor_inst);
    for (rel, w, val) in plan {
        let ty = store_ty(w);
        let c = pos.ins().iconst(ty, val as i64);
        let off = (rel_base + rel as i64) as i32;
        let f = if w == 1 {
            anchor.flags
        } else {
            base_flags
        };
        pos.ins().store(f, c, anchor_base, off);
    }
    let mut removed = 0usize;
    for s in run {
        pos.func.layout.remove_inst(s.inst);
        removed += 1;
    }
    removed
}

pub fn run(func: &mut Function, target: Target) -> usize {
    if !target.is_x64() {
        return 0;
    }
    let blocks: Vec<_> = func.layout.blocks().collect();
    let mut total = 0usize;
    for b in blocks {
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        let mut runs: Vec<Vec<ConstStore>> = Vec::new();
        let mut cur: Vec<ConstStore> = Vec::new();
        for inst in insts {
            if let Some(cs) = as_const_store(func, inst) {
                if let Some(last) = cur.last() {
                    if last.root == cs.root && (last.root_off - cs.root_off).abs() <= 64 {
                        cur.push(cs);
                        continue;
                    }
                    if cur.len() >= 2 {
                        runs.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                cur.push(cs);
                continue;
            }
            // Pure constants may sit between adjacent constant stores.
            if func.dfg.insts[inst].opcode() == Opcode::Iconst {
                continue;
            }
            if cur.len() >= 2 {
                runs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
        if cur.len() >= 2 {
            runs.push(cur);
        }
        for r in runs {
            total += emit_merged_run(func, &r);
        }
    }
    total
}
