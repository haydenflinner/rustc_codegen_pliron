//! Hacker's Delight §5-1 Kernighan population-count loop idiom
//! (`PLIRON_POPCNT_LOOP=1` enables, opt-in; `=0` disables once default-on).
//!
//! ```text
//! let mut c = c0;
//! while x != 0 {
//!     x &= x.wrapping_sub(1);
//!     c = c.wrapping_add(1);
//! }
//! ```
//! clears the least significant 1-bit of `x` once per iteration, so the loop
//! executes `popcnt(x)` times and yields `c0.wrapping_add(popcnt(x))`.
//!
//! Two loop shapes appear in real lowered CLIF (both single-header,
//! single-latch, single-exit, pure innermost loops):
//!   * **Pre-tested**: exit test is `x == 0` / `x != 0`; exit value is `p_c`.
//!     Exact for every `x0` including `0` (`c0 + popcnt(0) == c0`).
//!   * **Rotated (bottom-tested)**: exit test is `nx == 0` / `nx != 0` where
//!     `nx = p_x & (p_x - 1)`; exit value is `nc = p_c + 1`. Exact for every
//!     `x0 != 0` as `c0 + popcnt(x0)`. On `x0 == 0` the rotated body still
//!     runs once and returns `c0 + 1`, so when `x0 != 0` is not proven on
//!     the entry edge we emit `select(x0 == 0, c0 + 1, c0 + popcnt(x0))`
//!     to preserve exact zero-input semantics.
//!
//! Pass ordering: `lowbit` requires a `urem`/`srem` exit test, whereas this
//! pass rejects any loop containing div/rem or side effects; the two passes
//! are strictly disjoint. Both run before x86-64 isel's `PLIRON_X64_ANDZF`,
//! which still optimizes non-popcnt `while (x &= x - 1) != 0` loops such as
//! parity (`p ^= 1`).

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

/// Loops converted per function.
const MAX_CONV: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// Exit test reads header param `p_x`; exit result is header param `p_c`.
    PreTested,
    /// Exit test reads `nx = p_x & (p_x - 1)`; exit result is `nc = p_c + 1`.
    Rotated,
}

struct Plan {
    entry: Edge,
    exit: Edge,
    exit_dest: Block,
    /// Exit-edge args with `count_out` positions marked `None` (filled with
    /// the computed count at emit).
    exit_args: Vec<Option<Value>>,
    /// Direct uses of `count_out` in blocks dominated by single-pred `exit_dest`.
    patch: Vec<(Inst, Vec<Value>)>,
    form: Form,
    /// Entry value of `x` and `c` on `entry`.
    x0: Value,
    c0: Value,
    x_ty: Type,
    c_ty: Type,
    /// True if `x0 != 0` is already proven on the entry edge.
    x0_nonzero: bool,
}

/// `v` as `x - 1` (`isub x, 1` or `iadd x, -1`).
fn minus_one(func: &Function, v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    let (a, b) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    match opcode {
        Opcode::Isub if iconst(func, b) == Some(1) => Some(a),
        Opcode::Iadd if iconst(func, b) == Some(-1) => Some(a),
        Opcode::Iadd if iconst(func, a) == Some(-1) => Some(b),
        _ => None,
    }
}

/// True when `v` is `p & (p - 1)` (either operand order).
fn is_clear_lowbit(func: &Function, v: Value, p: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    let InstructionData::Binary {
        opcode: Opcode::Band,
        args,
    } = func.dfg.insts[i]
    else {
        return false;
    };
    let (a, b) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    (a == p && minus_one(func, b) == Some(p)) || (b == p && minus_one(func, a) == Some(p))
}

/// True when `v` is `c + 1` (`iadd c, 1`, `iadd 1, c`, or `isub c, -1`).
fn is_inc_one(func: &Function, v: Value, c: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return false;
    };
    let (a, b) = (
        func.dfg.resolve_aliases(args[0]),
        func.dfg.resolve_aliases(args[1]),
    );
    match opcode {
        Opcode::Iadd => {
            (a == c && iconst(func, b) == Some(1)) || (b == c && iconst(func, a) == Some(1))
        }
        Opcode::Isub => a == c && iconst(func, b) == Some(-1),
        _ => false,
    }
}

/// `v` loop-invariant in `info`'s view: defined outside the body, or a
/// header param the single latch feeds back unchanged.
fn invariant(func: &Function, info: &Info, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Param(pb, idx) if pb == info.h => {
            info.latches
                .iter()
                .all(|&l| edge_args(func, l).get(idx).copied() == Some(v))
        }
        ValueDef::Param(_, _) => true,
        ValueDef::Result(i, _) => func
            .layout
            .inst_block(i)
            .is_some_and(|b| !info.body.contains(&b)),
        _ => false,
    }
}

/// Value `v` reads as on the entry edge (`None` if loop-computed).
fn out_val(func: &Function, info: &Info, v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Param(pb, idx) if pb == info.h => {
            if invariant(func, info, v) {
                info.entry_args.get(idx).copied()
            } else {
                None
            }
        }
        ValueDef::Param(_, _) => Some(v),
        ValueDef::Result(i, _) => func
            .layout
            .inst_block(i)
            .is_some_and(|b| !info.body.contains(&b))
            .then_some(v),
        _ => None,
    }
}

/// Every instruction in the loop body (besides the single exiting `brif` and
/// unconditional `jump`s) must be side-effect-free pure ALU/compare/const.
fn body_is_pure(func: &Function, info: &Info, exit_inst: Inst) -> bool {
    for &b in &info.body {
        for i in func.layout.block_insts(b) {
            if i == exit_inst {
                continue;
            }
            let op = func.dfg.insts[i].opcode();
            if op == Opcode::Jump {
                continue;
            }
            if !matches!(
                op,
                Opcode::Iconst
                    | Opcode::Iadd
                    | Opcode::Isub
                    | Opcode::Band
                    | Opcode::Bor
                    | Opcode::Bxor
                    | Opcode::Icmp
                    | Opcode::Bnot
                    | Opcode::Ineg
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

/// True when `x0 != 0` is directly proven by a dominating `brif` guarding
/// the entry edge's source block (the shape rustc emits for `while x != 0`).
fn proven_nonzero_on_entry(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    entry: Edge,
    x0: Value,
) -> bool {
    let x0 = func.dfg.resolve_aliases(x0);
    let eb = func.layout.inst_block(entry.inst);
    let Some(eb) = eb else {
        return false;
    };
    let mut cur = eb;
    // Walk up a short single-pred chain (usually 0 or 1 hop: preheader -> guard).
    for _ in 0..4 {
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
                    let c = func.dfg.resolve_aliases(arg);
                    if let ValueDef::Result(ci, _) = func.dfg.value_def(c) {
                        if let InstructionData::IntCompare {
                            opcode: Opcode::Icmp,
                            cond,
                            args: [a0, a1],
                        } = func.dfg.insts[ci]
                        {
                            let lhs = if iconst(func, a1) == Some(0) {
                                Some(func.dfg.resolve_aliases(a0))
                            } else if iconst(func, a0) == Some(0) {
                                Some(func.dfg.resolve_aliases(a1))
                            } else {
                                None
                            };
                            if lhs == Some(x0) {
                                let want_ne = on_then;
                                if (want_ne && cond == IntCC::NotEqual)
                                    || (!want_ne && cond == IntCC::Equal)
                                {
                                    return true;
                                }
                            }
                        }
                    } else if c == x0 && on_then {
                        return true;
                    }
                }
            }
        }
        cur = p.block;
    }
    false
}

/// Extract the `(tested_val, stay_iff_nonzero)` from an exiting `brif`.
fn exit_zero_test(func: &Function, info: &Info, exit: Edge) -> Option<Value> {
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
    let c = func.dfg.resolve_aliases(arg);
    let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
        // Direct `brif x, stay, exit` (nonzero stays).
        return (stay_slot == 0).then_some(c);
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [a0, a1],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    // "stay iff tested != 0": slot 0 staying wants NotEqual, slot 1 Equal.
    let want = if stay_slot == 0 {
        IntCC::NotEqual
    } else {
        IntCC::Equal
    };
    if cond != want {
        return None;
    }
    if iconst(func, a1) == Some(0) {
        Some(func.dfg.resolve_aliases(a0))
    } else if iconst(func, a0) == Some(0) {
        Some(func.dfg.resolve_aliases(a1))
    } else {
        None
    }
}

fn plan(func: &Function, info: &Info, cfg: &ControlFlowGraph, dt: &DominatorTree) -> Option<Plan> {
    // Strictly clean single-latch, single-exit loop (no early exits).
    if info.latches.len() != 1 || info.exits.len() != 1 {
        return None;
    }
    let exit = info.exits[0];
    if !body_is_pure(func, info, exit.inst) {
        return None;
    }
    let tested = exit_zero_test(func, info, exit)?;
    let latch_args = edge_args(func, info.latches[0]);
    let params = func.dfg.block_params(info.h);
    if params.len() < 2 || latch_args.len() != params.len() || info.entry_args.len() != params.len()
    {
        return None;
    }

    // Identify the bit-clearing param `p_x` and counter param `p_c`.
    let mut px_idx = None;
    let mut pc_idx = None;
    for (idx, &p) in params.iter().enumerate() {
        let la = func.dfg.resolve_aliases(latch_args[idx]);
        if la == p {
            // Passthrough invariant param — allowed.
            continue;
        }
        if is_clear_lowbit(func, la, p) && px_idx.is_none() {
            px_idx = Some(idx);
        } else if is_inc_one(func, la, p) && pc_idx.is_none() {
            pc_idx = Some(idx);
        } else {
            // Any other loop-carried state disqualifies the idiom.
            return None;
        }
    }
    let (xi, ci) = (px_idx?, pc_idx?);
    let p_x = params[xi];
    let p_c = params[ci];
    let nx = func.dfg.resolve_aliases(latch_args[xi]);
    let nc = func.dfg.resolve_aliases(latch_args[ci]);

    let x_ty = func.dfg.value_type(p_x);
    let c_ty = func.dfg.value_type(p_c);
    if !x_ty.is_int() || x_ty.is_vector() || x_ty.bits() > 64 {
        return None;
    }
    if !c_ty.is_int() || c_ty.is_vector() || c_ty.bits() > 64 {
        return None;
    }
    // `popcnt` max is 64; reject if `c_ty` is narrower than `i8` (impossible in CLIF).
    if c_ty.bits() < 8 {
        return None;
    }

    let (form, count_out) = if tested == p_x {
        (Form::PreTested, p_c)
    } else if tested == nx {
        (Form::Rotated, nc)
    } else {
        return None;
    };

    let x0 = func.dfg.resolve_aliases(info.entry_args[xi]);
    let c0 = func.dfg.resolve_aliases(info.entry_args[ci]);

    // Exit args: every position is `count_out` (replaced by computed popcnt
    // result) or loop-invariant (passed through `out_val`).
    let raw_exit_args = edge_args(func, exit);
    let mut exit_args = Vec::with_capacity(raw_exit_args.len());
    for &a in &raw_exit_args {
        let a = func.dfg.resolve_aliases(a);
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
                let wr = func.dfg.resolve_aliases(w);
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
                    ValueDef::Union(_, _) => true,
                };
                if loop_def {
                    return None;
                }
            }
            if ws.is_empty() {
                continue;
            }
            if single_pred && dt.dominates(exit_dest, b, &func.layout) {
                patch.push((i, ws));
            } else {
                return None;
            }
        }
    }
    // Reject if `count_out` appears in the exit inst's own args or any other
    // branch slot that leaves the loop (the stay/latch slot is inside
    // `info.body` and is bypassed along with the loop).
    let ti = exit.inst;
    if func
        .dfg
        .inst_args(ti)
        .iter()
        .any(|&w| func.dfg.resolve_aliases(w) == count_out)
    {
        return None;
    }
    for (slot, bc) in func.dfg.insts[ti]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .enumerate()
    {
        if slot != exit.slot
            && !info.body.contains(&bc.block(&func.dfg.value_lists))
            && bc
                .args(&func.dfg.value_lists)
                .any(|x| x.as_value().is_some_and(|v| func.dfg.resolve_aliases(v) == count_out))
        {
            return None;
        }
    }

    let x0_nonzero =
        form == Form::PreTested || proven_nonzero_on_entry(func, cfg, dt, info.entry, x0);

    Some(Plan {
        entry: info.entry,
        exit,
        exit_dest,
        exit_args,
        patch,
        form,
        x0,
        c0,
        x_ty,
        c_ty,
        x0_nonzero,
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

    // Emit `c0 + cast(popcnt(x0))` (and zero-trip guard `select(x0 == 0, c0 + 1, ...)`
    // only for unguarded rotated loops).
    {
        let mut pos = FuncCursor::new(func).at_bottom(fast);
        let mut pc = pos.ins().popcnt(pl.x0);
        if pl.c_ty.bits() < pl.x_ty.bits() {
            pc = pos.ins().ireduce(pl.c_ty, pc);
        } else if pl.c_ty.bits() > pl.x_ty.bits() {
            pc = pos.ins().uextend(pl.c_ty, pc);
        }
        let sum = pos.ins().iadd(pl.c0, pc);
        let res = if pl.form == Form::Rotated && !pl.x0_nonzero {
            let z = pos.ins().iconst(pl.x_ty, 0);
            let is_z = pos.ins().icmp(IntCC::Equal, pl.x0, z);
            let one = pos.ins().iconst(pl.c_ty, 1);
            let c1 = pos.ins().iadd(pl.c0, one);
            pos.ins().select(is_z, c1, sum)
        } else {
            sum
        };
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

    // Redirect the entry edge straight to `fast`; the dead loop body is
    // cleaned up by `unreach`.
    let dfg = &mut func.dfg;
    dfg.insts[pl.entry.inst].branch_destination_mut(
        &mut dfg.jump_tables,
        &mut dfg.exception_tables,
    )[pl.entry.slot] = BlockCall::new(fast, [], &mut dfg.value_lists);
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
                target: "pliron::popcntloop",
                "popcntloop {:?} -> popcnt (form={:?}, nonzero={})",
                h,
                match pl.form {
                    Form::PreTested => "pre",
                    Form::Rotated => "rot",
                },
                pl.x0_nonzero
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
    use cranelift_codegen::cursor::{Cursor, FuncCursor};
    use cranelift_codegen::ir::types::{I32, I64};
    use cranelift_codegen::ir::{
        AbiParam, BlockArg, Function, InstBuilder, Opcode, Signature, UserFuncName,
    };
    use cranelift_codegen::isa::CallConv;

    fn verify(func: &Function) {
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        cranelift_codegen::verify_function(func, &flags).unwrap();
    }

    fn has_opcode(func: &Function, op: Opcode) -> bool {
        func.layout
            .blocks()
            .any(|b| func.layout.block_insts(b).any(|i| func.dfg.insts[i].opcode() == op))
    }

    /// Pre-tested textbook Kernighan loop: `c=0; while x!=0 { x&=x-1; c+=1 }`.
    #[test]
    fn converts_pretested_kernighan_i64_to_i32() {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let body = func.dfg.make_block();
        let out = func.dfg.make_block();
        for bl in [entry, h, body, out] {
            func.layout.append_block(bl);
        }
        let x0 = func.dfg.append_block_param(entry, I64);
        let px = func.dfg.append_block_param(h, I64);
        let pc = func.dfg.append_block_param(h, I32);
        let ro = func.dfg.append_block_param(out, I32);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let z = cur.ins().iconst(I32, 0);
            cur.ins().jump(h, &[BlockArg::Value(x0), BlockArg::Value(z)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let z = cur.ins().iconst(I64, 0);
            let c = cur.ins().icmp(IntCC::NotEqual, px, z);
            cur.ins().brif(c, body, &[], out, &[BlockArg::Value(pc)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(body);
            let one64 = cur.ins().iconst(I64, 1);
            let xm1 = cur.ins().isub(px, one64);
            let nx = cur.ins().band(px, xm1);
            let one32 = cur.ins().iconst(I32, 1);
            let nc = cur.ins().iadd(pc, one32);
            cur.ins().jump(h, &[BlockArg::Value(nx), BlockArg::Value(nc)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(out);
            cur.ins().return_(&[ro]);
        }
        verify(&func);
        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(run(&mut func, &mut an), 1, "{}", func.display());
        verify(&func);
        assert!(has_opcode(&func, Opcode::Popcnt), "{}", func.display());
        assert!(!has_opcode(&func, Opcode::Select), "pre-tested needs no select:\n{}", func.display());
    }

    /// Unguarded rotated loop: `do { x &= x-1; c += 1 } while x != 0`.
    /// Must emit a `select` so `x == 0` returns `c0 + 1`, not `c0`.
    #[test]
    fn rotated_unguarded_keeps_zero_select() {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let out = func.dfg.make_block();
        for bl in [entry, h, out] {
            func.layout.append_block(bl);
        }
        let x0 = func.dfg.append_block_param(entry, I64);
        let px = func.dfg.append_block_param(h, I64);
        let pc = func.dfg.append_block_param(h, I32);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let z = cur.ins().iconst(I32, 0);
            cur.ins().jump(h, &[BlockArg::Value(x0), BlockArg::Value(z)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one64 = cur.ins().iconst(I64, 1);
            let xm1 = cur.ins().isub(px, one64);
            let nx = cur.ins().band(px, xm1);
            let one32 = cur.ins().iconst(I32, 1);
            let nc = cur.ins().iadd(pc, one32);
            let z64 = cur.ins().iconst(I64, 0);
            let c = cur.ins().icmp(IntCC::NotEqual, nx, z64);
            cur.ins().brif(c, h, &[BlockArg::Value(nx), BlockArg::Value(nc)], out, &[]);
            // Direct use of `nc` in single-pred `out`.
            cur.goto_bottom(out);
            cur.ins().return_(&[nc]);
        }
        verify(&func);
        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(run(&mut func, &mut an), 1, "{}", func.display());
        verify(&func);
        assert!(has_opcode(&func, Opcode::Popcnt), "{}", func.display());
        assert!(has_opcode(&func, Opcode::Select), "unguarded rotated must preserve x=0:\n{}", func.display());
        assert_eq!(func.dfg.num_block_params(out), 1, "{}", func.display());
    }

    /// Guarded rotated loop (rustc's lowered `while x != 0`): no `select` needed.
    #[test]
    fn rotated_guarded_omits_zero_select() {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let pre = func.dfg.make_block();
        let h = func.dfg.make_block();
        let zero = func.dfg.make_block();
        let out = func.dfg.make_block();
        for bl in [entry, pre, h, zero, out] {
            func.layout.append_block(bl);
        }
        let x0 = func.dfg.append_block_param(entry, I64);
        let px = func.dfg.append_block_param(h, I64);
        let pc = func.dfg.append_block_param(h, I32);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let z64 = cur.ins().iconst(I64, 0);
            let nz = cur.ins().icmp(IntCC::NotEqual, x0, z64);
            cur.ins().brif(nz, pre, &[], zero, &[]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(pre);
            let z32 = cur.ins().iconst(I32, 0);
            cur.ins().jump(h, &[BlockArg::Value(x0), BlockArg::Value(z32)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one64 = cur.ins().iconst(I64, 1);
            let xm1 = cur.ins().isub(px, one64);
            let nx = cur.ins().band(px, xm1);
            let one32 = cur.ins().iconst(I32, 1);
            let nc = cur.ins().iadd(pc, one32);
            let z64 = cur.ins().iconst(I64, 0);
            let c = cur.ins().icmp(IntCC::NotEqual, nx, z64);
            cur.ins().brif(c, h, &[BlockArg::Value(nx), BlockArg::Value(nc)], out, &[]);
            cur.goto_bottom(out);
            cur.ins().return_(&[nc]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(zero);
            let z32 = cur.ins().iconst(I32, 0);
            cur.ins().return_(&[z32]);
        }
        verify(&func);
        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(run(&mut func, &mut an), 1, "{}", func.display());
        verify(&func);
        assert!(has_opcode(&func, Opcode::Popcnt), "{}", func.display());
        assert!(!has_opcode(&func, Opcode::Select), "guarded rotated should omit select:\n{}", func.display());
    }

    /// Reject parity loop (`p ^= 1`, not `c += 1`).
    #[test]
    fn rejects_parity_loop() {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let out = func.dfg.make_block();
        for bl in [entry, h, out] {
            func.layout.append_block(bl);
        }
        let x0 = func.dfg.append_block_param(entry, I64);
        let px = func.dfg.append_block_param(h, I64);
        let pp = func.dfg.append_block_param(h, I32);
        let ro = func.dfg.append_block_param(out, I32);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let z = cur.ins().iconst(I32, 0);
            cur.ins().jump(h, &[BlockArg::Value(x0), BlockArg::Value(z)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one64 = cur.ins().iconst(I64, 1);
            let xm1 = cur.ins().isub(px, one64);
            let nx = cur.ins().band(px, xm1);
            let one32 = cur.ins().iconst(I32, 1);
            let np = cur.ins().bxor(pp, one32);
            let z64 = cur.ins().iconst(I64, 0);
            let c = cur.ins().icmp(IntCC::NotEqual, nx, z64);
            cur.ins().brif(c, h, &[BlockArg::Value(nx), BlockArg::Value(np)], out, &[BlockArg::Value(np)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(out);
            cur.ins().return_(&[ro]);
        }
        verify(&func);
        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(run(&mut func, &mut an), 0, "{}", func.display());
    }

    /// Reject early-exit form (2 exits).
    #[test]
    fn rejects_early_exit() {
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I32));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let body = func.dfg.make_block();
        let out = func.dfg.make_block();
        for bl in [entry, h, body, out] {
            func.layout.append_block(bl);
        }
        let x0 = func.dfg.append_block_param(entry, I64);
        let px = func.dfg.append_block_param(h, I64);
        let pc = func.dfg.append_block_param(h, I32);
        let ro = func.dfg.append_block_param(out, I32);
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
            let z = cur.ins().iconst(I32, 0);
            cur.ins().jump(h, &[BlockArg::Value(x0), BlockArg::Value(z)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(h);
            let one64 = cur.ins().iconst(I64, 1);
            let xm1 = cur.ins().isub(px, one64);
            let nx = cur.ins().band(px, xm1);
            let one32 = cur.ins().iconst(I32, 1);
            let nc = cur.ins().iadd(pc, one32);
            let lim = cur.ins().iconst(I32, 5);
            let early = cur.ins().icmp(IntCC::Equal, nc, lim);
            cur.ins().brif(early, out, &[BlockArg::Value(nc)], body, &[]);
            cur.goto_bottom(body);
            let z64 = cur.ins().iconst(I64, 0);
            let c = cur.ins().icmp(IntCC::NotEqual, nx, z64);
            cur.ins().brif(c, h, &[BlockArg::Value(nx), BlockArg::Value(nc)], out, &[BlockArg::Value(nc)]);
        }
        {
            let mut cur = FuncCursor::new(&mut func).at_bottom(out);
            cur.ins().return_(&[ro]);
        }
        verify(&func);
        let mut an = crate::pipeline::Analysis::default();
        assert_eq!(run(&mut func, &mut an), 0, "{}", func.display());
    }
}
