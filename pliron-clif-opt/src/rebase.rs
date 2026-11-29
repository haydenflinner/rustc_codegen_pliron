//! Constant-offset rebase through a dominating increment
//! (`PLIRON_REBASE`, opt-in).
//!
//! ```text
//! w = iadd p, J      x = iadd p, K        →      w = iadd p, J
//! (dominates x)                                 x = iadd w, K - J
//! ```
//!
//! `x` still computes `p + K` — ring arithmetic needs no nowrap — but
//! `p`'s post-increment uses all funnel through `w`. That is the shape
//! aarch64 post-index addressing (`PLIRON_POSTIDX`) needs: the UTF-8
//! scan's `uload8 p; p' = p + 1` fuses only when `p` is dead after the
//! load, and the decode arm's `p + 2` kept `p` live until it was
//! rewritten as `p' + 1`.
//!
//! A rewrite never invalidates another candidate: `x` still means
//! `p + K` after its args change, so the def table built from the
//! original function stays semantically exact. Scoped to `i64` values
//! that feed a scalar load/store base — the only consumers the fusion
//! cares about.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use cranelift_codegen::loop_analysis::Loop;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::pipeline::{Analysis, CfgDtLa};

/// Cap on the `iadd`/`isub` defs of one pointer that a use walks;
/// beyond it the base is left alone (a linear scan stays linear).
const MAX_DEFS: usize = 64;

/// `(base, signed K)` for `iadd base, K` / `isub base, K` (signed so
/// `isub` records `-K`); `isub K, base` and all-const forms do not
/// match. The const operand must materialize as `iconst`.
fn const_add(func: &Function, inst: Inst) -> Option<(Value, i64)> {
    let (args, is_sub) = match func.dfg.insts[inst] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } => (args, false),
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args,
        } => (args, true),
        _ => return None,
    };
    let konst = |a: Value| -> Option<i64> {
        match func.dfg.insts[func.dfg.value_def(func.dfg.resolve_aliases(a)).inst()?] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    };
    let (base, k) = match (konst(args[0]), konst(args[1])) {
        (None, Some(k)) => (args[0], k),
        (Some(k), None) if !is_sub => (args[1], k),
        _ => return None,
    };
    Some((base, if is_sub { -k } else { k }))
}

pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    let CfgDtLa { dt, .. } = an.cfg_dt_la(func);
    // `iadd p, J`/`isub p, J` defs per base `p` (as `p + Js`), and the
    // values that feed a scalar memory base — the only ones worth
    // rebasing.
    let mut defs: FxHashMap<Value, Vec<(Inst, Value, i64)>> = FxHashMap::default();
    let mut mem_bases: FxHashSet<Value> = FxHashSet::default();
    let i64_out = |func: &Function, i: Inst| {
        func.dfg
            .inst_results(i)
            .first()
            .is_some_and(|&r| func.dfg.value_type(r) == types::I64)
    };
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            match func.dfg.insts[i] {
                InstructionData::LoadNoOffset { arg, .. }
                | InstructionData::Load { arg, .. } => {
                    mem_bases.insert(func.dfg.resolve_aliases(arg));
                }
                InstructionData::StoreNoOffset { args, .. }
                | InstructionData::Store { args, .. } => {
                    mem_bases.insert(func.dfg.resolve_aliases(args[1]));
                }
                _ => {}
            }
            if i64_out(func, i)
                && let Some((base, js)) = const_add(func, i)
            {
                defs.entry(func.dfg.resolve_aliases(base))
                    .or_default()
                    .push((i, func.dfg.inst_results(i)[0], js));
            }
        }
    }
    // For every `x = iadd/isub p, K` on a memory base, the nearest
    // dominating `w = p + Js` (defs of `p` dominating `x` are totally
    // ordered — the deepest one wins).
    let mut edits: Vec<(Inst, Value, i64)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if !i64_out(func, i) {
                continue;
            }
            let Some((base, ku)) = const_add(func, i) else {
                continue;
            };
            let base = func.dfg.resolve_aliases(base);
            if !mem_bases.contains(&base) {
                continue;
            }
            let Some(cands) = defs.get(&base) else { continue };
            let mut best: Option<(Inst, Value, i64)> = None;
            for &(w, wv, js) in cands.iter().take(MAX_DEFS) {
                if w == i || !dt.dominates(w, i, &func.layout) {
                    continue;
                }
                if best.is_none_or(|(b, _, _)| dt.dominates(b, w, &func.layout)) {
                    best = Some((w, wv, js));
                }
            }
            let Some((_, w, js)) = best else { continue };
            // `x = p + Ku`; `p = w - Js` → `x = w + (Ku - Js)`.
            edits.push((i, w, ku.wrapping_sub(js)));
        }
    }
    let n = edits.len();
    for (i, w, c) in edits {
        if c == 0 {
            let x = func.dfg.inst_results(i)[0];
            func.layout.remove_inst(i);
            func.dfg.detach_inst_results(i);
            func.dfg.change_to_alias(x, w);
            continue;
        }
        let mut pos = FuncCursor::new(func).at_inst(i);
        let k = pos.ins().iconst(types::I64, c);
        pos.func.dfg.insts[i] = InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [w, k],
        };
    }
    if n > 0 {
        an.invalidate(func);
    }
    n
}

/// Access width in bytes of a plain `Load`/`Store`-format inst, for the
/// amode encodability window (`Opcode::Load`/`Store` width is the value
/// type's; the narrow and extended opcodes carry their own).
fn mem_access_bytes(func: &Function, inst: Inst) -> Option<u32> {
    let (op, ty) = match func.dfg.insts[inst] {
        InstructionData::Load { opcode, .. } => {
            (opcode, func.dfg.value_type(func.dfg.first_result(inst)))
        }
        InstructionData::Store { opcode, args, .. } => {
            (opcode, func.dfg.value_type(func.dfg.resolve_aliases(args[0])))
        }
        _ => return None,
    };
    let w = match op {
        Opcode::Load | Opcode::Store => ty.bytes(),
        Opcode::Uload8 | Opcode::Sload8 | Opcode::Istore8 => 1,
        Opcode::Uload16 | Opcode::Sload16 | Opcode::Istore16 => 2,
        Opcode::Uload32 | Opcode::Sload32 | Opcode::Istore32 => 4,
        Opcode::Uload8x8 | Opcode::Sload8x8 | Opcode::Uload16x4 | Opcode::Sload16x4
        | Opcode::Uload32x2 | Opcode::Sload32x2 => 8,
        _ => return None,
    };
    Some(w)
}

/// Memory-operand rebase onto a loop's recurrence step
/// (`memrebase` step).
///
/// A rotated loop's bottom access often reads through the *pre-update*
/// cursor with the step already computed:
///
/// ```text
/// h(p):   ...
///         w = iadd p, 1        ; the recurrence step
///         brif (w != end), out, more
/// more:   x = uload8 p+1       ; the only post-def use of p
///         jump h(w)
/// ```
///
/// `w = p + 1` exactly (ring arithmetic, no nowrap needed), so the load
/// is `uload8 w+0` — the same address. After the rewrite `p` dies at
/// the step and the back-edge copy coalesces; before it, the load kept
/// `p` live past the step and the allocator had to bridge the back edge
/// (`compress_inner`'s `mov x5, x8`, 59.5k executions per run — see
/// `target/bc-report.md`).
///
/// The rewrite is scoped to the recurrence shape: `w` must be the value
/// a back edge passes to the header param `p` — then `w` is live to the
/// edge anyway, so the access's new base never extends a live range,
/// and the access is not a zero-offset one, which is aarch64
/// post-index's shape (`[p]` stepped in the load itself is strictly
/// better than any rebase). The adjusted offset `c - J` must still
/// encode (`Target::amode_offset_fits`). Uses outside the loop cannot
/// be dominated by the in-loop step, so no scoping check is needed.
/// Skipped on wasm32: the memarg offset is an unsigned non-wrapping
/// addend, the ring algebra does not hold, and there is no register
/// allocator whose copy this would remove.
pub fn run_mem(func: &mut Function, an: &mut Analysis, target: crate::target::Target) -> usize {
    run_mem_opts(func, an, target, true)
}

/// `cmp` gates the equality-test rewrite independently of the memory
/// one; the pipeline passes `PLIRON_MEMREBASE_CMP` (see below).
pub fn run_mem_opts(
    func: &mut Function,
    an: &mut Analysis,
    target: crate::target::Target,
    cmp: bool,
) -> usize {
    if !target.has_regalloc() {
        return 0;
    }
    let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
    // Recurrence steps: `w = iadd/isub p, J` passed as a back edge's
    // argument for the loop-header param `p`; the loop travels with each
    // step for the compare rewrite's invariance check.
    let mut steps: FxHashMap<Value, Vec<(Inst, Value, i64, Loop)>> = FxHashMap::default();
    for lp in la.loops() {
        let h = la.loop_header(lp);
        let params: Vec<Value> = func.dfg.block_params(h).to_vec();
        if params.is_empty() {
            continue;
        }
        for pred in cfg.pred_iter(h) {
            if !la.is_in_loop(pred.block, lp) {
                continue;
            }
            let t = pred.inst;
            if !matches!(func.dfg.insts[t].opcode(), Opcode::Jump | Opcode::Brif) {
                continue;
            }
            for pi in 0..params.len() {
                let p = func.dfg.resolve_aliases(params[pi]);
                if !func.dfg.value_type(p).is_int() {
                    continue;
                }
                for bc in func
                    .dfg
                    .insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != h {
                        continue;
                    }
                    let Some(a) = bc
                        .args(&func.dfg.value_lists)
                        .nth(pi)
                        .and_then(|x| x.as_value())
                    else {
                        continue;
                    };
                    let a = func.dfg.resolve_aliases(a);
                    if a == p {
                        continue;
                    }
                    let cranelift_codegen::ir::ValueDef::Result(di, _) = func.dfg.value_def(a)
                    else {
                        continue;
                    };
                    let Some((base, j)) = const_add(func, di) else {
                        continue;
                    };
                    if func.dfg.resolve_aliases(base) != p || j == 0 {
                        continue;
                    }
                    let wv = func.dfg.inst_results(di)[0];
                    let e = steps.entry(p).or_default();
                    if !e.iter().any(|&(_, w, _, _)| w == wv) {
                        e.push((di, wv, j, lp));
                    }
                }
            }
        }
    }
    if steps.is_empty() {
        return 0;
    }
    // Rewrite every memory access on `p` with a non-zero offset that a
    // step def dominates. Zero-offset accesses are left for post-index.
    let mut edits: Vec<(Inst, Value, i32, bool)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let (addr, off) = match func.dfg.insts[i] {
                InstructionData::Load { arg, offset, .. } => (arg, i32::from(offset)),
                InstructionData::Store { args, offset, .. } => (args[1], i32::from(offset)),
                _ => continue,
            };
            if off == 0 {
                continue;
            }
            let Some(width) = mem_access_bytes(func, i) else {
                continue;
            };
            let base = func.dfg.resolve_aliases(addr);
            let Some(cands) = steps.get(&base) else { continue };
            let mut best: Option<(Inst, Value, i64)> = None;
            for &(w, wv, js, _) in cands.iter().take(MAX_DEFS) {
                if !dt.dominates(w, i, &func.layout) {
                    continue;
                }
                if best.is_none_or(|(b, _, _)| dt.dominates(b, w, &func.layout)) {
                    best = Some((w, wv, js));
                }
            }
            let Some((_, wv, js)) = best else { continue };
            let c2 = i64::from(off).wrapping_sub(js);
            if !target.amode_offset_fits(width, c2) {
                continue;
            }
            let Ok(c2) = i32::try_from(c2) else { continue };
            edits.push((i, wv, c2, matches!(func.dfg.insts[i], InstructionData::Store { .. })));
        }
    }
    let n = edits.len();
    for (i, wv, c2, is_store) in edits {
        let off = cranelift_codegen::ir::immediates::Offset32::from(c2);
        match &mut func.dfg.insts[i] {
            InstructionData::Load { arg, offset, .. } if !is_store => {
                *arg = wv;
                *offset = off;
            }
            InstructionData::Store { args, offset, .. } if is_store => {
                args[1] = wv;
                *offset = off;
            }
            _ => unreachable!(),
        }
    }
    // Equality tests on the pre-update param re-base the same way, and
    // exactly: `w = p + J` in the ring means `p == x` iff `w == x + J`,
    // no nowrap needed — but only equality is a bijection, so ordered
    // compares never move. This is the counted-loop shape
    // `sub w, p, 1; icmp ne p, 2` — the compare reads the pre-update
    // counter and keeps it alive past the step, the same copy force as
    // the memory shape — rewritten to `icmp ne w, 1`. `x` may be any
    // loop-invariant: the offset `x + J` is computed once ahead of the
    // loop (constants fold to a constant). ivcmp does the inverse move
    // for exit tests on a plain sum, but it requires the sum's only
    // non-address use to be the compare — a recurrence step always has
    // the back edge — so the two never fight, and this step runs after
    // it regardless.
    let iconst_of = |func: &Function, v: Value| -> Option<i64> {
        match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
            ValueDef::Result(d, _) => match func.dfg.insts[d] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(imm.bits()),
                _ => None,
            },
            _ => None,
        }
    };
    let def_block = |func: &Function, v: Value| match func.dfg.value_def(func.dfg.resolve_aliases(v))
    {
        ValueDef::Result(d, _) => func.layout.inst_block(d),
        ValueDef::Param(b, _) => Some(b),
        ValueDef::Union(_, _) => None,
    };
    // (icmp inst, new base value, other operand, step constant, loop,
    //  whether the param was args[0]).
    let mut cmp_edits: Vec<(Inst, Value, Value, i64, Loop, bool)> = Vec::new();
    for b in func.layout.blocks() {
        if !cmp {
            break;
        }
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
                continue;
            };
            if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
                continue;
            }
            for (s, x, first) in [(args[0], args[1], true), (args[1], args[0], false)] {
                let s = func.dfg.resolve_aliases(s);
                let Some(cands) = steps.get(&s) else { continue };
                let ty = func.dfg.value_type(s);
                if !ty.is_int() || ty.bits() > 64 {
                    continue;
                }
                let mut best: Option<(Inst, Value, i64, Loop)> = None;
                for &(w, wv, js, lp) in cands.iter().take(MAX_DEFS) {
                    if !dt.dominates(w, i, &func.layout) {
                        continue;
                    }
                    if best.is_none_or(|(bw, _, _, _)| dt.dominates(bw, w, &func.layout)) {
                        best = Some((w, wv, js, lp));
                    }
                }
                let Some((_, wv, js, lp)) = best else { continue };
                // The other operand must be loop-invariant so `x + J`
                // hoists out of the loop; a per-iteration add would
                // cost exactly what the copy did.
                let x = func.dfg.resolve_aliases(x);
                let inv = iconst_of(func, x).is_some()
                    || def_block(func, x).is_some_and(|db| !la.is_in_loop(db, lp));
                if !inv {
                    continue;
                }
                // A zero test is `cbz`/`cbnz` — the branch *is* the
                // compare, no `cmp` at all — and `J != 0` means the
                // rebased test never is one. Moving off it trades the
                // copy for a `cmp` in the same loop, a wash at best.
                if iconst_of(func, x) == Some(0) {
                    continue;
                }
                cmp_edits.push((i, wv, x, js, lp, first));
                break;
            }
        }
    }
    // Hoisted `x + J` per (x, J, loop) — one add ahead of the loop no
    // matter how many tests use it.
    let mut hoisted: FxHashMap<(Value, i64, Loop), Value> = FxHashMap::default();
    let mut m = 0;
    for (i, wv, x, js, lp, first) in cmp_edits {
        let ty = func.dfg.value_type(x);
        let bits = ty.bits();
        let mask: u64 = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let h = la.loop_header(lp);
        let xoff = if let Some(c) = iconst_of(func, x) {
            // Constant bound: fold `c + J` (zero-extended for narrow
            // types, what the verifier requires).
            let c2 = (c as u64).wrapping_add(js as u64) & mask;
            let Some(pre) = dt.idom(h) else { continue };
            if la.is_in_loop(pre, lp) {
                continue;
            }
            let Some(term) = func.layout.last_inst(pre) else {
                continue;
            };
            let mut cur = FuncCursor::new(func).at_inst(term);
            cur.ins().iconst(ty, c2 as i64)
        } else {
            let key = (x, js, lp);
            if let Some(&v) = hoisted.get(&key) {
                v
            } else {
                let Some(pre) = dt.idom(h) else { continue };
                if la.is_in_loop(pre, lp) {
                    continue;
                }
                // The hoisted add reads `x` on every path through the
                // preheader — including ones that never reach the test —
                // so `x`'s def must dominate it. In-loop tests get this
                // free (SSA already forces `x` ahead of the header); a
                // post-exit test does not.
                let ok = def_block(func, x).is_some_and(|xb| {
                    xb == pre || dt.dominates(xb, pre, &func.layout)
                });
                if !ok {
                    continue;
                }
                let Some(term) = func.layout.last_inst(pre) else {
                    continue;
                };
                let mut cur = FuncCursor::new(func).at_inst(term);
                let k = cur.ins().iconst(ty, (js as u64 & mask) as i64);
                let v = cur.ins().iadd(x, k);
                hoisted.insert(key, v);
                v
            }
        };
        if let InstructionData::IntCompare { args, .. } = &mut func.dfg.insts[i] {
            *args = if first { [wv, xoff] } else { [xoff, wv] };
        }
        m += 1;
    }
    if n + m > 0 {
        an.invalidate(func);
    }
    n + m
}
