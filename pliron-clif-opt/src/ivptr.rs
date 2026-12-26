//! Index-derived pointers back to pointer increments (`PLIRON_IVPTR`,
//! `=0` disables).
//!
//! The `TrustedRandomAccess` zip addresses elements as `base + i * s`:
//! once the per-element `Option` test folds (`PLIRON_INLINENN`) and its
//! index update is affine (`PLIRON_BRIFSEL`), the loop carries pointer
//! params rebuilt from the index on every back edge:
//!
//! ```text
//! H(p, i, ..):  ...  brif c, H(B + (i << k), i + 1, ..), EXIT
//! ```
//!
//! With `i' = i + 1` and `p0 = B + s * (i0 - 1)` on every entry edge
//! (compared as linear forms over `iadd`/`isub`/`imul`/`ishl` by
//! constants), `p = B + s * (i - 1)` holds on every trip by induction, so
//! the back-edge value is `p + s`. Rewriting it so takes the index (and a
//! shifted add) off each load's address: the shape LLVM's LSR picks.
//! num-bigint-dig's `add_mul_vvw` zip in blind-sig's montgomery.
//!
//! On aarch64 that is the right shape: a post-indexed load steps the
//! pointer for free. x86-64 has no post-index but folds `base + i * s`
//! (`s` 1, 2, 4 or 8) into the access, so LLVM keeps the index there and
//! drops the pointers: a zip of two slices steps one register, not three
//! (`ivdown`'s counter plus two pointers). `run_index`
//! (`PLIRON_IVPTR_X64IDX=1`, x86-64 only) takes that form when an index
//! has at least two such pointer params: each becomes `B + s * i - s`
//! computed at the top of the header, which the backend folds into every
//! load and store through it (appbench-ext `bigint_modpow`'s
//! `montgomery`, num-bigint's `mac_digit`).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{Block, BlockArg, Function, InstBuilder, InstructionData, Opcode, Value};
use rustc_hash::FxHashMap;

use crate::pipeline::{Analysis, CfgDtLa};

/// `k + sum(coef * leaf)`, leaves sorted.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Lin {
    pub(crate) k: i64,
    pub(crate) t: Vec<(Value, i64)>,
}

impl Lin {
    pub(crate) fn add(&self, o: &Lin, sign: i64) -> Lin {
        let mut m: FxHashMap<Value, i64> = self.t.iter().copied().collect();
        for &(v, c) in &o.t {
            *m.entry(v).or_insert(0) = m.get(&v).copied().unwrap_or(0).wrapping_add(c.wrapping_mul(sign));
        }
        let mut t: Vec<(Value, i64)> = m.into_iter().filter(|&(_, c)| c != 0).collect();
        t.sort_unstable_by_key(|&(v, _)| v.as_u32());
        Lin { k: self.k.wrapping_add(o.k.wrapping_mul(sign)), t }
    }
    pub(crate) fn scale(&self, s: i64) -> Lin {
        Lin { k: self.k.wrapping_mul(s), t: self.t.iter().map(|&(v, c)| (v, c.wrapping_mul(s))).collect() }
    }
}

fn iconst_of(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

pub(crate) fn lin(func: &Function, v: Value, depth: u32) -> Lin {
    lin_sp(func, None, v, depth)
}

/// The parameters of blocks with exactly one incoming edge, mapped to that
/// edge's argument (`PLIRON_IVPTR_PARAM`): the parameter is the argument,
/// and the argument dominates the block. Jump threading leaves such blocks
/// (blind-sig's `mac::long` under `PLIRON_NFOLD_EARLY`: the inner loop's
/// base `acc + 8i + 8` arrives as a parameter of the block ahead of it).
fn single_pred_params(func: &Function, cfg: &cranelift_codegen::flowgraph::ControlFlowGraph) -> FxHashMap<Value, Value> {
    let mut m = FxHashMap::default();
    for b in func.layout.blocks() {
        let params = func.dfg.block_params(b);
        if params.is_empty() {
            continue;
        }
        let mut preds = cfg.pred_iter(b);
        let (Some(pred), None) = (preds.next(), preds.next()) else { continue };
        let dests = func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let mut to_b = dests.iter().filter(|bc| bc.block(&func.dfg.value_lists) == b);
        let (Some(bc), None) = (to_b.next(), to_b.next()) else { continue };
        for (k, a) in bc.args(&func.dfg.value_lists).enumerate() {
            if let (BlockArg::Value(a), Some(&p)) = (a, params.get(k)) {
                if a != p {
                    m.insert(p, a);
                }
            }
        }
    }
    m
}

fn lin_sp(func: &Function, sp: Option<&FxHashMap<Value, Value>>, v: Value, depth: u32) -> Lin {
    let mut v = func.dfg.resolve_aliases(v);
    if let Some(sp) = sp {
        // Bounded by `depth` below: a chain of such parameters ends at a
        // value defined by an instruction or an entry parameter.
        let mut n = 0;
        while let Some(&a) = sp.get(&v) {
            v = func.dfg.resolve_aliases(a);
            n += 1;
            if n > 8 {
                break;
            }
        }
    }
    let leaf = Lin { k: 0, t: vec![(v, 1)] };
    if let Some(k) = iconst_of(func, v) {
        return Lin { k, t: vec![] };
    }
    if depth > 8 {
        return leaf;
    }
    let Some(i) = func.dfg.value_def(v).inst() else { return leaf };
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode: Opcode::Iadd, args } => lin_sp(func, sp, args[0], depth + 1).add(&lin_sp(func, sp, args[1], depth + 1), 1),
        InstructionData::Binary { opcode: Opcode::Isub, args } => lin_sp(func, sp, args[0], depth + 1).add(&lin_sp(func, sp, args[1], depth + 1), -1),
        InstructionData::Binary { opcode: Opcode::Imul, args } => match (iconst_of(func, args[0]), iconst_of(func, args[1])) {
            (_, Some(c)) => lin_sp(func, sp, args[0], depth + 1).scale(c),
            (Some(c), _) => lin_sp(func, sp, args[1], depth + 1).scale(c),
            _ => leaf,
        },
        InstructionData::Binary { opcode: Opcode::Ishl, args } => match iconst_of(func, args[1]) {
            Some(c) if (0..63).contains(&c) => lin_sp(func, sp, args[0], depth + 1).scale(1 << c),
            _ => leaf,
        },
        _ => leaf,
    }
}

/// The edge args of every edge into `h` from outside the loop, or `None`
/// when one isn't a plain value list.
fn entry_args(func: &Function, cfg: &cranelift_codegen::flowgraph::ControlFlowGraph, la: &cranelift_codegen::loop_analysis::LoopAnalysis, lp: cranelift_codegen::loop_analysis::Loop, h: Block) -> Option<Vec<Vec<Value>>> {
    let mut out = Vec::new();
    for pred in cfg.pred_iter(h) {
        if la.is_in_loop(pred.block, lp) {
            continue;
        }
        let dests = func.dfg.insts[pred.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for bc in dests.iter().filter(|bc| bc.block(&func.dfg.value_lists) == h) {
            out.push(bc.args(&func.dfg.value_lists).map(|a| match a {
                BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
                _ => None,
            }).collect::<Option<Vec<_>>>()?);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// A pointer param `p` (slot `kp`) of header `h` with `p = base + s * (i - 1)`
/// on every trip, `i` the index param in slot `ki`.
struct Cand {
    lp: cranelift_codegen::loop_analysis::Loop,
    h: Block,
    latch: cranelift_codegen::ir::Inst,
    di: usize,
    kp: usize,
    ki: usize,
    p: Value,
    s: i64,
    back_val: Value,
    base: Lin,
    single_entry: bool,
}

fn find(func: &Function, an: &mut Analysis, param: bool) -> Vec<Cand> {
    let mut out = Vec::new();
    let CfgDtLa { cfg, la, .. } = an.cfg_dt_la(func);
    let spm = (param && la.loops().next().is_some()).then(|| single_pred_params(func, cfg));
    let sp = spm.as_ref();
    let lin = |func: &Function, v: Value, depth: u32| lin_sp(func, sp, v, depth);
    for lp in la.loops() {
        let h = la.loop_header(lp);
        let params: Vec<Value> = func.dfg.block_params(h).to_vec();
        let Some(entries) = entry_args(func, cfg, la, lp, h) else { continue };
        let latches: Vec<_> = cfg.pred_iter(h).filter(|p| la.is_in_loop(p.block, lp)).collect();
        let [latch] = latches[..] else { continue };
        let dests = func.dfg.insts[latch.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let Some(di) = dests.iter().position(|bc| bc.block(&func.dfg.value_lists) == h) else { continue };
        if dests.iter().filter(|bc| bc.block(&func.dfg.value_lists) == h).count() != 1 {
            continue;
        }
        let Some(back) = dests[di].args(&func.dfg.value_lists).map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        }).collect::<Option<Vec<_>>>() else { continue };
        if back.len() != params.len() {
            continue;
        }
        // Index params: `i' = i + 1`, a constant entry value on every edge.
        let idx: Vec<(usize, i64)> = (0..params.len())
            .filter(|&k| lin(func, back[k], 0) == Lin { k: 1, t: vec![(params[k], 1)] })
            .filter_map(|k| {
                let e0 = iconst_of(func, entries[0][k])?;
                entries.iter().all(|e| iconst_of(func, e[k]) == Some(e0)).then_some((k, e0))
            })
            .collect();
        let single_entry = entries.len() == 1 && cfg.pred_iter(h).filter(|p| !la.is_in_loop(p.block, lp)).count() == 1;
        for &(ki, i0) in &idx {
            let i = params[ki];
            for (kp, &p) in params.iter().enumerate() {
                if kp == ki {
                    continue;
                }
                // `p' = B + s * i`: split the back-edge form's `i` term off.
                let f = lin(func, back[kp], 0);
                let Some(&(_, s)) = f.t.iter().find(|&&(v, _)| v == i) else { continue };
                if s == 0 || f.t.iter().any(|&(v, _)| v == p || params.contains(&v) && v != i) {
                    continue;
                }
                let base = f.add(&Lin { k: 0, t: vec![(i, s)] }, -1);
                // Every entry: p0 == B + s * (i0 - 1).
                let want = base.add(&Lin { k: s.wrapping_mul(i0.wrapping_sub(1)), t: vec![] }, 1);
                if entries.iter().all(|e| lin(func, e[kp], 0) == want) {
                    let mut back_val = back[kp];
                    if let Some(sp) = sp {
                        let mut n = 0;
                        while let Some(&a) = sp.get(&back_val) {
                            back_val = func.dfg.resolve_aliases(a);
                            n += 1;
                            if n > 8 {
                                break;
                            }
                        }
                    }
                    out.push(Cand { lp, h, latch: latch.inst, di, kp, ki, p, s, back_val, base, single_entry });
                }
            }
        }
    }
    out
}

/// `run_with` with `PLIRON_IVPTR_PARAM=1` read here (tests).
pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    run_with(func, an, pliron_cfg::env_is("PLIRON_IVPTR_PARAM", "1"))
}

/// `param`: linear forms read through the parameters of blocks with one
/// incoming edge (`PLIRON_IVPTR_PARAM`, see `single_pred_params`).
pub fn run_with(func: &mut Function, an: &mut Analysis, param: bool) -> usize {
    run_inner(func, an, param, pliron_cfg::env_is("PLIRON_IVPTR_DEF", "1"))
}

/// Late `ivptr` with in-place back-edge definition replacement and offset
/// folding into memory uses (`PLIRON_IVPTR_DEF=1`).
pub fn run_def(func: &mut Function, an: &mut Analysis) -> usize {
    run_inner(func, an, true, true)
}

fn run_inner(func: &mut Function, an: &mut Analysis, param: bool, def_replace: bool) -> usize {
    let mut seen: FxHashMap<(Block, usize), ()> = FxHashMap::default();
    let edits: Vec<Cand> = find(func, an, param)
        .into_iter()
        .filter(|c| seen.insert((c.h, c.kp), ()).is_none())
        .filter(|_| pliron_cfg::bisect("ivptr"))
        .collect();
    let n = edits.len();
    if n == 0 {
        return 0;
    }
    // Pre-check which `back_val` definitions live inside their loop and are
    // dominated by the loop header (so `p` dominates `def_inst`).
    let mut def_info: Vec<Option<(cranelift_codegen::ir::Inst, Block, Block)>> = Vec::with_capacity(n);
    if def_replace {
        let CfgDtLa { dt, la, .. } = an.cfg_dt_la(func);
        for c in &edits {
            let info = (c.back_val != c.p
                && func.dfg.value_type(c.back_val) == func.dfg.value_type(c.p))
            .then(|| {
                let def_inst = func.dfg.value_def(c.back_val).inst()?;
                if func.dfg.inst_results(def_inst) != [c.back_val] {
                    return None;
                }
                let def_blk = func.layout.inst_block(def_inst)?;
                let latch_blk = func.layout.inst_block(c.latch)?;
                (la.is_in_loop(def_blk, c.lp) && dt.block_dominates(c.h, def_blk))
                    .then_some((def_inst, def_blk, latch_blk))
            })
            .flatten();
            def_info.push(info);
        }
    } else {
        def_info.resize(n, None);
    }

    // Single O(N) pass over the function for all `def_replace` edits:
    // 1) Fold memory uses (`load`/`store`) of `back_val` into `(p, offset + s)`
    //    when `offset + s` fits `Offset32`, so body loads don't keep `p + s`
    //    materialized ahead of a latch store (letting AArch64 fuse `[p], #s`).
    // 2) Track whether every remaining use of `back_val` is on `c.latch` so
    //    `def_inst` can sink right before `c.latch`.
    let mut active_defs: FxHashMap<Value, usize> = FxHashMap::default();
    for (idx, (c, info)) in edits.iter().zip(&def_info).enumerate() {
        if info.is_some() {
            active_defs.entry(c.back_val).or_insert(idx);
        }
    }
    let mut only_latch_use = vec![true; n];
    if !active_defs.is_empty() {
        let blocks: Vec<Block> = func.layout.blocks().collect();
        for b in blocks {
            let insts: Vec<cranelift_codegen::ir::Inst> = func.layout.block_insts(b).collect();
            for inst in insts {
                match func.dfg.insts[inst] {
                    InstructionData::Load { arg, offset, .. } => {
                        let v = func.dfg.resolve_aliases(arg);
                        if let Some(&idx) = active_defs.get(&v) {
                            if let Ok(s32) = i32::try_from(edits[idx].s)
                                && let Some(noff) = i32::from(offset).checked_add(s32)
                            {
                                if let InstructionData::Load { arg, offset, .. } = &mut func.dfg.insts[inst] {
                                    *arg = edits[idx].p;
                                    *offset = noff.into();
                                }
                                continue;
                            }
                            if inst != edits[idx].latch {
                                only_latch_use[idx] = false;
                            }
                        }
                    }
                    InstructionData::Store { args, offset, .. } => {
                        let v0 = func.dfg.resolve_aliases(args[0]);
                        if let Some(&idx) = active_defs.get(&v0)
                            && inst != edits[idx].latch
                        {
                            only_latch_use[idx] = false;
                        }
                        let v1 = func.dfg.resolve_aliases(args[1]);
                        if let Some(&idx) = active_defs.get(&v1) {
                            if let Ok(s32) = i32::try_from(edits[idx].s)
                                && let Some(noff) = i32::from(offset).checked_add(s32)
                            {
                                if let InstructionData::Store { args, offset, .. } = &mut func.dfg.insts[inst] {
                                    args[1] = edits[idx].p;
                                    *offset = noff.into();
                                }
                            } else if inst != edits[idx].latch {
                                only_latch_use[idx] = false;
                            }
                        }
                    }
                    _ => {
                        for v in func.dfg.inst_values(inst) {
                            let rv = func.dfg.resolve_aliases(v);
                            if let Some(&idx) = active_defs.get(&rv)
                                && inst != edits[idx].latch
                            {
                                only_latch_use[idx] = false;
                            }
                        }
                    }
                }
            }
        }
    }

    for (idx, (c, info)) in edits.into_iter().zip(def_info).enumerate() {
        if let Some((def_inst, def_blk, latch_blk)) = info
            && active_defs.get(&c.back_val) == Some(&idx)
        {
            let ty = func.dfg.value_type(c.p);
            if def_blk != latch_blk && only_latch_use[idx] {
                func.layout.remove_inst(def_inst);
                func.layout.insert_inst(def_inst, c.latch);
            }
            let mut cur = FuncCursor::new(func).at_inst(def_inst);
            let k = cur.ins().iconst(ty, c.s);
            cur.func.replace(def_inst).iadd(c.p, k);
            continue;
        }
        let mut cur = FuncCursor::new(func).at_inst(c.latch);
        let np = cur.ins().iadd_imm_s(c.p, c.s);
        let func = cur.func;
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[c.latch].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[c.di];
        let blk = bc.block(&dfg.value_lists);
        let mut args: Vec<BlockArg> = bc.args(&dfg.value_lists).collect();
        args[c.kp] = BlockArg::Value(np);
        *bc = cranelift_codegen::ir::BlockCall::new(blk, args, &mut dfg.value_lists);
    }
    an.invalidate(func);
    n
}

/// x86-64 (`PLIRON_IVPTR_X64IDX=1`): an index `i` that at least two
/// pointer params follow (`p = B + s * (i - 1)`, `s` 1, 2, 4 or 8, `B` one
/// value plus a constant, one entry edge) keeps the addressing: each
/// pointer param goes, and its uses read `B + (i << log2 s) + (k - s)`
/// computed at the top of the header, which the backend folds into a
/// `[B + i * s + d]` access. Runs ahead of `run`, which then bumps the
/// pointers of the loops left over.
pub fn run_index(func: &mut Function, an: &mut Analysis) -> usize {
    let cands = find(func, an, false);
    // Group by (header, index slot).
    let mut groups: Vec<((Block, usize), Vec<Cand>)> = Vec::new();
    for c in cands {
        let ok_s = matches!(c.s, 1 | 2 | 4 | 8);
        let ok_base = c.base.t.len() <= 1 && c.base.t.iter().all(|&(_, k)| k == 1);
        if !(ok_s && ok_base && c.single_entry) {
            continue;
        }
        let key = (c.h, c.ki);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => g.push(c),
            None => groups.push((key, vec![c])),
        }
    }
    // A pointer param is taken once (two index params can both describe it).
    let mut taken: FxHashMap<Value, ()> = FxHashMap::default();
    let mut per_header: FxHashMap<Block, Vec<usize>> = FxHashMap::default();
    let mut alias: Vec<(Value, Value)> = Vec::new();
    let mut n = 0;
    for ((h, ki), g) in groups {
        let g: Vec<Cand> = g.into_iter().filter(|c| !taken.contains_key(&c.p)).collect();
        if g.len() < 2 || !pliron_cfg::bisect("ivptr-x64idx") {
            continue;
        }
        let i = func.dfg.block_params(h)[ki];
        let ty = func.dfg.value_type(i);
        let top = func.layout.first_inst(h).expect("header has a terminator");
        let mut shifted: FxHashMap<i64, Value> = FxHashMap::default();
        for c in &g {
            taken.insert(c.p, ());
            let mut cur = FuncCursor::new(func).at_inst(top);
            let sh = *shifted.entry(c.s).or_insert_with(|| {
                if c.s == 1 {
                    i
                } else {
                    let k = cur.ins().iconst(ty, c.s.trailing_zeros() as i64);
                    cur.ins().ishl(i, k)
                }
            });
            let mut v = match c.base.t.first() {
                Some(&(b, _)) => cur.ins().iadd(b, sh),
                None => sh,
            };
            let d = c.base.k.wrapping_sub(c.s);
            if d != 0 {
                v = cur.ins().iadd_imm_s(v, d);
            }
            per_header.entry(h).or_default().push(c.kp);
            alias.push((c.p, v));
            n += 1;
        }
    }
    for (h, mut drop) in per_header {
        drop.sort_unstable_by(|a, b| b.cmp(a));
        drop.dedup();
        let params: Vec<Value> = func.dfg.block_params(h).to_vec();
        let preds: Vec<cranelift_codegen::ir::Inst> = an.cfg_dt_la(func).cfg.pred_iter(h).map(|p| p.inst).collect();
        for inst in preds {
            let dfg = &mut func.dfg;
            for call in dfg.insts[inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                if call.block(&dfg.value_lists) == h {
                    for &k in &drop {
                        call.remove(k, &mut dfg.value_lists);
                    }
                }
            }
        }
        for &k in &drop {
            func.dfg.remove_block_param(params[k]);
        }
    }
    // The params are detached now: their uses read the header's sums.
    for (p, v) in alias {
        func.dfg.change_to_alias(p, v);
    }
    if n > 0 {
        an.invalidate(func);
    }
    n
}
