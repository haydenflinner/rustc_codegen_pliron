//! Paired-range branch folding (`PLIRON_ALPHARANGE=1`, opt-in).
//!
//! Collapses ASCII-alpha-style paired unsigned range tests:
//!
//! ```text
//! B0: brif (x >=u lo2), B1, B2
//! B1: brif (x <=u hi2), T(ta), F_hi(fha)
//! B2: brif (x >=u lo1), B3, L(la)
//! B3: brif (x <=u hi1), T(ta), F_mid(fma)
//! ```
//!
//! (or the symmetric `(lo1, hi1)` / `(lo2, hi2)` order) when `lo1 ^ lo2` is a
//! single bit `m`, `(lo1 | m) == lo2`, `(hi1 | m) == hi2`, and `[lo1, hi1]`
//! stays within one `m`-aligned block (no carry into bit `m`). In that case
//! `x in [lo1, hi1] U [lo2, hi2]` iff `((x & !m) - lo1) <=u (hi1 - lo1)`.
//!
//! On `lol_html`'s `tag_name_state`, ASCII letters (`'a'..'z'` | `'A'..'Z'`)
//! take one `and $0xdf; add $0xbf; cmp $0x19; jbe` branch instead of 3-4
//! branches; non-letters fall into a cold dispatch block that routes `< lo1`
//! to `L`, `> hi2` to `F_hi`, and `(hi1, lo2)` to `F_mid` (collapsing to a
//! single branch when `F_hi == F_mid`, or zero extra blocks when all three
//! match).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value,
    ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

fn iconst_ty_imm(func: &Function, v: Value) -> Option<(Type, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some((func.dfg.value_type(v), imm.bits())),
        _ => None,
    }
}

fn iconst_of(func: &Function, v: Value) -> Option<u64> {
    iconst_ty_imm(func, v).map(|(_, bits)| bits as u64)
}

fn arg_eq(func: &Function, a: BlockArg, b: BlockArg) -> bool {
    match (a, b) {
        (BlockArg::Value(va), BlockArg::Value(vb)) => {
            let va = func.dfg.resolve_aliases(va);
            let vb = func.dfg.resolve_aliases(vb);
            va == vb
                || iconst_ty_imm(func, va)
                    .zip(iconst_ty_imm(func, vb))
                    .is_some_and(|(ca, cb)| ca == cb)
        }
        _ => a == b,
    }
}

fn dest_eq(func: &Function, a: BlockCall, b: BlockCall) -> bool {
    if a.block(&func.dfg.value_lists) != b.block(&func.dfg.value_lists) {
        return false;
    }
    let aa: Vec<BlockArg> = a.args(&func.dfg.value_lists).collect();
    let ba: Vec<BlockArg> = b.args(&func.dfg.value_lists).collect();
    aa.len() == ba.len() && aa.into_iter().zip(ba).all(|(x, y)| arg_eq(func, x, y))
}

fn defined_in_any(func: &Function, v: Value, blks: [Block; 3]) -> bool {
    let v = func.dfg.resolve_aliases(v);
    matches!(
        func.dfg.value_def(v),
        ValueDef::Result(i, _) if func.layout.inst_block(i).is_some_and(|b| blks.contains(&b))
    )
}

fn args_rematable(func: &Function, args: &[BlockArg], absorbed: [Block; 3]) -> bool {
    args.iter().all(|&a| match a {
        BlockArg::Value(v) if defined_in_any(func, v, absorbed) => iconst_ty_imm(func, v).is_some(),
        _ => true,
    })
}

fn remat_args(cur: &mut FuncCursor<'_>, args: &mut [BlockArg], absorbed: [Block; 3]) {
    let mut cache: FxHashMap<(Type, i64), Value> = FxHashMap::default();
    for a in args.iter_mut() {
        if let BlockArg::Value(v) = *a
            && defined_in_any(cur.func, v, absorbed)
        {
            let (ty, imm) = iconst_ty_imm(cur.func, v).expect("verified iconst");
            let nv = *cache.entry((ty, imm)).or_insert_with(|| cur.ins().iconst(ty, imm));
            *a = BlockArg::Value(nv);
        }
    }
}

fn clone_dest(func: &mut Function, bc: BlockCall) -> (Block, Vec<BlockArg>) {
    (
        bc.block(&func.dfg.value_lists),
        bc.args(&func.dfg.value_lists).collect(),
    )
}

fn single_pred_is(cfg: &ControlFlowGraph, b: Block, p: Block) -> bool {
    let mut it = cfg.pred_iter(b);
    match (it.next(), it.next()) {
        (Some(pred), None) => pred.block == p,
        _ => false,
    }
}

/// Only `Iconst` / `Icmp` / `Brif` allowed in an absorbed intermediate block.
fn pure_cmp_block(func: &Function, b: Block) -> Option<(Value, IntCC, u64, BlockCall, BlockCall)> {
    if !func.dfg.block_params(b).is_empty() {
        return None;
    }
    let insts: Vec<Inst> = func.layout.block_insts(b).collect();
    if insts.is_empty() {
        return None;
    }
    let term = *insts.last()?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[term] else {
        return None;
    };
    let arg = func.dfg.resolve_aliases(arg);
    let ci = func.dfg.value_def(arg).inst()?;
    if func.layout.inst_block(ci) != Some(b) {
        return None;
    }
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
        return None;
    };
    for &i in &insts[..insts.len() - 1] {
        let op = func.dfg.insts[i].opcode();
        if !matches!(op, Opcode::Iconst | Opcode::Icmp) {
            return None;
        }
    }
    if let Some(k) = iconst_of(func, args[1]) {
        Some((
            func.dfg.resolve_aliases(args[0]),
            cond,
            k,
            blocks[0],
            blocks[1],
        ))
    } else {
        let k = iconst_of(func, args[0])?;
        Some((
            func.dfg.resolve_aliases(args[1]),
            cond.swap_args(),
            k,
            blocks[0],
            blocks[1],
        ))
    }
}

/// Normalize a branch comparing `x` against `k` into `(lo_inclusive, hi_test_target, lo_test_target)`
/// for `x >=u lo` (`lo_target` taken when `< lo`).
fn norm_uge(cond: IntCC, k: u64, umax: u64, t: BlockCall, e: BlockCall) -> Option<(u64, BlockCall, BlockCall)> {
    match cond {
        IntCC::UnsignedGreaterThanOrEqual => Some((k & umax, t, e)),
        IntCC::UnsignedGreaterThan => {
            let ku = k & umax;
            (ku < umax).then_some((ku + 1, t, e))
        }
        IntCC::UnsignedLessThan => Some((k & umax, e, t)),
        IntCC::UnsignedLessThanOrEqual => {
            let ku = k & umax;
            (ku < umax).then_some((ku + 1, e, t))
        }
        _ => None,
    }
}

/// Normalize a branch comparing `x` against `k` into `(hi_inclusive, in_range_target, above_target)`.
fn norm_ule(cond: IntCC, k: u64, umax: u64, t: BlockCall, e: BlockCall) -> Option<(u64, BlockCall, BlockCall)> {
    match cond {
        IntCC::UnsignedLessThanOrEqual => Some((k & umax, t, e)),
        IntCC::UnsignedLessThan => {
            let ku = k & umax;
            (ku > 0).then_some((ku - 1, t, e))
        }
        IntCC::UnsignedGreaterThan => Some((k & umax, e, t)),
        IntCC::UnsignedGreaterThanOrEqual => {
            let ku = k & umax;
            (ku > 0).then_some((ku - 1, e, t))
        }
        _ => None,
    }
}

fn paired_bit(lo1: u64, hi1: u64, lo2: u64, hi2: u64) -> Option<u64> {
    if lo1 >= lo2 || hi1 >= lo2 {
        return None;
    }
    let w = hi1.checked_sub(lo1)?;
    if hi2.checked_sub(lo2)? != w {
        return None;
    }
    let m = lo1 ^ lo2;
    if !m.is_power_of_two() {
        return None;
    }
    if (lo1 & m) != 0 || (hi1 & m) != 0 {
        return None;
    }
    if (lo1 | m) != lo2 || (hi1 | m) != hi2 {
        return None;
    }
    // `[lo1, hi1]` must not carry into bit `m`.
    if (lo1 & !(m - 1)) != (hi1 & !(m - 1)) {
        return None;
    }
    Some(m)
}

pub fn run(func: &mut Function, cfg: &ControlFlowGraph) -> usize {
    // Track external uses of any instruction result so we never delete a value
    // defined in an absorbed block that is still read outside.
    let mut users: rustc_hash::FxHashMap<Value, usize> = rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                *users.entry(func.dfg.resolve_aliases(v)).or_default() += 1;
            }
        }
    }
    let internal_only = |func: &Function, b: Block| -> bool {
        for i in func.layout.block_insts(b) {
            for &r in func.dfg.inst_results(i) {
                let r = func.dfg.resolve_aliases(r);
                let u = users.get(&r).copied().unwrap_or(0);
                // Every use must sit inside `b`.
                let mut inside = 0;
                for j in func.layout.block_insts(b) {
                    inside += func
                        .dfg
                        .inst_values(j)
                        .filter(|&v| func.dfg.resolve_aliases(v) == r)
                        .count();
                }
                if u != inside {
                    return false;
                }
            }
        }
        true
    };

    let mut changed = 0;
    let mut touched: FxHashSet<Block> = FxHashSet::default();
    let blocks: Vec<Block> = func.layout.blocks().collect();
    for b0 in blocks {
        if touched.contains(&b0) {
            continue;
        }
        let Some(t0) = func.layout.last_inst(b0) else {
            continue;
        };
        let InstructionData::Brif {
            arg: a0,
            blocks: br0,
            ..
        } = func.dfg.insts[t0]
        else {
            continue;
        };
        let a0 = func.dfg.resolve_aliases(a0);
        let Some(ci0) = func.dfg.value_def(a0).inst() else {
            continue;
        };
        let InstructionData::IntCompare {
            cond: c0,
            args: args0,
            ..
        } = func.dfg.insts[ci0]
        else {
            continue;
        };
        let (x, c0, k0) = if let Some(k) = iconst_of(func, args0[1]) {
            (func.dfg.resolve_aliases(args0[0]), c0, k)
        } else if let Some(k) = iconst_of(func, args0[0]) {
            (func.dfg.resolve_aliases(args0[1]), c0.swap_args(), k)
        } else {
            continue;
        };
        let ty = func.dfg.value_type(x);
        if !ty.is_int() || ty.is_vector() || ty.bits() < 8 || ty.bits() > 64 {
            continue;
        }
        let umax = if ty.bits() == 64 {
            u64::MAX
        } else {
            (1u64 << ty.bits()) - 1
        };
        let Some((lo2, b1_bc, b2_bc)) = norm_uge(c0, k0, umax, br0[0], br0[1]) else {
            continue;
        };
        if !b1_bc.args(&func.dfg.value_lists).next().is_none()
            || !b2_bc.args(&func.dfg.value_lists).next().is_none()
        {
            continue;
        }
        let b1 = b1_bc.block(&func.dfg.value_lists);
        let b2 = b2_bc.block(&func.dfg.value_lists);
        if b1 == b0 || b2 == b0 || b1 == b2 {
            continue;
        }
        if touched.contains(&b1) || touched.contains(&b2) {
            continue;
        }
        if !single_pred_is(cfg, b1, b0) || !single_pred_is(cfg, b2, b0) {
            continue;
        }
        if !internal_only(func, b1) || !internal_only(func, b2) {
            continue;
        }
        let Some((x1, c1, k1, b1t, b1e)) = pure_cmp_block(func, b1) else {
            continue;
        };
        let Some((x2, c2, k2, b2t, b2e)) = pure_cmp_block(func, b2) else {
            continue;
        };
        if x1 != x || x2 != x {
            continue;
        }
        let Some((hi2, t_bc, f_hi_bc)) = norm_ule(c1, k1, umax, b1t, b1e) else {
            continue;
        };
        let Some((lo1, b3_bc, l_bc)) = norm_uge(c2, k2, umax, b2t, b2e) else {
            continue;
        };
        if !b3_bc.args(&func.dfg.value_lists).next().is_none() {
            continue;
        }
        let b3 = b3_bc.block(&func.dfg.value_lists);
        if b3 == b0 || b3 == b1 || b3 == b2 || touched.contains(&b3) {
            continue;
        }
        if !single_pred_is(cfg, b3, b2) || !internal_only(func, b3) {
            continue;
        }
        let Some((x3, c3, k3, b3t, b3e)) = pure_cmp_block(func, b3) else {
            continue;
        };
        if x3 != x {
            continue;
        }
        let Some((hi1, t2_bc, f_mid_bc)) = norm_ule(c3, k3, umax, b3t, b3e) else {
            continue;
        };
        if !dest_eq(func, t_bc, t2_bc) {
            continue;
        }
        let Some(m) = paired_bit(lo1, hi1, lo2, hi2) else {
            continue;
        };
        let w = hi1 - lo1;
        // `x` must be defined outside `b1`/`b2`/`b3` (guaranteed if it dominates `t0`).
        if let ValueDef::Result(xd, _) = func.dfg.value_def(x)
            && matches!(func.layout.inst_block(xd), Some(b) if b == b1 || b == b2 || b == b3)
        {
            continue;
        }
        let (t_blk, mut t_args) = clone_dest(func, t_bc);
        let (l_blk, mut l_args) = clone_dest(func, l_bc);
        let (fhi_blk, mut fhi_args) = clone_dest(func, f_hi_bc);
        let (fmid_blk, mut fmid_args) = clone_dest(func, f_mid_bc);
        let absorbed = [b1, b2, b3];
        if !args_rematable(func, &t_args, absorbed)
            || !args_rematable(func, &l_args, absorbed)
            || !args_rematable(func, &fhi_args, absorbed)
            || !args_rematable(func, &fmid_args, absorbed)
        {
            continue;
        }
        let f_same = dest_eq(func, f_hi_bc, f_mid_bc);
        let all_same = f_same && dest_eq(func, f_hi_bc, l_bc);

        // Emit the fast single-range check in `b0`.
        let not_m = (!m) & umax;
        let neg_lo1 = 0u64.wrapping_sub(lo1) & umax;
        let mut cur = FuncCursor::new(func).at_inst(t0);
        let mask_v = cur.ins().iconst(ty, not_m as i64);
        let x_fold = cur.ins().band(x, mask_v);
        let neg_v = cur.ins().iconst(ty, neg_lo1 as i64);
        let x_off = cur.ins().iadd(x_fold, neg_v);
        let w_v = cur.ins().iconst(ty, w as i64);
        let ok = cur.ins().icmp(IntCC::UnsignedLessThanOrEqual, x_off, w_v);
        remat_args(&mut cur, &mut t_args, absorbed);

        if all_same {
            remat_args(&mut cur, &mut l_args, absorbed);
            cur.func.replace(t0).brif(ok, t_blk, &t_args, l_blk, &l_args);
        } else {
            let b_miss = cur.func.dfg.make_block();
            cur.func.layout.insert_block_after(b_miss, b0);
            cur.func.replace(t0).brif(ok, t_blk, &t_args, b_miss, &[]);
            let mut mcur = FuncCursor::new(cur.func).at_bottom(b_miss);
            let lo1_v = mcur.ins().iconst(ty, lo1 as i64);
            let is_lo = mcur.ins().icmp(IntCC::UnsignedLessThan, x, lo1_v);
            remat_args(&mut mcur, &mut l_args, absorbed);
            if f_same {
                remat_args(&mut mcur, &mut fhi_args, absorbed);
                mcur.ins().brif(is_lo, l_blk, &l_args, fhi_blk, &fhi_args);
            } else {
                let b_mid = mcur.func.dfg.make_block();
                mcur.func.layout.insert_block_after(b_mid, b_miss);
                mcur.ins().brif(is_lo, l_blk, &l_args, b_mid, &[]);
                let mut hcur = FuncCursor::new(mcur.func).at_bottom(b_mid);
                let hi2_v = hcur.ins().iconst(ty, hi2 as i64);
                let is_hi = hcur.ins().icmp(IntCC::UnsignedGreaterThan, x, hi2_v);
                remat_args(&mut hcur, &mut fhi_args, absorbed);
                remat_args(&mut hcur, &mut fmid_args, absorbed);
                hcur.ins().brif(is_hi, fhi_blk, &fhi_args, fmid_blk, &fmid_args);
            }
        }
        touched.insert(b0);
        touched.insert(b1);
        touched.insert(b2);
        touched.insert(b3);
        changed += 1;
    }
    if changed > 0 {
        crate::jumpthread::remove_unreachable_blocks(func);
    }
    changed
}
