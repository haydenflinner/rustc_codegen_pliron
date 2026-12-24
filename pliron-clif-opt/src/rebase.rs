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
pub(crate) fn const_add(func: &Function, inst: Inst) -> Option<(Value, i64)> {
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
    Some((base, if is_sub { k.wrapping_neg() } else { k }))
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

/// Recurrence-copy elimination by same-block reordering
/// (`PLIRON_STEPSINK`, opt-in).
///
/// A rotated loop's step `w = iadd p, J` is often computed mid-block
/// with the *pre-update* value `p` still needed below it — a store of
/// the pre-update count as a value, a compare. Ordered after the def,
/// the use keeps `p` live across `w`'s def, so the allocator cannot
/// write the step in place and the back edge pays a copy
/// (`follow_epsilons`' sparse-set insert: `str x0,[x26,lr,LSL#3]`
/// dense store, `add x21, lr, #1` step, writeback, `str lr, [x25,…]`
/// sparse store reading the pre-update len — then `mov lr, x21` at the
/// join, ~439k executions per regex run; `target/bc-report.md`).
///
/// The use is not rebaseable — `p` is stored *as a value*, and
/// `w - J` costs exactly what the copy does. But the use is almost
/// always *movable*: SSA values are immutable, so a pure or `notrap`
/// memory instruction hoists freely across pure arithmetic, and
/// across other memory ops when provably non-aliasing. Hoisting every
/// post-step use of `p` in the step's block above the step def makes
/// `p` die at the def; the step then coalesces in place and the copy
/// disappears *without* the extra add LLVM pays for the same shape
/// (LLVM materializes the writeback increment as a dead-end temporary
/// and re-increments the loop register late — two adds, no mov).
///
/// The store-store non-alias proof is scoped: one side must be a
/// rustc-`noalias` entry param access inside its `deref` extent, the
/// other side a root that cannot carry the param's provenance — a
/// sibling `noalias` param, or, when the param's provenance never
/// escapes the function at all (`provescapes` `esc` empty for its
/// bit), any instruction result its SSA-taint clears. Without shelter
/// a loaded pointer could be the param round-tripped through memory,
/// and the reorder would be unsound.
pub fn run_stepsink(
    func: &mut Function,
    an: &mut Analysis,
    target: crate::target::Target,
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    deref: &FxHashMap<Value, (u64, bool)>,
    nocap: &FxHashMap<(Inst, u32), u64>,
) -> usize {
    if !target.has_regalloc() {
        return 0;
    }
    // Provenance shelter for the alias proof, over every non-scoped
    // `noalias` entry param. Computed up front: the borrow discipline
    // keeps `lf_inputs` and `cfg_dt_la` apart, and `provescapes` is
    // one linear worklist. `None` means the walk overflowed — every
    // crossing query then fails closed.
    let shel: Option<crate::loadfwd::ProvEsc> = {
        let cands: FxHashSet<Value> = noalias
            .iter()
            .copied()
            .filter(|v| !scoped_na.contains(v))
            .collect();
        if cands.is_empty() {
            None
        } else {
            let (_cfg, pf, _ps) = an.lf_inputs(func);
            crate::loadfwd::provescapes(func, &cands, pf, nocap, None)
        }
    };
    let CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
    // Recurrence steps, exactly memrebase's detection: `w = iadd/isub
    // p, J` (const J) passed as a back edge's argument for header
    // param `p`.
    let mut steps: Vec<(Inst, Value, Value)> = Vec::new(); // (di, p, wv)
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
                    if !steps.iter().any(|&(d, _, _)| d == di) {
                        steps.push((di, p, wv));
                    }
                }
            }
        }
    }
    if steps.is_empty() {
        return 0;
    }
    let uses = crate::uses::Uses::new(func);
    let mut edits: Vec<(Inst, Inst)> = Vec::new(); // (use inst, step def) — move use above def
    for &(di, p, _wv) in &steps {
        let Some(blk) = func.layout.inst_block(di) else {
            continue;
        };
        // Positions within the block (pre-edit — the hoists below are
        // planned against this snapshot and applied after).
        let pos: FxHashMap<Inst, usize> = func
            .layout
            .block_insts(blk)
            .enumerate()
            .map(|(k, i)| (i, k))
            .collect();
        let Some(&dipos) = pos.get(&di) else { continue };
        // Classify uses of `p`: post-step uses in the step's block are
        // hoist candidates; anything else the step dominates is fatal
        // (can't reorder across blocks); undominated uses are other
        // incarnations' business.
        let mut posts: Vec<Inst> = Vec::new();
        let mut ok = true;
        for &(b, i) in uses.sites(p) {
            if i == di {
                continue;
            }
            if !dt.dominates(di, i, &func.layout) {
                continue;
            }
            if b != blk {
                ok = false;
                break;
            }
            if func.dfg.insts[i].opcode().is_terminator() {
                ok = false;
                break;
            }
            if pos.get(&i).copied().unwrap_or(0) > dipos {
                posts.push(i);
            }
        }
        if !ok || posts.is_empty() {
            continue;
        }
        posts.sort_by_key(|i| pos[i]);
        posts.dedup();
        if posts.len() > 8 {
            continue;
        }
        let postset: FxHashSet<Inst> = posts.iter().copied().collect();
        // Each candidate must hoist above the step: operands available
        // at the step (or produced by an earlier-hoisted candidate),
        // every crossed instruction either memory-inert or provably
        // non-aliasing. The hoist is all-or-nothing per step: a partial
        // hoist is sound but leaves `p` live across the def — churn
        // without the copy win.
        let mut step_edits: Vec<(Inst, Inst)> = Vec::new();
        let mut moved: FxHashSet<Inst> = FxHashSet::default();
        for &u in &posts {
            // Movability: pure speculatable, or a `notrap` load/store.
            let uop = func.dfg.insts[u].opcode();
            let umem = matches!(
                func.dfg.insts[u],
                InstructionData::Load { .. } | InstructionData::Store { .. }
            ) && crate::loadfwd::notrap(func, u);
            let upure = !uop.is_terminator()
                && !uop.can_trap()
                && !uop.can_load()
                && !uop.can_store()
                && !uop.is_call()
                && !uop.other_side_effects();
            if !umem && !upure {
                ok = false;
                break;
            }
            // Operand availability: every operand def dominates the
            // step, sits earlier in the block, or is itself hoisted.
            for v in func.dfg.inst_args(u).iter().copied().collect::<Vec<_>>() {
                let v = func.dfg.resolve_aliases(v);
                let avail = match func.dfg.value_def(v) {
                    ValueDef::Result(d, _) => {
                        // Not the step itself (using `w` pins `u`
                        // below it), and not a later post-use — but an
                        // already-approved hoist is fine: it lands
                        // above the step first.
                        moved.contains(&d)
                            || if func.layout.inst_block(d) == Some(blk) {
                                pos.get(&d).copied().unwrap_or(usize::MAX) < dipos
                            } else {
                                dt.dominates(d, di, &func.layout)
                            }
                    }
                    ValueDef::Param(pb, _) => {
                        pb == blk || dt.dominates(pb, blk, &func.layout)
                    }
                    ValueDef::Union(_, _) => false,
                };
                if !avail {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            if !umem {
                moved.insert(u);
                step_edits.push((u, di));
                continue;
            }
            // Memory op: scan the crossed instructions.
            let upos = pos[&u];
            let (uaddr, uoff, uw, ustore) = match mem_site(func, u) {
                Some(s) => s,
                None => {
                    ok = false;
                    break;
                }
            };
            for x in func.layout.block_insts(blk) {
                let xpos = pos[&x];
                if xpos < dipos || xpos >= upos || x == u {
                    continue;
                }
                if postset.contains(&x) && xpos < upos {
                    // Another hoisted use: relative order is
                    // preserved by the insertion discipline, so no
                    // memory interaction is introduced.
                    continue;
                }
                if x == di {
                    continue; // pure arithmetic
                }
                let xop = func.dfg.insts[x].opcode();
                if xop.is_call()
                    || xop.other_side_effects()
                    || xop.is_terminator()
                    || xop.can_trap()
                {
                    ok = false;
                    break;
                }
                let xmem = matches!(
                    func.dfg.insts[x],
                    InstructionData::Load { .. } | InstructionData::Store { .. }
                );
                if !xmem {
                    // Atomics, fences, memory-mapped intrinsics: any
                    // memory effect outside the plain load/store
                    // formats is uncrossable.
                    if xop.can_load() || xop.can_store() {
                        ok = false;
                        break;
                    }
                    continue; // memory-inert
                }
                // Two memory ops: a load crossing a load is fine; any
                // store involvement needs disjointness, and both must
                // be `notrap` (a trap reorder is observable for the
                // store side — see the pass doc).
                let xstore = matches!(func.dfg.insts[x], InstructionData::Store { .. });
                if !xstore && !ustore {
                    continue;
                }
                if !crate::loadfwd::notrap(func, x) {
                    ok = false;
                    break;
                }
                let Some((xaddr, xoff, xw, _)) = mem_site(func, x) else {
                    ok = false;
                    break;
                };
                if !mem_disjoint(func, (uaddr, uoff, uw), (xaddr, xoff, xw), noalias, scoped_na, deref, shel.as_ref()) {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
            moved.insert(u);
            step_edits.push((u, di));
        }
        if ok && moved.len() == posts.len() {
            edits.extend(step_edits);
        }
    }
    // Apply: each hoisted inst moves to just before its step def. The
    // edits of one step are ordered (posts sorted top-down), so the
    // hoisted keep their relative order — and no edit moves `di`
    // itself, so the insertion points stay valid across edits.
    let n = edits.len();
    for (u, di) in edits {
        func.layout.remove_inst(u);
        func.layout.insert_inst(u, di);
    }
    if n > 0 {
        an.invalidate(func);
    }
    n
}

/// `(address value, immediate offset, access width, is-store)` for a
/// plain load/store-format inst.
fn mem_site(func: &Function, i: Inst) -> Option<(Value, i64, i64, bool)> {
    match func.dfg.insts[i] {
        InstructionData::Load { arg, offset, .. } => {
            let w = mem_access_bytes(func, i)?;
            Some((
                func.dfg.resolve_aliases(arg),
                i64::from(i32::from(offset)),
                i64::from(w),
                false,
            ))
        }
        InstructionData::Store { args, offset, .. } => {
            let w = mem_access_bytes(func, i)?;
            Some((
                func.dfg.resolve_aliases(args[1]),
                i64::from(i32::from(offset)),
                i64::from(w),
                true,
            ))
        }
        _ => None,
    }
}

/// Scoped store/store (store/load) disjointness for `stepsink` — see
/// the pass doc. `(addr, off, width)` pairs, widths in bytes.
fn mem_disjoint(
    func: &Function,
    a: (Value, i64, i64),
    b: (Value, i64, i64),
    noalias: &FxHashSet<Value>,
    scoped_na: &FxHashSet<Value>,
    deref: &FxHashMap<Value, (u64, bool)>,
    pe: Option<&crate::loadfwd::ProvEsc>,
) -> bool {
    // Constant-offset peel through `iadd`/`ishl`-free chains: enough
    // for the `rv + K` field-access shape; anything more complex stays
    // its own root (the taint side of the proof does not care).
    fn peel(func: &Function, v: Value) -> (Value, i64) {
        let mut cur = v;
        let mut k = 0i64;
        for _ in 0..8 {
            let ValueDef::Result(d, _) = func.dfg.value_def(cur) else {
                break;
            };
            let Some((base, j)) = const_add(func, d) else {
                break;
            };
            cur = func.dfg.resolve_aliases(base);
            k = k.wrapping_add(j);
        }
        (cur, k)
    }
    let (ar, aoff) = peel(func, a.0);
    let (br, boff) = peel(func, b.0);
    let (aoff, boff) = (aoff.wrapping_add(a.1), boff.wrapping_add(b.1));
    if ar == br {
        // Same root: exact byte-range disjointness only.
        return aoff + a.2 <= boff || boff + b.2 <= aoff;
    }
    // One side a `noalias` entry param access inside its `deref`
    // extent; the other provably free of its provenance.
    for ((x, xoff, xw), (y, _yoff, _yw)) in [((ar, aoff, a.2), (br, boff, b.2)), ((br, boff, b.2), (ar, aoff, a.2))] {
        if !noalias.contains(&x) || scoped_na.contains(&x) {
            continue;
        }
        // Must be an entry param: provenance claims hold function-wide.
        let entry = match func.layout.entry_block() {
            Some(e) => e,
            None => continue,
        };
        if !matches!(func.dfg.value_def(x), ValueDef::Param(pb, _) if pb == entry) {
            continue;
        }
        let Some(&(bytes, _w)) = deref.get(&x) else {
            continue;
        };
        if bytes == 0 || xoff < 0 || xoff.wrapping_add(xw) > bytes as i64 {
            continue;
        }
        // The other side: a different non-scoped `noalias` entry param
        // is disjoint outright; anything else must be provenance-free.
        if y != x && noalias.contains(&y) && !scoped_na.contains(&y) {
            return true;
        }
        let Some(pe) = pe else { continue };
        let Some(&bit) = pe.bit.get(&x) else { continue };
        // Shelter: the param's provenance never externalizes anywhere
        // in the function, so no loaded/call-returned pointer can be
        // based on it — SSA `taint` is exact.
        if pe.esc.values().any(|m| m & bit != 0) {
            continue;
        }
        // Only instruction results are provable this way: a param's
        // provenance is caller-chosen (`licm`'s rule).
        if func.dfg.value_def(y).inst().is_none() {
            continue;
        }
        let clean = match pe.taint.get(&y) {
            Some(&m) => m & bit == 0,
            None => true,
        };
        if clean {
            return true;
        }
    }
    false
}
