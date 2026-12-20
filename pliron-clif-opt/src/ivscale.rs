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
