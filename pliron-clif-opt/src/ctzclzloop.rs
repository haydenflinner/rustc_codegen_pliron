//! Hacker's Delight §5-3 / §5-4 `clz` and `ctz` loop idioms
//! (`PLIRON_CTZCLZ_LOOP=1` enables, opt-in; `=0` disables once default-on).
//!
//! Recognizes clean, pure, single-latch, single-exit innermost loops:
//!
//! * **CTZ (§5-4)**:
//!   ```text
//!   if x != 0 {
//!       let mut n = c0;
//!       while (x & 1) == 0 {
//!           n = n.wrapping_add(1);
//!           x >>= 1;
//!       }
//!   }
//!   ```
//!   Rewrites to `c0.wrapping_add(cast(ctz(x0)))`. Both pre-tested and rotated
//!   forms require `x0 != 0` proven on the entry edge (otherwise `x0 == 0`
//!   would loop forever); the rotated form additionally requires `(x0 & 1) == 0`
//!   proven on entry so `ctz(x0) >= 1`.
//!
//! * **CLZ (§5-3)**:
//!   ```text
//!   if x != 0 {
//!       let mut n = c0;
//!       while (x & SIGN_BIT) == 0 {
//!           n = n.wrapping_add(1);
//!           x <<= 1; // may be canonicalized to `x.wrapping_add(x)`
//!       }
//!   }
//!   ```
//!   Rewrites to `c0.wrapping_add(cast(clz(orig)))`. Handles the pre-tested
//!   form (`x0 != 0` proven on entry), the rotated form testing `nx`
//!   (`x0 != 0 && (x0 & SIGN_BIT) == 0`), and the pre-shifted rotated form
//!   rustc emits for `hd_clz_loop` (preheader shifts `x0 = orig << 1` under
//!   `orig != 0 && (orig & SIGN_BIT) == 0`, loop tests `p_x` and exits with
//!   `nc = p_c + 1 == c0 + clz(orig)`).
//!
//! Disjoint from `lowbit` (requires `urem`/`srem`) and `popcntloop` (requires
//! `x & (x - 1)`).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
    ValueDef,
};
use rustc_hash::FxHashSet;

use crate::loopidiom::{Edge, Info, deepest_first, edge_args, edge_dest, gather, iconst};

const MAX_CONV: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ctz,
    Clz,
}

struct Plan {
    kind: Kind,
    entry: Edge,
    exit: Edge,
    exit_dest: Block,
    exit_args: Vec<Option<Value>>,
    patch: Vec<(Inst, Vec<Value>)>,
    /// Operand passed to `ctz` / `clz`.
    src: Value,
    c0: Value,
    src_ty: Type,
    c_ty: Type,
}

fn sign_mask(ty: Type) -> i64 {
    (1u64 << (ty.bits() - 1)) as i64
}

fn resolve(func: &Function, v: Value) -> Value {
    func.dfg.resolve_aliases(v)
}

fn unwrap_ireduce(func: &Function, v: Value) -> Value {
    let v = resolve(func, v);
    if let ValueDef::Result(i, 0) = func.dfg.value_def(v) {
        if let InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } = func.dfg.insts[i]
        {
            return resolve(func, arg);
        }
    }
    v
}

/// If `v` is `base & mask` (either operand order, allowing an `ireduce` on
/// `base` when `mask == 1`), return `base`.
fn match_band_mask(func: &Function, v: Value, mask: i64, allow_ireduce: bool) -> Option<Value> {
    let v = resolve(func, v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Band,
        args,
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let (a, b) = (resolve(func, args[0]), resolve(func, args[1]));
    let base = if iconst(func, b) == Some(mask) {
        a
    } else if iconst(func, a) == Some(mask) {
        b
    } else {
        return None;
    };
    Some(if allow_ireduce {
        unwrap_ireduce(func, base)
    } else {
        base
    })
}

/// If `v` is `x >>u 1`, return `x`.
fn match_ushr_one(func: &Function, v: Value) -> Option<Value> {
    let v = resolve(func, v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Ushr,
        args,
    } = func.dfg.insts[i]
    else {
        return None;
    };
    let (a, b) = (resolve(func, args[0]), resolve(func, args[1]));
    (iconst(func, b) == Some(1)).then_some(a)
}

/// If `v` is `x << 1` or `x + x` (egraph's canonicalization of `x << 1`),
/// return `x`.
fn match_shl_one(func: &Function, v: Value) -> Option<Value> {
    let v = resolve(func, v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    let (a, b) = (resolve(func, args[0]), resolve(func, args[1]));
    match opcode {
        Opcode::Ishl if iconst(func, b) == Some(1) => Some(a),
        Opcode::Iadd if a == b => Some(a),
        _ => None,
    }
}

fn is_inc_one(func: &Function, v: Value, c: Value) -> bool {
    let v = resolve(func, v);
    let ValueDef::Result(i, 0) = func.dfg.value_def(v) else {
        return false;
    };
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return false;
    };
    let (a, b) = (resolve(func, args[0]), resolve(func, args[1]));
    match opcode {
        Opcode::Iadd => {
            (a == c && iconst(func, b) == Some(1)) || (b == c && iconst(func, a) == Some(1))
        }
        Opcode::Isub => a == c && iconst(func, b) == Some(-1),
        _ => false,
    }
}

fn invariant(func: &Function, info: &Info, v: Value) -> bool {
    let v = resolve(func, v);
    match func.dfg.value_def(v) {
        ValueDef::Param(b, _) => !info.body.contains(&b),
        ValueDef::Result(i, _) => func
            .layout
            .inst_block(i)
            .is_some_and(|b| !info.body.contains(&b)),
        ValueDef::Union(_, _) => false,
    }
}

fn out_val(func: &Function, info: &Info, v: Value) -> Option<Value> {
    let v = resolve(func, v);
    if invariant(func, info, v) {
        return Some(v);
    }
    if let ValueDef::Param(b, idx) = func.dfg.value_def(v) {
        if b == info.h {
            let la = resolve(func, edge_args(func, info.latches[0])[idx]);
            if la == v {
                return Some(resolve(func, info.entry_args[idx]));
            }
        }
    }
    None
}

fn body_is_pure(func: &Function, info: &Info, exit_inst: Inst) -> bool {
    for &b in &info.body {
        for i in func.layout.block_insts(b) {
            if i == exit_inst {
                continue;
            }
            let op = func.dfg.insts[i].opcode();
            if op.is_branch() {
                if op == Opcode::Jump {
                    continue;
                }
                return false;
            }
            if !matches!(
                op,
                Opcode::Iconst
                    | Opcode::Iadd
                    | Opcode::Isub
                    | Opcode::Band
                    | Opcode::Ushr
                    | Opcode::Ishl
                    | Opcode::Icmp
                    | Opcode::Uextend
                    | Opcode::Sextend
                    | Opcode::Ireduce
            ) {
                return false;
            }
        }
    }
    true
}

/// Walk up a short single-predecessor chain above `entry.inst` and check
/// whether a dominating `brif` proves `fact(arg, took_then)` holds on entry.
fn check_entry_guard<F>(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    entry: Edge,
    mut fact: F,
) -> bool
where
    F: FnMut(Value, bool) -> bool,
{
    let Some(eb) = func.layout.inst_block(entry.inst) else {
        return false;
    };
    // First check `entry.inst` itself (e.g. `brif (x & 1), exit, loop_header(x)`).
    if let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[entry.inst] {
        if blocks.len() == 2 && entry.slot <= 1 {
            let then_b = blocks[0].block(&func.dfg.value_lists);
            let else_b = blocks[1].block(&func.dfg.value_lists);
            if then_b != else_b && fact(resolve(func, arg), entry.slot == 0) {
                return true;
            }
        }
    }
    let mut cur = eb;
    for _ in 0..6 {
        let mut preds = cfg.pred_iter(cur);
        let Some(p) = preds.next() else {
            return false;
        };
        if preds.next().is_some() {
            return false;
        }
        if let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[p.inst] {
            if blocks.len() == 2 {
                let then_b = blocks[0].block(&func.dfg.value_lists);
                let else_b = blocks[1].block(&func.dfg.value_lists);
                let on_then = then_b == cur && else_b != cur;
                let on_else = else_b == cur && then_b != cur;
                if (on_then || on_else) && dt.dominates(p.block, eb, &func.layout) {
                    if fact(resolve(func, arg), on_then) {
                        return true;
                    }
                }
            }
        }
        cur = p.block;
    }
    false
}

/// Extract `(val, is_zero)` when `arg` tests `val == 0` / `val != 0` (or is `val` directly).
fn as_zero_test(func: &Function, arg: Value, took_then: bool) -> Option<(Value, bool)> {
    let c = resolve(func, arg);
    let ValueDef::Result(ci, 0) = func.dfg.value_def(c) else {
        // Direct `brif val, then, else`: `then` means `val != 0`, `else` means `val == 0`.
        return Some((c, !took_then));
    };
    if let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [a0, a1],
    } = func.dfg.insts[ci]
    {
        let lhs = if iconst(func, a1) == Some(0) {
            resolve(func, a0)
        } else if iconst(func, a0) == Some(0) {
            resolve(func, a1)
        } else {
            return None;
        };
        let is_zero = match (cond, took_then) {
            (IntCC::Equal, true) | (IntCC::NotEqual, false) => true,
            (IntCC::NotEqual, true) | (IntCC::Equal, false) => false,
            _ => return None,
        };
        return Some((lhs, is_zero));
    }
    // `arg` may itself be a `band` result tested directly by `brif`.
    Some((c, !took_then))
}

fn proven_nonzero_on_entry(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    entry: Edge,
    x: Value,
) -> bool {
    let x = resolve(func, x);
    check_entry_guard(func, cfg, dt, entry, |arg, took_then| {
        matches!(as_zero_test(func, arg, took_then), Some((v, false)) if v == x)
    })
}

fn proven_masked_zero_on_entry(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    entry: Edge,
    x: Value,
    mask: i64,
    allow_ireduce: bool,
) -> bool {
    let x = resolve(func, x);
    check_entry_guard(func, cfg, dt, entry, |arg, took_then| {
        matches!(as_zero_test(func, arg, took_then), Some((v, true)) if match_band_mask(func, v, mask, allow_ireduce) == Some(x))
    })
}

/// Extract the value `v` such that the exit edge is taken iff `(v & mask) != 0`.
fn exit_mask_test(
    func: &Function,
    info: &Info,
    exit: Edge,
    mask: i64,
    allow_ireduce: bool,
) -> Option<Value> {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[exit.inst] else {
        return None;
    };
    if blocks.len() != 2 || exit.slot > 1 {
        return None;
    }
    let stay_slot = 1 - exit.slot;
    if !info
        .body
        .contains(&blocks[stay_slot].block(&func.dfg.value_lists))
    {
        return None;
    }
    // We want "stay iff (v & mask) == 0".
    let stay_is_then = stay_slot == 0;
    let (tested, is_zero) = as_zero_test(func, arg, stay_is_then)?;
    if !is_zero {
        return None;
    }
    match_band_mask(func, tested, mask, allow_ireduce)
}

fn plan(func: &Function, info: &Info, cfg: &ControlFlowGraph, dt: &DominatorTree) -> Option<Plan> {
    if info.latches.len() != 1 || info.exits.len() != 1 {
        return None;
    }
    let exit = info.exits[0];
    if !body_is_pure(func, info, exit.inst) {
        return None;
    }
    let latch_args = edge_args(func, info.latches[0]);
    let params = func.dfg.block_params(info.h);
    if params.len() < 2 || latch_args.len() != params.len() || info.entry_args.len() != params.len()
    {
        return None;
    }

    let mut kind_opt = None;
    let mut px_idx = None;
    let mut pc_idx = None;
    for (idx, &p) in params.iter().enumerate() {
        let la = resolve(func, latch_args[idx]);
        if la == p {
            continue;
        }
        if match_ushr_one(func, la) == Some(p) && px_idx.is_none() {
            px_idx = Some(idx);
            kind_opt = Some(Kind::Ctz);
        } else if match_shl_one(func, la) == Some(p) && px_idx.is_none() {
            px_idx = Some(idx);
            kind_opt = Some(Kind::Clz);
        } else if is_inc_one(func, la, p) && pc_idx.is_none() {
            pc_idx = Some(idx);
        } else {
            return None;
        }
    }
    let (kind, xi, ci) = (kind_opt?, px_idx?, pc_idx?);
    let p_x = params[xi];
    let p_c = params[ci];
    let nx = resolve(func, latch_args[xi]);
    let nc = resolve(func, latch_args[ci]);

    let x_ty = func.dfg.value_type(p_x);
    let c_ty = func.dfg.value_type(p_c);
    if !x_ty.is_int() || x_ty.is_vector() || !(8..=64).contains(&x_ty.bits()) {
        return None;
    }
    if !c_ty.is_int() || c_ty.is_vector() || !(8..=64).contains(&c_ty.bits()) {
        return None;
    }

    let x0 = resolve(func, info.entry_args[xi]);
    let c0 = resolve(func, info.entry_args[ci]);

    let (count_out, src) = match kind {
        Kind::Ctz => {
            let tested = exit_mask_test(func, info, exit, 1, true)?;
            if tested == p_x {
                // Pre-tested: `while (x & 1) == 0 { c += 1; x >>= 1; }`.
                if !proven_nonzero_on_entry(func, cfg, dt, info.entry, x0) {
                    return None;
                }
                (p_c, x0)
            } else if tested == nx {
                // Rotated: entry must satisfy `x0 != 0 && (x0 & 1) == 0`.
                if !proven_nonzero_on_entry(func, cfg, dt, info.entry, x0)
                    || !proven_masked_zero_on_entry(func, cfg, dt, info.entry, x0, 1, true)
                {
                    return None;
                }
                (nc, x0)
            } else {
                return None;
            }
        }
        Kind::Clz => {
            let mask = sign_mask(x_ty);
            let tested = exit_mask_test(func, info, exit, mask, false)?;
            if tested == nx {
                // Rotated without pre-shift: `x0 != 0 && (x0 & SIGN_BIT) == 0`.
                if !proven_nonzero_on_entry(func, cfg, dt, info.entry, x0)
                    || !proven_masked_zero_on_entry(func, cfg, dt, info.entry, x0, mask, false)
                {
                    return None;
                }
                (nc, x0)
            } else if tested == p_x {
                // Pre-tested OR pre-shifted rotated (`hd_clz_loop`).
                if let Some(orig) = match_shl_one(func, x0) {
                    if proven_nonzero_on_entry(func, cfg, dt, info.entry, orig)
                        && proven_masked_zero_on_entry(
                            func, cfg, dt, info.entry, orig, mask, false,
                        )
                    {
                        // Pre-shifted rotated: `c0 + 1 + clz(orig << 1) == c0 + clz(orig)`.
                        (nc, orig)
                    } else {
                        return None;
                    }
                } else {
                    // Reject ambiguous exit value: pre-tested reads `p_c`.
                    if !proven_nonzero_on_entry(func, cfg, dt, info.entry, x0) {
                        return None;
                    }
                    (p_c, x0)
                }
            } else {
                return None;
            }
        }
    };

    let raw_exit_args = edge_args(func, exit);
    let mut exit_args = Vec::with_capacity(raw_exit_args.len());
    for &a in &raw_exit_args {
        let a = resolve(func, a);
        if a == count_out {
            exit_args.push(None);
        } else {
            exit_args.push(Some(out_val(func, info, a)?));
        }
    }

    let exit_dest = edge_dest(func, exit);
    let single_pred = cfg.pred_iter(exit_dest).count() == 1;
    let mut patch: Vec<(Inst, Vec<Value>)> = Vec::new();
    for b in func.layout.blocks() {
        if info.body.contains(&b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let mut ws: Vec<Value> = Vec::new();
            for w in func.dfg.inst_values(i) {
                let wr = resolve(func, w);
                if wr == count_out {
                    ws.push(w);
                    continue;
                }
                let loop_def = match func.dfg.value_def(wr) {
                    ValueDef::Param(pb, _) => pb == info.h,
                    ValueDef::Result(di, _) => func
                        .layout
                        .inst_block(di)
                        .is_some_and(|db| info.body.contains(&db)),
                    ValueDef::Union(_, _) => false,
                };
                if loop_def {
                    return None;
                }
            }
            if !ws.is_empty() {
                if !single_pred || !dt.dominates(exit_dest, b, &func.layout) {
                    return None;
                }
                patch.push((i, ws));
            }
        }
    }

    // Refuse if `count_out` is used directly in the exit terminator's other arm.
    if let InstructionData::Brif { blocks, .. } = func.dfg.insts[exit.inst] {
        for (slot, bc) in blocks.iter().enumerate() {
            if slot != exit.slot && !info.body.contains(&bc.block(&func.dfg.value_lists)) {
                if bc.args(&func.dfg.value_lists).any(|a| match a {
                    BlockArg::Value(v) => resolve(func, v) == count_out,
                    BlockArg::TryCallRet(_) | BlockArg::TryCallExn(_) => false,
                }) {
                    return None;
                }
            }
        }
    }

    Some(Plan {
        kind,
        entry: info.entry,
        exit,
        exit_dest,
        exit_args,
        patch,
        src,
        c0,
        src_ty: x_ty,
        c_ty,
    })
}

fn apply(func: &mut Function, pl: &Plan) {
    let eb = func
        .layout
        .inst_block(pl.entry.inst)
        .expect("entry edge inst");
    let fast = func.dfg.make_block();
    func.layout.insert_block_after(fast, eb);
    if func.layout.is_cold(pl.exit_dest) {
        func.layout.set_cold(fast);
    }

    // Redirect direct uses of `count_out` through a new `exit_dest` param.
    let r = if pl.patch.is_empty() {
        None
    } else {
        let count_out_ref = pl.patch[0].1[0];
        let r = func.dfg.append_block_param(pl.exit_dest, pl.c_ty);
        {
            let dfg = &mut func.dfg;
            dfg.insts[pl.exit.inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                [pl.exit.slot]
                .append_argument(BlockArg::Value(count_out_ref), &mut dfg.value_lists);
        }
        for &(i, ref ws) in &pl.patch {
            let mut data = func.dfg.insts[i];
            {
                let dfg = &mut func.dfg;
                data.map_values(
                    &mut dfg.value_lists,
                    &mut dfg.jump_tables,
                    &mut dfg.exception_tables,
                    |v| if ws.contains(&v) { r } else { v },
                );
            }
            func.dfg.insts[i] = data;
        }
        Some(r)
    };

    {
        let mut pos = FuncCursor::new(func).at_bottom(fast);
        let mut cnt = match pl.kind {
            Kind::Ctz => pos.ins().ctz(pl.src),
            Kind::Clz => pos.ins().clz(pl.src),
        };
        if pl.c_ty.bits() < pl.src_ty.bits() {
            cnt = pos.ins().ireduce(pl.c_ty, cnt);
        } else if pl.c_ty.bits() > pl.src_ty.bits() {
            cnt = pos.ins().uextend(pl.c_ty, cnt);
        }
        let res = pos.ins().iadd(pl.c0, cnt);
        let mut args: Vec<BlockArg> = pl
            .exit_args
            .iter()
            .map(|a| BlockArg::Value(a.unwrap_or(res)))
            .collect();
        if r.is_some() {
            args.push(BlockArg::Value(res));
        }
        pos.ins().jump(pl.exit_dest, &args);
    }

    let dfg = &mut func.dfg;
    dfg.insts[pl.entry.inst]
        .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[pl.entry.slot] =
        BlockCall::new(fast, [], &mut dfg.value_lists);
}

pub fn run(func: &mut Function, an: &mut crate::pipeline::Analysis) -> usize {
    let mut n = 0;
    let mut done: FxHashSet<Block> = FxHashSet::default();
    'outer: for _ in 0..MAX_CONV {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        for lp in deepest_first(la) {
            let h = la.loop_header(lp);
            if done.contains(&h) {
                continue;
            }
            let Some(info) = gather(func, cfg, dt, la, lp) else {
                continue;
            };
            let Some(pl) = plan(func, &info, cfg, dt) else {
                continue;
            };
            tracing::debug!(
                target: "pliron::ctzclzloop",
                "ctzclzloop {:?} -> {:?}",
                h,
                pl.kind
            );
            apply(func, &pl);
            done.insert(h);
            n += 1;
            an.invalidate(func);
            continue 'outer;
        }
        break;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Analysis;
    use cranelift_codegen::ir::types;
    use cranelift_codegen::isa::CallConv;
    use cranelift_codegen::verifier::verify_function;

    fn count_op(func: &Function, op: Opcode) -> usize {
        func.layout
            .blocks()
            .flat_map(|b| func.layout.block_insts(b))
            .filter(|&i| func.dfg.insts[i].opcode() == op)
            .count()
    }

    fn run_pass(func: &mut Function) -> usize {
        let mut an = Analysis::default();
        let k = run(func, &mut an);
        verify_function(
            func,
            &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
        )
        .unwrap();
        k
    }

    fn make_ctz_rotated(guarded_nz: bool, guarded_even: bool) -> Function {
        let mut func = Function::new();
        func.signature
            .params
            .push(cranelift_codegen::ir::AbiParam::new(types::I64));
        func.signature
            .returns
            .push(cranelift_codegen::ir::AbiParam::new(types::I32));
        func.signature.call_conv = CallConv::SystemV;

        let b0 = func.dfg.make_block();
        let b1 = func.dfg.make_block();
        let b2 = func.dfg.make_block();
        let b3 = func.dfg.make_block();
        let b5 = func.dfg.make_block();
        let b7 = func.dfg.make_block();
        for b in [b0, b1, b2, b3, b5, b7] {
            func.layout.append_block(b);
        }
        let v0 = func.dfg.append_block_param(b0, types::I64);
        let p_x = func.dfg.append_block_param(b5, types::I64);
        let p_c = func.dfg.append_block_param(b5, types::I32);
        let r3 = func.dfg.append_block_param(b3, types::I32);

        let mut c = FuncCursor::new(&mut func).at_bottom(b0);
        let zero64 = c.ins().iconst(types::I64, 0);
        if guarded_nz {
            let is_z = c.ins().icmp(IntCC::Equal, v0, zero64);
            c.ins().brif(is_z, b1, &[], b2, &[]);
        } else {
            c.ins().jump(b2, &[]);
        }

        c.goto_bottom(b1);
        let c64 = c.ins().iconst(types::I32, 64);
        c.ins().return_(&[c64]);

        c.goto_bottom(b2);
        let zero32 = c.ins().iconst(types::I32, 0);
        let one32 = c.ins().iconst(types::I32, 1);
        if guarded_even {
            let r = c.ins().ireduce(types::I32, v0);
            let odd = c.ins().band(r, one32);
            c.ins().brif(
                odd,
                b3,
                &[BlockArg::Value(zero32)],
                b5,
                &[BlockArg::Value(v0), BlockArg::Value(zero32)],
            );
        } else {
            c.ins().jump(b5, &[BlockArg::Value(v0), BlockArg::Value(zero32)]);
        }

        c.goto_bottom(b3);
        c.ins().return_(&[r3]);

        c.goto_bottom(b5);
        let one64 = c.ins().iconst(types::I64, 1);
        let nx = c.ins().ushr(p_x, one64);
        let nr = c.ins().ireduce(types::I32, nx);
        let nbit = c.ins().band(nr, one32);
        let nc = c.ins().iadd(p_c, one32);
        c.ins().brif(
            nbit,
            b7,
            &[],
            b5,
            &[BlockArg::Value(nx), BlockArg::Value(nc)],
        );

        c.goto_bottom(b7);
        c.ins().return_(&[nc]);
        func
    }

    fn make_clz_preshifted_rotated(guarded_nz: bool, guarded_msb: bool) -> Function {
        let mut func = Function::new();
        func.signature
            .params
            .push(cranelift_codegen::ir::AbiParam::new(types::I64));
        func.signature
            .returns
            .push(cranelift_codegen::ir::AbiParam::new(types::I32));
        func.signature.call_conv = CallConv::SystemV;

        let b0 = func.dfg.make_block();
        let b1 = func.dfg.make_block();
        let b2 = func.dfg.make_block();
        let b3 = func.dfg.make_block();
        let b5 = func.dfg.make_block();
        let b7 = func.dfg.make_block();
        let b8 = func.dfg.make_block();
        for b in [b0, b1, b2, b3, b5, b7, b8] {
            func.layout.append_block(b);
        }
        let v0 = func.dfg.append_block_param(b0, types::I64);
        let p_c = func.dfg.append_block_param(b5, types::I32);
        let p_x = func.dfg.append_block_param(b5, types::I64);
        let r3 = func.dfg.append_block_param(b3, types::I32);

        let mut c = FuncCursor::new(&mut func).at_bottom(b0);
        let zero64 = c.ins().iconst(types::I64, 0);
        if guarded_nz {
            let is_z = c.ins().icmp(IntCC::Equal, v0, zero64);
            c.ins().brif(is_z, b1, &[], b2, &[]);
        } else {
            c.ins().jump(b2, &[]);
        }

        c.goto_bottom(b1);
        let c64 = c.ins().iconst(types::I32, 64);
        c.ins().return_(&[c64]);

        c.goto_bottom(b2);
        let msb = c.ins().iconst(types::I64, i64::MIN);
        let zero32 = c.ins().iconst(types::I32, 0);
        if guarded_msb {
            let top = c.ins().band(v0, msb);
            let tz = c.ins().icmp(IntCC::Equal, top, zero64);
            c.ins().brif(tz, b7, &[], b3, &[BlockArg::Value(zero32)]);
        } else {
            c.ins().jump(b7, &[]);
        }

        c.goto_bottom(b7);
        let sh = c.ins().iadd(v0, v0);
        let one32 = c.ins().iconst(types::I32, 1);
        c.ins().jump(b5, &[BlockArg::Value(zero32), BlockArg::Value(sh)]);

        c.goto_bottom(b3);
        c.ins().return_(&[r3]);

        c.goto_bottom(b5);
        let top5 = c.ins().band(p_x, msb);
        let tz5 = c.ins().icmp(IntCC::Equal, top5, zero64);
        let nc = c.ins().iadd(p_c, one32);
        let nx = c.ins().iadd(p_x, p_x);
        c.ins().brif(
            tz5,
            b5,
            &[BlockArg::Value(nc), BlockArg::Value(nx)],
            b8,
            &[],
        );

        c.goto_bottom(b8);
        c.ins().return_(&[nc]);
        func
    }

    #[test]
    fn converts_guarded_ctz_rotated() {
        let mut f = make_ctz_rotated(true, true);
        assert_eq!(run_pass(&mut f), 1);
        assert_eq!(count_op(&f, Opcode::Ctz), 1);
    }

    #[test]
    fn rejects_unguarded_ctz_rotated() {
        let mut f1 = make_ctz_rotated(false, true);
        assert_eq!(run_pass(&mut f1), 0);
        let mut f2 = make_ctz_rotated(true, false);
        assert_eq!(run_pass(&mut f2), 0);
    }

    #[test]
    fn converts_guarded_clz_preshifted_rotated() {
        let mut f = make_clz_preshifted_rotated(true, true);
        assert_eq!(run_pass(&mut f), 1);
        assert_eq!(count_op(&f, Opcode::Clz), 1);
    }

    #[test]
    fn rejects_unguarded_clz_preshifted_rotated() {
        let mut f1 = make_clz_preshifted_rotated(false, true);
        assert_eq!(run_pass(&mut f1), 0);
        let mut f2 = make_clz_preshifted_rotated(true, false);
        assert_eq!(run_pass(&mut f2), 0);
    }
}
