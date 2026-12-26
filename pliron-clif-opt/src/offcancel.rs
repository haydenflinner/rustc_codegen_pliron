//! Cancel offsetting constant displacements in indexed memory addresses
//! (`PLIRON_LOAD_OFFCANCEL=1`).
//!
//! When a target supports `[base, idx]` / `[base, idx, lsl #k]` indexed
//! addressing but cannot combine a register index with a nonzero immediate
//! displacement (`target.amode_scale() && !target.amode_index_disp()`, i.e.
//! AArch64), a load/store of the form:
//!
//! ```text
//! b1 = isub base, K        (often hoisted to a preheader)
//! a  = iadd b1, idx        (in block B)
//! v  = load a+K            (in block B, offset +K cancels -K)
//! ```
//!
//! forces `a` to be materialized (`add x, b1, idx; ldr v, [x, #K]`), even
//! though `((base - K) + idx) + K == base + idx` folds into a single
//! `ldr v, [base, idx]`.
//!
//! When every use of `a` is a memory access with either offset `0` (at most
//! one, so `a` folds into `[b1, idx]`) or offset `-delta` (canceling
//! `b1 = base + delta`), rewriting the canceling accesses to
//! `iadd(base, idx) + 0` eliminates the materialized `add` instruction.
//! Strictly linear `O(N)` over the function.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{Block, Function, Inst, InstBuilder, InstructionData, Opcode, Value};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

fn iconst_of(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

/// If `v` is `iadd(base, c)` or `isub(base, c)` with nonzero constant `c`,
/// return `(base, delta)` such that `v == base + delta`.
fn base_delta(func: &Function, v: Value) -> Option<(Value, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let inst = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[inst] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } => {
            if let Some(c) = iconst_of(func, args[1]) {
                (c != 0).then(|| (func.dfg.resolve_aliases(args[0]), c))
            } else if let Some(c) = iconst_of(func, args[0]) {
                (c != 0).then(|| (func.dfg.resolve_aliases(args[1]), c))
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args,
        } => {
            let c = iconst_of(func, args[1])?;
            let d = c.wrapping_neg();
            (d != 0).then(|| (func.dfg.resolve_aliases(args[0]), d))
        }
        _ => None,
    }
}

fn mem_access_bytes(func: &Function, inst: Inst) -> Option<u32> {
    match func.dfg.insts[inst] {
        InstructionData::Load { opcode, .. } => Some(match opcode {
            Opcode::Load => func.dfg.value_type(func.dfg.first_result(inst)).bytes(),
            Opcode::Uload8 | Opcode::Sload8 => 1,
            Opcode::Uload16 | Opcode::Sload16 => 2,
            Opcode::Uload32 | Opcode::Sload32 => 4,
            _ => return None,
        }),
        InstructionData::Store { opcode, args, .. } => Some(match opcode {
            Opcode::Store => func.dfg.value_type(args[0]).bytes(),
            Opcode::Istore8 => 1,
            Opcode::Istore16 => 2,
            Opcode::Istore32 => 4,
            _ => return None,
        }),
        _ => None,
    }
}

/// True when `other` can fold directly into an AArch64 `[base, other]` or
/// `[base, idx, lsl #k]` indexed addressing mode for `access_bytes`.
fn idx_folds(func: &Function, other: Value, access_bytes: u32) -> bool {
    if iconst_of(func, other).is_some() {
        return false;
    }
    let Some(inst) = func.dfg.value_def(other).inst() else {
        return true;
    };
    match func.dfg.insts[inst] {
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args,
        } => {
            let Some(k) = iconst_of(func, args[1]) else {
                return true;
            };
            (0..=3).contains(&k) && (1u32 << (k as u32)) == access_bytes
        }
        _ => true,
    }
}

struct AddrUses {
    non_mem: bool,
    mem: SmallVec<[(Inst, Block, i64, u32); 4]>,
}

pub fn run(func: &mut Function) -> usize {
    // 1. Collect all `iadd` definitions and their blocks in one O(N) pass.
    let mut iadds: Vec<(Value, Block, Value, Value)> = Vec::new();
    let mut tracked: FxHashMap<Value, AddrUses> = FxHashMap::default();
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            if let InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } = func.dfg.insts[inst]
            {
                let v = func.dfg.first_result(inst);
                if func.dfg.value_type(v).is_int() {
                    let a0 = func.dfg.resolve_aliases(args[0]);
                    let a1 = func.dfg.resolve_aliases(args[1]);
                    iadds.push((v, b, a0, a1));
                    tracked.insert(
                        v,
                        AddrUses {
                            non_mem: false,
                            mem: SmallVec::new(),
                        },
                    );
                }
            }
        }
    }
    if tracked.is_empty() {
        return 0;
    }

    // 2. Single O(N) scan over all instructions to classify every use of tracked `iadd`s.
    for b in func.layout.blocks() {
        for inst in func.layout.block_insts(b) {
            match func.dfg.insts[inst] {
                InstructionData::Load { arg, offset, .. } => {
                    let v = func.dfg.resolve_aliases(arg);
                    if let Some(u) = tracked.get_mut(&v) {
                        if let Some(bytes) = mem_access_bytes(func, inst) {
                            u.mem.push((inst, b, i32::from(offset) as i64, bytes));
                        } else {
                            u.non_mem = true;
                        }
                    }
                }
                InstructionData::Store { args, offset, .. } => {
                    let v0 = func.dfg.resolve_aliases(args[0]);
                    if let Some(u) = tracked.get_mut(&v0) {
                        u.non_mem = true;
                    }
                    let v1 = func.dfg.resolve_aliases(args[1]);
                    if let Some(u) = tracked.get_mut(&v1) {
                        if let Some(bytes) = mem_access_bytes(func, inst) {
                            u.mem.push((inst, b, i32::from(offset) as i64, bytes));
                        } else {
                            u.non_mem = true;
                        }
                    }
                }
                _ => {
                    for v in func.dfg.inst_values(inst) {
                        let rv = func.dfg.resolve_aliases(v);
                        if let Some(u) = tracked.get_mut(&rv) {
                            u.non_mem = true;
                        }
                    }
                }
            }
        }
    }

    // 3. Identify canceling edits.
    struct Rewrite {
        base: Value,
        other: Value,
        insts: SmallVec<[Inst; 4]>,
    }
    let mut rewrites: Vec<Rewrite> = Vec::new();

    for (v, b, a0, a1) in iadds {
        let u = &tracked[&v];
        if u.non_mem || u.mem.is_empty() {
            continue;
        }
        if !u.mem.iter().any(|&(_, _, off, _)| off != 0) {
            continue;
        }
        // Try both operand orders: `(a0 = base + delta, other = a1)` and vice versa.
        let mut chosen = None;
        for (cand_shifted, other) in [(a0, a1), (a1, a0)] {
            let Some((base, delta)) = base_delta(func, cand_shifted) else {
                continue;
            };
            if iconst_of(func, other).is_some() {
                continue;
            }
            if func.dfg.value_type(base) != func.dfg.value_type(v) {
                continue;
            }
            let mut zero_cnt = 0usize;
            let mut canceling: SmallVec<[Inst; 4]> = SmallVec::new();
            let mut ok = true;
            for &(mi, mb, off, bytes) in &u.mem {
                if off == 0 {
                    zero_cnt += 1;
                } else if mb == b && off.wrapping_add(delta) == 0 && idx_folds(func, other, bytes) {
                    canceling.push(mi);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && !canceling.is_empty() && zero_cnt <= 1 {
                chosen = Some((base, other, canceling));
                break;
            }
        }
        if let Some((base, other, insts)) = chosen
            && pliron_cfg::bisect("offcancel")
        {
            rewrites.push(Rewrite { base, other, insts });
        }
    }

    if rewrites.is_empty() {
        return 0;
    }

    // 4. Apply rewrites: emit a single-use `iadd(base, other)` right before
    // each canceling access so AArch64 always folds it into `[base, other]`.
    let mut n = 0;
    for rw in rewrites {
        for mi in rw.insts {
            let mut cur = FuncCursor::new(func).at_inst(mi);
            let new_addr = cur.ins().iadd(rw.base, rw.other);
            match &mut cur.func.dfg.insts[mi] {
                InstructionData::Load { arg, offset, .. } => {
                    *arg = new_addr;
                    *offset = 0.into();
                    n += 1;
                }
                InstructionData::Store { args, offset, .. } => {
                    args[1] = new_addr;
                    *offset = 0.into();
                    n += 1;
                }
                _ => {}
            }
        }
    }
    n
}
