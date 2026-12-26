//! Share a single `uextend.i32` across multiple unsigned uses of a dirty
//! narrow integer (`PLIRON_SHARE_UEXT=1`, opt-in, aarch64).
//!
//! On aarch64, an `i8`/`i16` whose defining op does not guarantee zeroed upper
//! bits (an entry param or call return without `uext`, a narrow `ireduce`, etc.)
//! gets a separate `uxtb`/`uxth` materialized inside every `icmp` and `uextend`
//! consumer because ISLE lowering does not CSE those hidden extends. When a
//! single narrow value feeds two or more unsigned constant compares or wide
//! `uextend`s, hoisting one `e = uextend.i32 v` right after `v`'s definition
//! lets every consumer read the clean 32-bit register directly (`uextend.i64 e`
//! is then a register alias under `PLIRON_UEXT32_CLEAN`).
//!
//! Example (`tokio::sync::oneshot::State::load`):
//!   `uxtb w18, w1; cmp w18, #3; ...; uxtb w30, w1; cmp w30, #2; ...; tst w1, #0xff`
//! becomes one `uxtb w8, w1` followed by `cmp w8, #3`, `cmp w8, #2`, `cbz w8`.

use cranelift_codegen::cursor::Cursor;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    ArgumentExtension, Block, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
    ValueDef, types,
};
use cranelift_codegen::isa::TargetIsa;

fn is_unsigned_cc(cc: IntCC) -> bool {
    matches!(
        cc,
        IntCC::Equal
            | IntCC::NotEqual
            | IntCC::UnsignedLessThan
            | IntCC::UnsignedLessThanOrEqual
            | IntCC::UnsignedGreaterThan
            | IntCC::UnsignedGreaterThanOrEqual
    )
}

fn narrow_mask(ty: Type) -> Option<u64> {
    match ty {
        types::I8 => Some(0xff),
        types::I16 => Some(0xffff),
        _ => None,
    }
}

fn iconst_u64(func: &Function, v: Value) -> Option<u64> {
    let inst = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits() as u64),
        _ => None,
    }
}

/// Conservative mirror of aarch64 `val_already_extended(Uext)` so we do not
/// insert a redundant `uextend.i32` for values lowering already treats as clean.
fn already_uext_clean(func: &Function, v: Value) -> bool {
    let Some(mask) = narrow_mask(func.dfg.value_type(v)) else {
        return true;
    };
    match func.dfg.value_def(v) {
        ValueDef::Param(block, idx) => {
            if func.layout.entry_block() == Some(block) {
                func.signature
                    .params
                    .get(idx)
                    .map(|p| p.extension == ArgumentExtension::Uext)
                    .unwrap_or(false)
            } else {
                false
            }
        }
        ValueDef::Result(inst, res_idx) => match &func.dfg.insts[inst] {
            InstructionData::Load { .. } => true,
            InstructionData::IntCompare { .. } | InstructionData::FloatCompare { .. } => true,
            InstructionData::Unary {
                opcode: Opcode::Uextend | Opcode::BlackBox,
                ..
            } => true,
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => (imm.bits() as u64) <= mask,
            InstructionData::Call { .. }
            | InstructionData::CallIndirect { .. }
            | InstructionData::TryCall { .. }
            | InstructionData::TryCallIndirect { .. } => func
                .dfg
                .call_signature(inst)
                .and_then(|sig| func.dfg.signatures[sig].returns.get(res_idx))
                .map(|p| p.extension == ArgumentExtension::Uext)
                .unwrap_or(false),
            _ => false,
        },
        ValueDef::Union(_, _) => false,
    }
}

enum UseKind {
    /// `uextend.i32 v` — replace all uses of result with `e` (or leave for DCE).
    Uext32(Inst),
    /// `uextend.i64 v` — rewrite arg to `e`.
    Uext64(Inst),
    /// `icmp cc v, const` (or commuted) — widen compare to `i32`.
    IcmpConst { inst: Inst, v_on_lhs: bool, kval: u64 },
}

pub fn run(func: &mut Function) -> usize {
    let uses = crate::uses::Uses::new(func);

    // Collect candidate narrow values: entry params + non-terminator inst results.
    let mut cands: Vec<(Value, Option<Block>, Option<Inst>)> = Vec::new();
    if let Some(entry) = func.layout.entry_block() {
        for &p in func.dfg.block_params(entry) {
            if narrow_mask(func.dfg.value_type(p)).is_some() && !already_uext_clean(func, p) {
                cands.push((p, Some(entry), None));
            }
        }
    }
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b in &blocks {
        for &p in func.dfg.block_params(*b) {
            if func.layout.entry_block() == Some(*b) {
                continue;
            }
            if narrow_mask(func.dfg.value_type(p)).is_some() && !already_uext_clean(func, p) {
                cands.push((p, Some(*b), None));
            }
        }
        for inst in func.layout.block_insts(*b) {
            if func.dfg.insts[inst].opcode().is_terminator() {
                continue;
            }
            for &r in func.dfg.inst_results(inst) {
                if narrow_mask(func.dfg.value_type(r)).is_some() && !already_uext_clean(func, r) {
                    cands.push((r, None, Some(inst)));
                }
            }
        }
    }

    let mut changed = 0usize;
    for (v, param_block, def_inst) in cands {
        let Some(mask) = narrow_mask(func.dfg.value_type(v)) else {
            continue;
        };
        let mut eligible: Vec<UseKind> = Vec::new();
        for &(_, u) in uses.sites(v) {
            match &func.dfg.insts[u] {
                InstructionData::Unary {
                    opcode: Opcode::Uextend,
                    arg,
                } if func.dfg.resolve_aliases(*arg) == v => {
                    let rty = func.dfg.value_type(func.dfg.first_result(u));
                    if rty == types::I32 {
                        eligible.push(UseKind::Uext32(u));
                    } else if rty == types::I64 {
                        eligible.push(UseKind::Uext64(u));
                    }
                }
                InstructionData::IntCompare { cond, args, .. } if is_unsigned_cc(*cond) => {
                    let a0 = func.dfg.resolve_aliases(args[0]);
                    let a1 = func.dfg.resolve_aliases(args[1]);
                    if a0 == v {
                        if let Some(k) = iconst_u64(func, a1) {
                            eligible.push(UseKind::IcmpConst {
                                inst: u,
                                v_on_lhs: true,
                                kval: k & mask,
                            });
                        }
                    } else if a1 == v {
                        if let Some(k) = iconst_u64(func, a0) {
                            eligible.push(UseKind::IcmpConst {
                                inst: u,
                                v_on_lhs: false,
                                kval: k & mask,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        if eligible.len() < 2 {
            continue;
        }
        let has_u64 = eligible.iter().any(|k| matches!(k, UseKind::Uext64(_)));
        let ext_ty = if has_u64 { types::I64 } else { types::I32 };
        let keep_count = eligible
            .iter()
            .filter(|k| !has_u64 || !matches!(k, UseKind::Uext32(_)))
            .count();
        if keep_count < 2 {
            continue;
        }
        if !pliron_cfg::bisect("shareuext") {
            continue;
        }

        // Hoist a single `e = uextend.{i32|i64} v` right after `v`'s def.
        // Using `i64` when any consumer is `uextend.i64` avoids Cranelift's
        // duplicate `uxtb` when `iadd(base, uextend.i64(uextend.i32 v))`
        // lowers inside a separate block's `amode`.
        let e = if let Some(b) = param_block {
            let Some(first) = func.layout.first_inst(b) else {
                continue;
            };
            let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(first);
            pos.ins().uextend(ext_ty, v)
        } else if let Some(di) = def_inst {
            let Some(next) = func.layout.next_inst(di) else {
                continue;
            };
            let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(next);
            pos.ins().uextend(ext_ty, v)
        } else {
            continue;
        };

        for kind in eligible {
            match kind {
                UseKind::Uext32(u) => {
                    if has_u64 {
                        continue;
                    }
                    let r = func.dfg.first_result(u);
                    func.dfg.detach_inst_results(u);
                    func.dfg.change_to_alias(r, e);
                    func.layout.remove_inst(u);
                }
                UseKind::Uext64(u) => {
                    if has_u64 {
                        let r = func.dfg.first_result(u);
                        func.dfg.detach_inst_results(u);
                        func.dfg.change_to_alias(r, e);
                        func.layout.remove_inst(u);
                    } else {
                        let InstructionData::Unary { arg, .. } = &mut func.dfg.insts[u] else {
                            continue;
                        };
                        *arg = e;
                    }
                }
                UseKind::IcmpConst {
                    inst: u,
                    v_on_lhs,
                    kval,
                } => {
                    let k = {
                        let mut pos = cranelift_codegen::cursor::FuncCursor::new(func).at_inst(u);
                        pos.ins().iconst(ext_ty, kval as i64)
                    };
                    let (lhs, rhs) = if v_on_lhs { (e, k) } else { (k, e) };
                    if let InstructionData::IntCompare { args, .. } = &mut func.dfg.insts[u] {
                        *args = [lhs, rhs];
                    }
                }
            }
            changed += 1;
        }
    }
    let _ = None::<&dyn TargetIsa>;
    changed
}
