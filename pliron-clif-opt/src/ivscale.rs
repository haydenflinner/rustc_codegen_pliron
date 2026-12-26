//! Scale a unit-step loop counter `i` to `i << k` (`k in 1..=3`) when every
//! non-compare use of `i` is `ishl i, k` and its latch bound proves `i` stays
//! within `u_max >> k` (`PLIRON_IVSCALE=1`, default-off).
//!
//! Rust's `.chunks_exact(8).zip(...)` loops (e.g. `lz4_flex::count_same_bytes`)
//! step a counter `i = 1, 2, ...` by `1`, compare `i < len >> 3`, and shift
//! `i << 3` on every iteration for the pointer step and exits. Carrying `i << 3`
//! directly eliminates the per-iteration `lsl` (`lsl x19, x10, #3`, 88/746
//! samples in `lz4_flex::compress_internal`) and exit shifts without extra
//! registers.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    types, Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Value,
    ValueDef,
};
use cranelift_codegen::loop_analysis::Loop;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::pipeline::{Analysis, CfgDtLa};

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

fn umax_for_bits(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// Conservatively prove `v <=_u (u_max(ty) >> k)`.
fn bounded_for_shift(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    v: Value,
    k: u32,
    bits: u32,
    depth: u8,
) -> bool {
    if depth == 0 {
        return false;
    }
    let rv = func.dfg.resolve_aliases(v);
    let max_ok = umax_for_bits(bits) >> k;
    let def = func.dfg.value_def(rv);
    let i = match def {
        ValueDef::Result(i, _) => i,
        ValueDef::Param(pb, idx) => {
            let mut preds = cfg.pred_iter(pb);
            let (Some(pr), None) = (preds.next(), preds.next()) else {
                return false;
            };
            let mut calls = func.dfg.insts[pr.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .filter(|bc| bc.block(&func.dfg.value_lists) == pb);
            let (Some(bc), None) = (calls.next(), calls.next()) else {
                return false;
            };
            let Some(av) = bc.args(&func.dfg.value_lists).nth(idx).and_then(|a| a.as_value())
            else {
                return false;
            };
            return bounded_for_shift(func, cfg, av, k, bits, depth - 1);
        }
        _ => return false,
    };
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => (imm.bits() as u64 & umax_for_bits(bits)) <= max_ok,
        InstructionData::Binary {
            opcode: Opcode::Ushr,
            args,
        } => iconst_of(func, args[1]).is_some_and(|sh| sh >= 0 && (sh as u32) >= k),
        InstructionData::Binary {
            opcode: Opcode::Band,
            args,
        } => {
            iconst_of(func, args[0])
                .is_some_and(|c| (c as u64 & umax_for_bits(bits)) <= max_ok)
                || iconst_of(func, args[1])
                    .is_some_and(|c| (c as u64 & umax_for_bits(bits)) <= max_ok)
        }
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } => {
            let src_bits = func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits();
            src_bits + k <= bits
        }
        InstructionData::Ternary {
            opcode: Opcode::Select,
            args,
        } => {
            bounded_for_shift(func, cfg, args[1], k, bits, depth - 1)
                && bounded_for_shift(func, cfg, args[2], k, bits, depth - 1)
        }
        InstructionData::Binary {
            opcode: Opcode::Umin,
            args,
        } => {
            bounded_for_shift(func, cfg, args[0], k, bits, depth - 1)
                && bounded_for_shift(func, cfg, args[1], k, bits, depth - 1)
        }
        _ => false,
    }
}

fn is_loop_invariant(
    func: &Function,
    la: &cranelift_codegen::loop_analysis::LoopAnalysis,
    lp: Loop,
    v: Value,
) -> bool {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Param(pb, _) => !la.is_in_loop(pb, lp),
        ValueDef::Result(di, _) => func
            .layout
            .inst_block(di)
            .is_some_and(|db| !la.is_in_loop(db, lp)),
        _ => false,
    }
}

/// If `i` is `iadd p, 1` or `iadd 1, p` (resolved), return true.
fn is_add_one(func: &Function, i: Inst, p: Value) -> bool {
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args,
    } = func.dfg.insts[i]
    else {
        return false;
    };
    let a0 = func.dfg.resolve_aliases(args[0]);
    let a1 = func.dfg.resolve_aliases(args[1]);
    (a0 == p && iconst_of(func, a1) == Some(1)) || (a1 == p && iconst_of(func, a0) == Some(1))
}

/// Return true if terminator `t` of `pred_b` guarantees `p <_u lim` when
/// taking its edge to `h` (with `lim` one of the recorded `icmp` limits).
fn term_guards_lt(
    func: &Function,
    t: Inst,
    h: Block,
    p: Value,
    cmps: &[(Inst, Value, IntCC)],
) -> Option<Value> {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    let b0 = blocks[0].block(&func.dfg.value_lists);
    let b1 = blocks[1].block(&func.dfg.value_lists);
    if b0 == b1 {
        return None;
    }
    let arm = if b0 == h { 0 } else if b1 == h { 1 } else { return None };
    let rarg = func.dfg.resolve_aliases(arg);
    for &(ci, lim, p_cc) in cmps {
        if func.dfg.resolve_aliases(func.dfg.first_result(ci)) != rarg {
            continue;
        }
        // `p_cc` is already normalized to `p <cc> lim`.
        let eff = if arm == 0 { p_cc } else { p_cc.complement() };
        if eff == IntCC::UnsignedLessThan {
            let _ = p;
            return Some(lim);
        }
    }
    None
}

pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    let mut use_insts: FxHashMap<Value, Vec<(Block, Inst)>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                use_insts
                    .entry(func.dfg.resolve_aliases(v))
                    .or_default()
                    .push((b, i));
            }
        }
    }

    let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
    let loops: Vec<Loop> = la.loops().collect();
    if loops.is_empty() {
        return 0;
    }

    struct Plan {
        h: Block,
        k_idx: usize,
        p: Value,
        ty: types::Type,
        shift: u32,
        entries: Vec<(Block, Inst, usize, Value)>, // (pred_b, pred_t, edge, arg_val)
        latches: Vec<(Block, Inst, usize, Inst)>,  // (pred_b, pred_t, edge, step_inst)
        shifts: Vec<Inst>,
        cmps: Vec<(Inst, Value, IntCC, bool)>, // (ci, lim, p_cc, lim_dom_preheader)
        preheader: Option<Block>,
    }

    let mut plans: Vec<Plan> = Vec::new();
    let mut touched_params: FxHashSet<Value> = FxHashSet::default();

    for lp in loops {
        let h = la.loop_header(lp);
        let params: Vec<Value> = func.dfg.block_params(h).to_vec();
        if params.is_empty() {
            continue;
        }
        let mut entries_raw = Vec::new();
        let mut latches_raw = Vec::new();
        let mut pred_ok = true;
        for pr in cfg.pred_iter(h) {
            if !matches!(
                func.dfg.insts[pr.inst],
                InstructionData::Jump { .. } | InstructionData::Brif { .. }
            ) {
                pred_ok = false;
                break;
            }
            let calls = func.dfg.insts[pr.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            let mut match_edges = calls
                .iter()
                .enumerate()
                .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == h);
            let (Some((edge, _)), None) = (match_edges.next(), match_edges.next()) else {
                pred_ok = false;
                break;
            };
            if la.is_in_loop(pr.block, lp) {
                latches_raw.push((pr.block, pr.inst, edge));
            } else {
                entries_raw.push((pr.block, pr.inst, edge));
            }
        }
        if !pred_ok || entries_raw.is_empty() || latches_raw.is_empty() {
            continue;
        }
        let preheader = dt.idom(h).filter(|&id| !la.is_in_loop(id, lp));

        for (k_idx, &p) in params.iter().enumerate() {
            if touched_params.contains(&p) || func.dfg.resolve_aliases(p) != p {
                continue;
            }
            let ty = func.dfg.value_type(p);
            if !ty.is_int() || ty.is_vector() || (ty.bits() != 32 && ty.bits() != 64) {
                continue;
            }
            let mut entries = Vec::new();
            let mut ok = true;
            for &(pb, pt, edge) in &entries_raw {
                let calls = func.dfg.insts[pt]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let Some(av) = calls[edge]
                    .args(&func.dfg.value_lists)
                    .nth(k_idx)
                    .and_then(|a| a.as_value())
                else {
                    ok = false;
                    break;
                };
                entries.push((pb, pt, edge, func.dfg.resolve_aliases(av)));
            }
            if !ok {
                continue;
            }
            let mut latches = Vec::new();
            let mut step_set: FxHashSet<Inst> = FxHashSet::default();
            for &(pb, pt, edge) in &latches_raw {
                let calls = func.dfg.insts[pt]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let Some(av) = calls[edge]
                    .args(&func.dfg.value_lists)
                    .nth(k_idx)
                    .and_then(|a| a.as_value())
                else {
                    ok = false;
                    break;
                };
                let av = func.dfg.resolve_aliases(av);
                let Some(si) = func.dfg.value_def(av).inst() else {
                    ok = false;
                    break;
                };
                if !is_add_one(func, si, p) {
                    ok = false;
                    break;
                }
                let sres = func.dfg.resolve_aliases(func.dfg.first_result(si));
                // Step result may only feed latch edges into `p`.
                let only_latch = use_insts.get(&sres).is_some_and(|us| {
                    us.iter().all(|&(_, ui)| {
                        latches_raw.iter().any(|&(_, lt, le)| {
                            ui == lt
                                && func.dfg.insts[lt]
                                    .branch_destination(
                                        &func.dfg.jump_tables,
                                        &func.dfg.exception_tables,
                                    )[le]
                                    .args(&func.dfg.value_lists)
                                    .nth(k_idx)
                                    .and_then(|a| a.as_value())
                                    .is_some_and(|x| func.dfg.resolve_aliases(x) == sres)
                        })
                    })
                });
                if !only_latch {
                    ok = false;
                    break;
                }
                step_set.insert(si);
                latches.push((pb, pt, edge, si));
            }
            if !ok {
                continue;
            }
            let Some(uses) = use_insts.get(&p) else {
                continue;
            };
            let mut shift: Option<u32> = None;
            let mut shifts: Vec<Inst> = Vec::new();
            let mut cmps: Vec<(Inst, Value, IntCC)> = Vec::new();
            for &(_, ui) in uses {
                if step_set.contains(&ui) {
                    continue;
                }
                match func.dfg.insts[ui] {
                    InstructionData::Binary {
                        opcode: Opcode::Ishl,
                        args,
                    } if func.dfg.resolve_aliases(args[0]) == p => {
                        let Some(kc) = iconst_of(func, args[1]) else {
                            ok = false;
                            break;
                        };
                        if !(1..=3).contains(&kc) {
                            ok = false;
                            break;
                        }
                        let ku = kc as u32;
                        if shift.is_some_and(|s| s != ku) {
                            ok = false;
                            break;
                        }
                        shift = Some(ku);
                        shifts.push(ui);
                    }
                    InstructionData::IntCompare {
                        opcode: Opcode::Icmp,
                        cond,
                        args,
                    } => {
                        let a0 = func.dfg.resolve_aliases(args[0]);
                        let a1 = func.dfg.resolve_aliases(args[1]);
                        let (lim, p_cc) = if a0 == p && a1 != p {
                            (a1, cond)
                        } else if a1 == p && a0 != p {
                            (a0, cond.swap_args())
                        } else {
                            ok = false;
                            break;
                        };
                        if !matches!(
                            p_cc,
                            IntCC::Equal
                                | IntCC::NotEqual
                                | IntCC::UnsignedLessThan
                                | IntCC::UnsignedLessThanOrEqual
                                | IntCC::UnsignedGreaterThan
                                | IntCC::UnsignedGreaterThanOrEqual
                        ) || !is_loop_invariant(func, la, lp, lim)
                        {
                            ok = false;
                            break;
                        }
                        cmps.push((ui, lim, p_cc));
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            let Some(k) = shift else { continue };
            if !ok || shifts.is_empty() {
                continue;
            }
            let bits = ty.bits();
            if !entries
                .iter()
                .all(|&(_, _, _, av)| bounded_for_shift(func, cfg, av, k, bits, 4))
            {
                continue;
            }
            if !cmps
                .iter()
                .all(|&(_, lim, _)| bounded_for_shift(func, cfg, lim, k, bits, 4))
            {
                continue;
            }
            // Inductive bound: every latch edge must prove `p <_u lim` for some
            // `lim <=_u u_max >> k`, so `p + 1 <=_u u_max >> k` on every trip.
            let all_latches_guarded = latches
                .iter()
                .all(|&(_, pt, _, _)| term_guards_lt(func, pt, h, p, &cmps).is_some());
            if !all_latches_guarded {
                continue;
            }
            let cmps_with_dom = cmps
                .into_iter()
                .map(|(ci, lim, p_cc)| {
                    let dom_ph = preheader.is_some_and(|ph| match func.dfg.value_def(lim) {
                        ValueDef::Result(li, _) => func
                            .layout
                            .inst_block(li)
                            .is_some_and(|lb| lb == ph || dt.dominates(lb, ph, &func.layout)),
                        ValueDef::Param(pb, _) => pb == ph || dt.dominates(pb, ph, &func.layout),
                        _ => false,
                    });
                    (ci, lim, p_cc, dom_ph)
                })
                .collect();
            touched_params.insert(p);
            plans.push(Plan {
                h,
                k_idx,
                p,
                ty,
                shift: k,
                entries,
                latches,
                shifts,
                cmps: cmps_with_dom,
                preheader,
            });
        }
    }

    let mut changed = 0usize;
    let mut lim_cache: FxHashMap<(Block, Value, u32), Value> = FxHashMap::default();
    for plan in plans {
        let scale = 1i64 << plan.shift;
        // 1. Scale entry args.
        for (_, pt, edge, av) in plan.entries {
            let scaled = if let Some(c) = iconst_of(func, av) {
                let mut pos = FuncCursor::new(func).at_inst(pt);
                pos.ins().iconst(plan.ty, c.wrapping_shl(plan.shift))
            } else {
                let mut pos = FuncCursor::new(func).at_inst(pt);
                let kc = pos.ins().iconst(plan.ty, plan.shift as i64);
                pos.ins().ishl(av, kc)
            };
            let (dest, mut args) = {
                let calls = func.dfg.insts[pt]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let old = calls[edge];
                (
                    old.block(&func.dfg.value_lists),
                    old.args(&func.dfg.value_lists).collect::<Vec<BlockArg>>(),
                )
            };
            args[plan.k_idx] = BlockArg::Value(scaled);
            let new_bc = BlockCall::new(dest, args, &mut func.dfg.value_lists);
            let dfg = &mut func.dfg;
            dfg.insts[pt]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[edge] =
                new_bc;
        }
        // 2. Replace each latch's `iadd p, 1` with `iadd p, (1 << k)`.
        let mut done_steps: FxHashSet<Inst> = FxHashSet::default();
        for (_, _, _, si) in plan.latches {
            if !done_steps.insert(si) {
                continue;
            }
            let mut pos = FuncCursor::new(func).at_inst(si);
            let sc = pos.ins().iconst(plan.ty, scale);
            pos.func.replace(si).iadd(plan.p, sc);
        }
        // 3. Remove `ishl p, k` (alias result to `p`).
        let mut done_shifts: FxHashSet<Inst> = FxHashSet::default();
        for si in plan.shifts {
            if !done_shifts.insert(si) {
                continue;
            }
            let r = func.dfg.first_result(si);
            func.dfg.clear_results(si);
            func.dfg.change_to_alias(r, plan.p);
            func.layout.remove_inst(si);
        }
        // 4. Scale `icmp` limits (hoisted to preheader when possible).
        for (ci, lim, _, dom_ph) in plan.cmps {
            let scaled_lim = if let Some(c) = iconst_of(func, lim) {
                let mut pos = FuncCursor::new(func).at_inst(ci);
                pos.ins().iconst(plan.ty, c.wrapping_shl(plan.shift))
            } else if dom_ph && let Some(ph) = plan.preheader {
                if let Some(&cached) = lim_cache.get(&(ph, lim, plan.shift)) {
                    cached
                } else {
                    let pt = func.layout.last_inst(ph).unwrap();
                    let mut pos = FuncCursor::new(func).at_inst(pt);
                    let kc = pos.ins().iconst(plan.ty, plan.shift as i64);
                    let sl = pos.ins().ishl(lim, kc);
                    lim_cache.insert((ph, lim, plan.shift), sl);
                    sl
                }
            } else {
                let mut pos = FuncCursor::new(func).at_inst(ci);
                let kc = pos.ins().iconst(plan.ty, plan.shift as i64);
                pos.ins().ishl(lim, kc)
            };
            let _ = plan.h;
            let raw: FxHashSet<Value> = func
                .dfg
                .inst_values(ci)
                .filter(|&w| func.dfg.resolve_aliases(w) == lim)
                .collect();
            func.dfg
                .map_inst_values(ci, |w| if raw.contains(&w) { scaled_lim } else { w });
        }
        changed += 1;
    }
    changed
}

/// Strength-reduce loop parameters derived from a constant-step counter `i`
/// (`PLIRON_IVSTEP_DERIVED`, default on since 2026-12-26; `=0` off):
///
/// - Rule A (shift-derived): `j: Ti` initialized to `i0 << k` and stepped on
///   every backedge as `ishl(i + c, k)` becomes `j + (c << k)` (mod `2^W`),
///   when the `ishl` has no other uses.
/// - Rule B (narrowed-offset lockstep): `j: Tj` (`Tj.bits() < Ti.bits()`)
///   initialized to `ireduce.Tj(i0) + B` and stepped on every backedge as
///   `ireduce.Tj(i) + B + c` (or `ireduce.Tj(i + c) + B`) with `c` matching
///   `i`'s step on that latch becomes `j + c` (mod `2^Tj.bits()`), replacing
///   the backedge def in place even when bounds checks or cold exits read it.
///
/// Any counter `i` whose only remaining uses after rewriting are its own
/// constant-step backedge `iadd(i, c)` updates is removed along with the dead
/// intermediate `ireduce`/`iadd`/`ishl` instructions.
pub fn run_derived(func: &mut Function, an: &mut Analysis) -> usize {
    fn mask_for_bits(bits: u32) -> u64 {
        umax_for_bits(bits)
    }

    /// Match `iadd(i, c)` or `iadd(c, i)` (resolved) returning `(inst, c)`.
    fn step_add_of(func: &Function, v: Value, base: Value) -> Option<(Inst, i64)> {
        let rv = func.dfg.resolve_aliases(v);
        let di = func.dfg.value_def(rv).inst()?;
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[di]
        else {
            return None;
        };
        let a0 = func.dfg.resolve_aliases(args[0]);
        let a1 = func.dfg.resolve_aliases(args[1]);
        if a0 == base {
            Some((di, iconst_of(func, a1)?))
        } else if a1 == base {
            Some((di, iconst_of(func, a0)?))
        } else {
            None
        }
    }

    /// Match `ishl(x, k)` returning `(inst, x, k)` for `1 <= k < bits`.
    fn shl_of(func: &Function, v: Value, bits: u32) -> Option<(Inst, Value, u32)> {
        let rv = func.dfg.resolve_aliases(v);
        let di = func.dfg.value_def(rv).inst()?;
        let InstructionData::Binary {
            opcode: Opcode::Ishl,
            args,
        } = func.dfg.insts[di]
        else {
            return None;
        };
        let k = iconst_of(func, args[1])?;
        if k <= 0 || k as u32 >= bits {
            return None;
        }
        Some((di, func.dfg.resolve_aliases(args[0]), k as u32))
    }

    /// Match `ireduce.tj(base) + opt_inv_b + off` (mod `2^tj.bits()`).
    fn narrow_lin(
        func: &Function,
        la: &cranelift_codegen::loop_analysis::LoopAnalysis,
        lp: Loop,
        v: Value,
        base: Value,
        tj: types::Type,
        depth: u8,
    ) -> Option<(Option<Value>, i64)> {
        if depth == 0 {
            return None;
        }
        let rv = func.dfg.resolve_aliases(v);
        let di = func.dfg.value_def(rv).inst()?;
        match func.dfg.insts[di] {
            InstructionData::Unary {
                opcode: Opcode::Ireduce,
                arg,
            } => {
                let ra = func.dfg.resolve_aliases(arg);
                if ra == base {
                    return Some((None, 0));
                }
                if let Some((_, c)) = step_add_of(func, ra, base) {
                    return Some((None, c));
                }
                None
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let a0 = func.dfg.resolve_aliases(args[0]);
                let a1 = func.dfg.resolve_aliases(args[1]);
                if let Some(c) = iconst_of(func, a1) {
                    let (b, o) = narrow_lin(func, la, lp, a0, base, tj, depth - 1)?;
                    return Some((b, o.wrapping_add(c)));
                }
                if let Some(c) = iconst_of(func, a0) {
                    let (b, o) = narrow_lin(func, la, lp, a1, base, tj, depth - 1)?;
                    return Some((b, o.wrapping_add(c)));
                }
                if is_loop_invariant(func, la, lp, a1) {
                    if let Some((None, o)) = narrow_lin(func, la, lp, a0, base, tj, depth - 1) {
                        return Some((Some(a1), o));
                    }
                }
                if is_loop_invariant(func, la, lp, a0) {
                    if let Some((None, o)) = narrow_lin(func, la, lp, a1, base, tj, depth - 1) {
                        return Some((Some(a0), o));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Check that an entry pair `(arg_i, arg_j)` satisfies
    /// `arg_j == ireduce.tj(arg_i) + base` (mod `2^tj.bits()`).
    fn entry_matches_narrow(
        func: &Function,
        la: &cranelift_codegen::loop_analysis::LoopAnalysis,
        lp: Loop,
        arg_i: Value,
        arg_j: Value,
        base: Option<Value>,
        tj: types::Type,
    ) -> bool {
        let mask = mask_for_bits(tj.bits());
        let ri = func.dfg.resolve_aliases(arg_i);
        let rj = func.dfg.resolve_aliases(arg_j);
        if let Some(ci) = iconst_of(func, ri) {
            let ci_m = (ci as u64) & mask;
            match base {
                None => return iconst_of(func, rj).is_some_and(|cj| ((cj as u64) & mask) == ci_m),
                Some(b) => {
                    if ci_m == 0 && rj == b {
                        return true;
                    }
                    if let Some((_, o)) = step_add_of(func, rj, b) {
                        return ((o as u64) & mask) == ci_m;
                    }
                    if let Some(cb) = iconst_of(func, b) {
                        if let Some(cj) = iconst_of(func, rj) {
                            return ((cj as u64) & mask) == (ci_m.wrapping_add(cb as u64) & mask);
                        }
                    }
                    return false;
                }
            }
        }
        narrow_lin(func, la, lp, rj, ri, tj, 4) == Some((base, 0))
    }

    fn edge_arg(func: &Function, pt: Inst, edge: usize, slot: usize) -> Option<Value> {
        let calls = func.dfg.insts[pt]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        calls
            .get(edge)?
            .args(&func.dfg.value_lists)
            .nth(slot)?
            .as_value()
            .map(|v| func.dfg.resolve_aliases(v))
    }

    struct ShiftPlan {
        h: Block,
        kj: usize,
        j: Value,
        ty: types::Type,
        /// `(pred_term, edge, old_val, step_shl)`
        latches: Vec<(Inst, usize, Value, i64)>,
    }
    struct NarrowPlan {
        j: Value,
        ty: types::Type,
        /// `(def_inst, off)` unique inside the loop.
        defs: Vec<(Inst, i64)>,
    }

    let mut shift_plans: Vec<ShiftPlan> = Vec::new();
    let mut narrow_plans: Vec<NarrowPlan> = Vec::new();
    let mut touched_headers: FxHashSet<Block> = FxHashSet::default();
    let mut dead_roots: Vec<(Block, usize, Value, Vec<Inst>)> = Vec::new();

    {
        let mut use_counts: FxHashMap<Value, usize> = FxHashMap::default();
        for b in func.layout.blocks() {
            for inst in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(inst) {
                    *use_counts
                        .entry(func.dfg.resolve_aliases(v))
                        .or_default() += 1;
                }
            }
        }

        let CfgDtLa { cfg, la, .. } = an.cfg_dt_la(func);
        let loops: Vec<Loop> = la.loops().collect();
        if loops.is_empty() {
            return 0;
        }

        for lp in loops {
            let h = la.loop_header(lp);
            let params: Vec<Value> = func.dfg.block_params(h).to_vec();
            if params.len() < 2 {
                continue;
            }
            let mut entries = Vec::new();
            let mut latches = Vec::new();
            let mut pred_ok = true;
            for pr in cfg.pred_iter(h) {
                if !matches!(
                    func.dfg.insts[pr.inst],
                    InstructionData::Jump { .. } | InstructionData::Brif { .. }
                ) {
                    pred_ok = false;
                    break;
                }
                let calls = func.dfg.insts[pr.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let mut m = calls
                    .iter()
                    .enumerate()
                    .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == h);
                let (Some((edge, _)), None) = (m.next(), m.next()) else {
                    pred_ok = false;
                    break;
                };
                if la.is_in_loop(pr.block, lp) {
                    latches.push((pr.block, pr.inst, edge));
                } else {
                    entries.push((pr.block, pr.inst, edge));
                }
            }
            if !pred_ok || entries.is_empty() || latches.is_empty() {
                continue;
            }

            let mut rewritten_j: FxHashSet<usize> = FxHashSet::default();
            let mut used_as_base: FxHashSet<usize> = FxHashSet::default();
            let mut planned_narrow_insts: FxHashSet<Inst> = FxHashSet::default();

            for (ki, &i) in params.iter().enumerate() {
                if rewritten_j.contains(&ki) {
                    continue;
                }
                let ti = func.dfg.value_type(i);
                if !ti.is_int() || ti.bits() > 64 {
                    continue;
                }
                let mut steps: Vec<(Inst, i64)> = Vec::with_capacity(latches.len());
                let mut ok_base = true;
                for &(_, pt, edge) in &latches {
                    let Some(av) = edge_arg(func, pt, edge, ki) else {
                        ok_base = false;
                        break;
                    };
                    let Some((si, c)) = step_add_of(func, av, i) else {
                        ok_base = false;
                        break;
                    };
                    if c == 0 {
                        ok_base = false;
                        break;
                    }
                    steps.push((si, c));
                }
                if !ok_base {
                    continue;
                }

                for (kj, &j) in params.iter().enumerate() {
                    if kj == ki || rewritten_j.contains(&kj) || used_as_base.contains(&kj) {
                        continue;
                    }
                    let tj = func.dfg.value_type(j);
                    if !tj.is_int() || tj.bits() > 64 {
                        continue;
                    }

                    // Rule A: shift-derived param `j == i << k` (same width).
                    if tj == ti {
                        let mask = mask_for_bits(ti.bits());
                        let mut shift_k: Option<u32> = None;
                        let mut latch_shls: Vec<(Inst, usize, Value, i64)> =
                            Vec::with_capacity(latches.len());
                        let mut ok_a = true;
                        let mut shl_slot_uses: FxHashMap<Value, usize> = FxHashMap::default();
                        for (l_idx, &(_, pt, edge)) in latches.iter().enumerate() {
                            let Some(ai) = edge_arg(func, pt, edge, ki) else {
                                ok_a = false;
                                break;
                            };
                            let Some(aj) = edge_arg(func, pt, edge, kj) else {
                                ok_a = false;
                                break;
                            };
                            let Some((_, src, k)) = shl_of(func, aj, ti.bits()) else {
                                ok_a = false;
                                break;
                            };
                            if src != ai {
                                ok_a = false;
                                break;
                            }
                            if let Some(prev_k) = shift_k {
                                if prev_k != k {
                                    ok_a = false;
                                    break;
                                }
                            } else {
                                shift_k = Some(k);
                            }
                            *shl_slot_uses.entry(aj).or_default() += 1;
                            latch_shls.push((pt, edge, aj, steps[l_idx].1.wrapping_shl(k)));
                        }
                        let Some(k) = (if ok_a { shift_k } else { None }) else {
                            continue;
                        };
                        // Ensure every `ishl` dies when rewritten (no extra insts).
                        let all_dead = shl_slot_uses
                            .iter()
                            .all(|(v, &n)| use_counts.get(v).copied().unwrap_or(0) == n);
                        if !all_dead {
                            continue;
                        }
                        let entries_ok = entries.iter().all(|&(_, pt, edge)| {
                            let (Some(ai), Some(aj)) =
                                (edge_arg(func, pt, edge, ki), edge_arg(func, pt, edge, kj))
                            else {
                                return false;
                            };
                            if let Some((_, src, ek)) = shl_of(func, aj, ti.bits()) {
                                if src == ai && ek == k {
                                    return true;
                                }
                            }
                            if let (Some(ci), Some(cj)) = (iconst_of(func, ai), iconst_of(func, aj))
                            {
                                return ((cj as u64) & mask) == ((ci.wrapping_shl(k) as u64) & mask);
                            }
                            false
                        });
                        if entries_ok {
                            rewritten_j.insert(kj);
                            used_as_base.insert(ki);
                            touched_headers.insert(h);
                            shift_plans.push(ShiftPlan {
                                h,
                                kj,
                                j,
                                ty: tj,
                                latches: latch_shls,
                            });
                            continue;
                        }
                    }

                    // Rule B: narrowed-offset lockstep `j == ireduce.tj(i) + B`.
                    if tj.bits() < ti.bits() {
                        let mask_j = mask_for_bits(tj.bits());
                        let mut base: Option<Option<Value>> = None;
                        let mut defs: Vec<(Inst, i64)> = Vec::new();
                        let mut seen_def: FxHashSet<Inst> = FxHashSet::default();
                        let mut ok_b = true;
                        for (l_idx, &(_, pt, edge)) in latches.iter().enumerate() {
                            let Some(aj) = edge_arg(func, pt, edge, kj) else {
                                ok_b = false;
                                break;
                            };
                            let Some(di) = func.dfg.value_def(aj).inst() else {
                                ok_b = false;
                                break;
                            };
                            if func
                                .layout
                                .inst_block(di)
                                .is_none_or(|db| !la.is_in_loop(db, lp))
                                || planned_narrow_insts.contains(&di)
                            {
                                ok_b = false;
                                break;
                            }
                            let Some((b, off)) = narrow_lin(func, la, lp, aj, i, tj, 4) else {
                                ok_b = false;
                                break;
                            };
                            if ((off as u64) & mask_j) != ((steps[l_idx].1 as u64) & mask_j) {
                                ok_b = false;
                                break;
                            }
                            if let Some(prev_b) = base {
                                if prev_b != b {
                                    ok_b = false;
                                    break;
                                }
                            } else {
                                base = Some(b);
                            }
                            if seen_def.insert(di) {
                                defs.push((di, off));
                            }
                        }
                        let Some(base_val) = (if ok_b && !defs.is_empty() { base } else { None })
                        else {
                            continue;
                        };
                        let entries_ok = entries.iter().all(|&(_, pt, edge)| {
                            let (Some(ai), Some(aj)) =
                                (edge_arg(func, pt, edge, ki), edge_arg(func, pt, edge, kj))
                            else {
                                return false;
                            };
                            entry_matches_narrow(func, la, lp, ai, aj, base_val, tj)
                        });
                        if entries_ok {
                            for &(di, _) in &defs {
                                planned_narrow_insts.insert(di);
                            }
                            rewritten_j.insert(kj);
                            used_as_base.insert(ki);
                            touched_headers.insert(h);
                            narrow_plans.push(NarrowPlan { j, ty: tj, defs });
                        }
                    }
                }
            }
        }
    }

    if shift_plans.is_empty() && narrow_plans.is_empty() {
        return 0;
    }

    let mut changed = 0usize;
    let mut maybe_dead_insts: FxHashSet<Inst> = FxHashSet::default();

    for plan in shift_plans {
        for (pt, edge, old_v, step_shl) in plan.latches {
            let next_v = {
                let mut pos = FuncCursor::new(func).at_inst(pt);
                let sc = pos.ins().iconst(plan.ty, step_shl);
                pos.ins().iadd(plan.j, sc)
            };
            let (dest, mut args) = {
                let calls = func.dfg.insts[pt]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let old = calls[edge];
                (
                    old.block(&func.dfg.value_lists),
                    old.args(&func.dfg.value_lists).collect::<Vec<BlockArg>>(),
                )
            };
            debug_assert_eq!(dest, plan.h);
            args[plan.kj] = BlockArg::Value(next_v);
            let new_bc = BlockCall::new(dest, args, &mut func.dfg.value_lists);
            let dfg = &mut func.dfg;
            dfg.insts[pt]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[edge] =
                new_bc;
            if let Some(oi) = func.dfg.value_def(old_v).inst() {
                maybe_dead_insts.insert(oi);
            }
        }
        changed += 1;
    }

    for plan in narrow_plans {
        let mask = mask_for_bits(plan.ty.bits());
        for (di, off) in plan.defs {
            let old_args: Vec<Value> = func.dfg.inst_args(di).to_vec();
            for oa in old_args {
                if let Some(oi) = func.dfg.value_def(func.dfg.resolve_aliases(oa)).inst() {
                    maybe_dead_insts.insert(oi);
                }
            }
            if ((off as u64) & mask) == 0 {
                let r = func.dfg.first_result(di);
                func.dfg.clear_results(di);
                func.dfg.change_to_alias(r, plan.j);
                func.layout.remove_inst(di);
            } else {
                let mut pos = FuncCursor::new(func).at_inst(di);
                let sc = pos.ins().iconst(plan.ty, off);
                pos.func.replace(di).iadd(plan.j, sc);
            }
        }
        changed += 1;
    }

    // Remove dead pure chains fed by the rewritten ops.
    let mut use_counts: FxHashMap<Value, usize> = FxHashMap::default();
    let recount = |func: &Function, counts: &mut FxHashMap<Value, usize>| {
        counts.clear();
        for b in func.layout.blocks() {
            for inst in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(inst) {
                    *counts.entry(func.dfg.resolve_aliases(v)).or_default() += 1;
                }
            }
        }
    };
    for _ in 0..4 {
        recount(func, &mut use_counts);
        let mut removed = 0usize;
        let candidates: Vec<Inst> = maybe_dead_insts.iter().copied().collect();
        for di in candidates {
            if func.layout.inst_block(di).is_none() {
                maybe_dead_insts.remove(&di);
                continue;
            }
            let op = func.dfg.insts[di].opcode();
            if !matches!(op, Opcode::Iadd | Opcode::Ishl | Opcode::Ireduce | Opcode::Iconst) {
                maybe_dead_insts.remove(&di);
                continue;
            }
            let dead = func
                .dfg
                .inst_results(di)
                .iter()
                .all(|&r| use_counts.get(&r).copied().unwrap_or(0) == 0);
            if dead {
                for &oa in func.dfg.inst_args(di) {
                    if let Some(oi) = func.dfg.value_def(func.dfg.resolve_aliases(oa)).inst() {
                        maybe_dead_insts.insert(oi);
                    }
                }
                func.dfg.clear_results(di);
                func.layout.remove_inst(di);
                maybe_dead_insts.remove(&di);
                removed += 1;
            }
        }
        if removed == 0 {
            break;
        }
    }

    // Drop header counter params whose only remaining uses are their own
    // constant-step backedge `iadd(i, c)` updates.
    recount(func, &mut use_counts);
    {
        let CfgDtLa { cfg, la, .. } = an.cfg_dt_la(func);
        for &h in &touched_headers {
            let Some(lp) = la.is_loop_header(h) else {
                continue;
            };
            let params: Vec<Value> = func.dfg.block_params(h).to_vec();
            let mut latches = Vec::new();
            let mut ok = true;
            for pr in cfg.pred_iter(h) {
                if !matches!(
                    func.dfg.insts[pr.inst],
                    InstructionData::Jump { .. } | InstructionData::Brif { .. }
                ) {
                    ok = false;
                    break;
                }
                let calls = func.dfg.insts[pr.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                let mut m = calls
                    .iter()
                    .enumerate()
                    .filter(|(_, bc)| bc.block(&func.dfg.value_lists) == h);
                let (Some((edge, _)), None) = (m.next(), m.next()) else {
                    ok = false;
                    break;
                };
                if la.is_in_loop(pr.block, lp) {
                    latches.push((pr.inst, edge));
                }
            }
            if !ok || latches.is_empty() {
                continue;
            }
            for (ki, &p) in params.iter().enumerate() {
                let mut step_insts: Vec<Inst> = Vec::new();
                let mut step_slot_uses: FxHashMap<Value, usize> = FxHashMap::default();
                let mut p_in_steps = 0usize;
                let mut only_cycle = true;
                for &(pt, edge) in &latches {
                    let Some(av) = edge_arg(func, pt, edge, ki) else {
                        only_cycle = false;
                        break;
                    };
                    let Some((si, _)) = step_add_of(func, av, p) else {
                        only_cycle = false;
                        break;
                    };
                    if !step_insts.contains(&si) {
                        step_insts.push(si);
                        p_in_steps += 1;
                    }
                    *step_slot_uses.entry(av).or_default() += 1;
                }
                if !only_cycle {
                    continue;
                }
                if use_counts.get(&p).copied().unwrap_or(0) != p_in_steps {
                    continue;
                }
                let steps_dead = step_slot_uses
                    .iter()
                    .all(|(v, &n)| use_counts.get(v).copied().unwrap_or(0) == n);
                if steps_dead {
                    dead_roots.push((h, ki, p, step_insts));
                }
            }
        }
    }

    if !dead_roots.is_empty() {
        dead_roots.sort_by(|a, b| b.1.cmp(&a.1));
        let mut by_header: FxHashMap<Block, Vec<(usize, Value, Vec<Inst>)>> = FxHashMap::default();
        for (h, ki, p, sis) in dead_roots {
            by_header.entry(h).or_default().push((ki, p, sis));
        }
        // Collect all predecessor terminators once per touched header.
        let mut preds_of: FxHashMap<Block, Vec<(Inst, usize)>> = FxHashMap::default();
        for b in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(b) else {
                continue;
            };
            if !matches!(
                func.dfg.insts[t],
                InstructionData::Jump { .. } | InstructionData::Brif { .. }
            ) {
                continue;
            }
            for (edge, bc) in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                let dst = bc.block(&func.dfg.value_lists);
                if by_header.contains_key(&dst) {
                    preds_of.entry(dst).or_default().push((t, edge));
                }
            }
        }
        for (h, items) in by_header {
            // `items` is already sorted descending by param index `ki`.
            if let Some(preds) = preds_of.get(&h) {
                for &(pt, edge) in preds {
                    let (dest, mut args) = {
                        let calls = func.dfg.insts[pt]
                            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                        let old = calls[edge];
                        (
                            old.block(&func.dfg.value_lists),
                            old.args(&func.dfg.value_lists).collect::<Vec<BlockArg>>(),
                        )
                    };
                    for &(ki, _, _) in &items {
                        args.remove(ki);
                    }
                    let new_bc = BlockCall::new(dest, args, &mut func.dfg.value_lists);
                    let dfg = &mut func.dfg;
                    dfg.insts[pt].branch_destination_mut(
                        &mut dfg.jump_tables,
                        &mut dfg.exception_tables,
                    )[edge] = new_bc;
                }
            }
            for (_, p, sis) in items {
                for si in sis {
                    if func.layout.inst_block(si).is_some() {
                        func.dfg.clear_results(si);
                        func.layout.remove_inst(si);
                    }
                }
                func.dfg.remove_block_param(p);
            }
        }
    }

    changed
}
