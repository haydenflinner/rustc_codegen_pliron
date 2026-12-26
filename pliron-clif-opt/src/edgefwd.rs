//! Late forwarder-block bypass (`PLIRON_EDGEFWD`).
//!
//! jumpthread's `bypass_forwarders` retargets edges through blocks that only
//! `jump` onward, but it only accepts `jump`/`brif`/`br_table` predecessors.
//! Landing-pad chains don't qualify: MIR unwind edges become
//! `try_call f, ret_blk, [tag0: pad_blk]` whose pad block is often just
//! `jump shared_cleanup`, and the *return* edge can likewise point at a
//! `jump`-only block. Each surviving forwarder costs one emitted `b` (regex-
//! syntax: ~400 trampolines in `visit_post` alone; ~3.9k crate-wide).
//!
//! This pass generalises the same rewrite to every predecessor terminator,
//! including `try_call`/`try_call_indirect`. Edge args that are not plain
//! `Value`s (`TryCallRet`/`TryCallExn` pseudo-values) are forwarded verbatim
//! onto the same edge of the same `try_call`, where they remain valid —
//! they describe values materialised on that edge, independent of the
//! destination block. After retargeting, blocks left without predecessors
//! are dropped via `remove_unreachable_blocks`.
//!
//! Written by the x64 agent as a separated function per coordination policy;
//! intentionally self-contained (no jumpthread internals reused beyond the
//! shared `pure_op` predicate and `remove_unreachable_blocks`).

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstructionData, Opcode, TrapCode, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::jumpthread::{pure_op, remove_unreachable_blocks};

/// `call f; jump trap_blk` -> `call f; trap`. MIR `-> !` calls (panics,
/// bounds-check failures) are followed by `unreachable`, which lowering
/// emits as `jump` to a shared one-inst trap block — hundreds of
/// `bl f; b shared_udf` pairs per noreturn-heavy function. Copying the
/// trap into the predecessor removes the `b` entirely (the trap block
/// stays for its `brif`-edge predecessors).
fn inline_trap_tails(func: &mut Function) -> usize {
    // Blocks that are exactly one unconditional `trap`.
    let mut traps: FxHashMap<Block, TrapCode> = FxHashMap::default();
    for b in func.layout.blocks() {
        let mut it = func.layout.block_insts(b);
        let (Some(t0), None) = (it.next(), it.next()) else {
            continue;
        };
        if func.dfg.insts[t0].opcode() == Opcode::Trap
            && let Some(code) = func.dfg.insts[t0].trap_code()
        {
            traps.insert(b, code);
        }
    }
    if traps.is_empty() {
        return 0;
    }
    let mut n = 0;
    for b in func.layout.blocks().collect::<Vec<_>>() {
        let Some(lt) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Jump { destination, .. } = func.dfg.insts[lt] else {
            continue;
        };
        let t = destination.block(&func.dfg.value_lists);
        let Some(&code) = traps.get(&t) else {
            continue;
        };
        let data = InstructionData::Trap {
            opcode: Opcode::Trap,
            code,
        };
        let ni = func.dfg.make_inst(data);
        func.layout.remove_inst(lt);
        func.layout.append_inst(ni, b);
        n += 1;
    }
    n
}

/// `true` when `v` is defined by a constant-materialising instruction
/// (`iconst`, `f32const`, `f64const`).
fn is_const_def(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return false;
    };
    matches!(
        func.dfg.insts[i].opcode(),
        Opcode::Iconst | Opcode::F32const | Opcode::F64const
    )
}

/// `PLIRON_EDGEFWD_BRIFCONST=1`: whether redirecting `pinst` (edge `di`) past
/// forwarder `b` to `t` would place a new constant block argument on a `Brif`
/// critical edge. On a multi-predecessor target, Cranelift/regalloc2 emits the
/// edge's `mov reg, #imm` in the predecessor *before* the conditional branch,
/// charging every untaken fallthrough path.
fn brif_crit_const(
    func: &Function,
    cfg: &ControlFlowGraph,
    b: Block,
    t: Block,
    pinst: Inst,
    b_pred_count: usize,
    params: &[Value],
    targs: &[Value],
) -> bool {
    let InstructionData::Brif { arg, .. } = func.dfg.insts[pinst] else {
        return false;
    };
    // Single-predecessor targets receive edge moves inside `t`, not in `pb`.
    let t_multi = b_pred_count > 1 || cfg.pred_iter(t).take(2).count() > 1;
    if !t_multi {
        return false;
    }
    let cond = func.dfg.resolve_aliases(arg);
    let _ = b;
    targs.iter().any(|&v| {
        !params.contains(&v) && v != cond && is_const_def(func, v)
    })
}

/// One retargeting round: returns edges retargeted. Mirrors
/// `bypass_forwarders`' criteria for what counts as a forwarder — an empty
/// or pure, locally-consumed body ending in `jump` — but accepts any
/// predecessor terminator.
fn bypass_round(func: &mut Function, cfg: &ControlFlowGraph, guard_brifconst: bool) -> usize {
    let domtree = DominatorTree::with_function(func, cfg);
    let entry = func.layout.entry_block();
    let blocks: Vec<Block> = func.layout.blocks().collect();

    // Block params used outside their own block: bypassing that block would
    // leave those uses undominated.
    let mut escaping: FxHashSet<Value> = FxHashSet::default();
    let mut uses: FxHashMap<Value, u32> = FxHashMap::default();
    for &x in &blocks {
        for i in func.layout.block_insts(x) {
            let mut note = |v: Value| {
                let v = func.dfg.resolve_aliases(v);
                *uses.entry(v).or_default() += 1;
                if let ValueDef::Param(d, _) = func.dfg.value_def(v)
                    && d != x
                {
                    escaping.insert(v);
                }
            };
            func.dfg.inst_args(i).iter().for_each(|&v| note(v));
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        note(v);
                    }
                }
            }
        }
    }

    let mut n = 0;
    for b in blocks {
        if Some(b) == entry
            || func
                .dfg
                .block_params(b)
                .iter()
                .any(|p| escaping.contains(p))
        {
            continue;
        }
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        // Any other insts must be pure and used only by each other.
        let body: Vec<Inst> = func.layout.block_insts(b).filter(|&i| i != term).collect();
        let mut local: FxHashMap<Value, u32> = FxHashMap::default();
        for &i in &body {
            for &a in func.dfg.inst_args(i) {
                *local.entry(func.dfg.resolve_aliases(a)).or_default() += 1;
            }
        }
        if !body.iter().all(|&i| {
            pure_op(func, i)
                && func.dfg.inst_results(i).iter().all(|&r| {
                    let r = func.dfg.resolve_aliases(r);
                    uses.get(&r).copied().unwrap_or(0) == local.get(&r).copied().unwrap_or(0)
                })
        }) {
            continue;
        }
        let InstructionData::Jump { destination, .. } = func.dfg.insts[term] else {
            continue;
        };
        let t = destination.block(&func.dfg.value_lists);
        if t == b {
            continue;
        }
        // The forwarder's jump args must all be plain Values (a `jump`
        // can never carry edge pseudo-values, but guard anyway).
        let mut targs = Vec::new();
        let mut all_values = true;
        for a in destination.args(&func.dfg.value_lists) {
            match a {
                BlockArg::Value(v) => targs.push(func.dfg.resolve_aliases(v)),
                _ => {
                    all_values = false;
                    break;
                }
            }
        }
        if !all_values || targs.len() != func.dfg.num_block_params(t) {
            continue;
        }
        let params = func.dfg.block_params(b).to_vec();
        let preds: Vec<(Block, Inst)> = cfg.pred_iter(b).map(|p| (p.block, p.inst)).collect();
        let b_pred_count = preds.len();
        for (pb, pinst) in preds {
            if pb == b {
                continue;
            }
            if guard_brifconst
                && brif_crit_const(func, cfg, b, t, pinst, b_pred_count, &params, &targs)
            {
                continue;
            }
            // Unlike bypass_forwarders there is no opcode whitelist: any
            // terminator edge into b is a retarget candidate. For
            // `try_call`, non-`Value` edge args (ret/exn markers) are
            // forwarded verbatim — they stay on the same edge of the same
            // instruction, so their validity is preserved.
            let dests: Vec<BlockCall> = func.dfg.insts[pinst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            for (di, bc) in dests.into_iter().enumerate() {
                if bc.block(&func.dfg.value_lists) != b {
                    continue;
                }
                let pargs: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
                if pargs.len() != params.len() {
                    continue;
                }
                let mut new = Vec::with_capacity(targs.len());
                let mut ok = true;
                for &v in &targs {
                    if let Some(k) = params.iter().position(|&p| p == v) {
                        // Verbatim: may be a `Value` or a try_call edge
                        // pseudo-value; either is valid on this edge.
                        new.push(pargs[k]);
                        continue;
                    }
                    let dom = match func.dfg.value_def(v) {
                        ValueDef::Result(i, _) => {
                            i != pinst && domtree.try_dominates(i, pinst, &func.layout)
                        }
                        ValueDef::Param(d, _) => domtree.block_dominates(d, pb),
                        _ => false,
                    };
                    if !dom {
                        ok = false;
                        break;
                    }
                    new.push(BlockArg::Value(v));
                }
                if !ok || new.len() != targs.len() {
                    continue;
                }
                let nbc = BlockCall::new(t, new, &mut func.dfg.value_lists);
                let dfg = &mut func.dfg;
                dfg.insts[pinst]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[di] =
                    nbc;
                n += 1;
            }
        }
    }
    n
}

/// Provably-equal edge-arg values: the same SSA value, or two `iconst`s of
/// the same type and immediate. Used to substitute a forwarder's
/// rematerialised constant with one already available on the pred edge
/// instead of cloning it.
fn same_value(func: &Function, a: Value, b: Value) -> bool {
    let a = func.dfg.resolve_aliases(a);
    let b = func.dfg.resolve_aliases(b);
    if a == b || func.dfg.value_type(a) != func.dfg.value_type(b) {
        return a == b;
    }
    let iconst = |v: Value| -> Option<i64> {
        let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
            return None;
        };
        match func.dfg.insts[i] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    };
    iconst(a).is_some() && iconst(a) == iconst(b)
}

/// `iconst; jump T(iconst, ...)`: a forwarder that materialises values only
/// for its own jump args can't be bypassed (the args don't dominate the
/// incoming edges), but the body is pure — clone it into each predecessor
/// and retarget. This is the residual shape left after `bypass_round`
/// (shared `-1`/`8` constants fed to merged error-path blocks).
fn remat_round(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    renames: &mut Vec<(Value, Value, bool)>,
    guard_brifconst: bool,
) -> usize {
    const MAX_BODY: usize = 4;
    let domtree = DominatorTree::with_function(func, cfg);
    let entry = func.layout.entry_block();
    let blocks: Vec<Block> = func.layout.blocks().collect();

    // Same escaping-param and use accounting as bypass_round.
    let mut escaping: FxHashSet<Value> = FxHashSet::default();
    let mut uses: FxHashMap<Value, u32> = FxHashMap::default();
    for &x in &blocks {
        for i in func.layout.block_insts(x) {
            let mut note = |v: Value| {
                let v = func.dfg.resolve_aliases(v);
                *uses.entry(v).or_default() += 1;
                if let ValueDef::Param(d, _) = func.dfg.value_def(v)
                    && d != x
                {
                    escaping.insert(v);
                }
            };
            func.dfg.inst_args(i).iter().for_each(|&v| note(v));
            for bc in func.dfg.insts[i]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                for a in bc.args(&func.dfg.value_lists) {
                    if let BlockArg::Value(v) = a {
                        note(v);
                    }
                }
            }
        }
    }

    let mut n = 0;
    for b in blocks {
        // Cold forwarders exist to keep their work off the hot path
        // (cold-edge adapters, exit-recovery shims); cloning them into
        // hot predecessors would execute that work unconditionally.
        if Some(b) == entry
            || func.layout.is_cold(b)
            || func
                .dfg
                .block_params(b)
                .iter()
                .any(|p| escaping.contains(p))
        {
            continue;
        }
        let Some(term) = func.layout.last_inst(b) else {
            continue;
        };
        let body: Vec<Inst> = func.layout.block_insts(b).filter(|&i| i != term).collect();
        if body.is_empty() || body.len() > MAX_BODY || !body.iter().all(|&i| pure_op(func, i)) {
            continue;
        }
        let InstructionData::Jump { destination, .. } = func.dfg.insts[term] else {
            continue;
        };
        let t = destination.block(&func.dfg.value_lists);
        if t == b {
            continue;
        }
        let mut targs = Vec::new();
        let mut all_values = true;
        for a in destination.args(&func.dfg.value_lists) {
            match a {
                BlockArg::Value(v) => targs.push(func.dfg.resolve_aliases(v)),
                _ => {
                    all_values = false;
                    break;
                }
            }
        }
        if !all_values || targs.len() != func.dfg.num_block_params(t) {
            continue;
        }
        // Every use of a body result must be inside b itself (other body
        // insts or the jump's edge args); otherwise cloning leaves a
        // dangling use.
        let mut local: FxHashMap<Value, u32> = FxHashMap::default();
        for &i in &body {
            for &a in func.dfg.inst_args(i) {
                *local.entry(func.dfg.resolve_aliases(a)).or_default() += 1;
            }
        }
        for a in destination.args(&func.dfg.value_lists) {
            if let BlockArg::Value(v) = a {
                *local.entry(func.dfg.resolve_aliases(v)).or_default() += 1;
            }
        }
        let body_ok = body.iter().all(|&i| {
            func.dfg.inst_results(i).iter().all(|&r| {
                let r = func.dfg.resolve_aliases(r);
                uses.get(&r).copied().unwrap_or(0) == local.get(&r).copied().unwrap_or(0)
            })
        });
        if !body_ok {
            continue;
        }
        let params = func.dfg.block_params(b).to_vec();
        let preds: Vec<(Block, Inst)> = cfg.pred_iter(b).map(|p| (p.block, p.inst)).collect();
        // If the jump target dominates a predecessor, that predecessor's
        // edge reaches back to an already-entered loop header. Collapsing
        // the forwarder there is not the acyclic edge cleanup this round is
        // for: it deletes the dedicated latch edge block that mergechain and
        // loop rotation use, and moving the recurrence's arithmetic into the
        // predecessor can leave a materially worse loop shape (regex's
        // varint reader). This is deliberately not limited to arithmetic
        // bodies: even a constant-only forwarder is the same CFG edge block,
        // and the narrower guard was instruction-neutral on the heldout
        // portfolio.
        let guard_backedge = pliron_cfg::env_is("PLIRON_EDGEFWD_BACKEDGE_GUARD", "1");
        let b_pred_count = preds.len();
        for (pb, pinst) in preds {
            if pb == b {
                continue;
            }
            if guard_backedge && domtree.block_dominates(t, pb) {
                continue;
            }
            if guard_brifconst
                && brif_crit_const(func, cfg, b, t, pinst, b_pred_count, &params, &targs)
            {
                continue;
            }
            let dests: Vec<BlockCall> = func.dfg.insts[pinst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .to_vec();
            for (di, bc) in dests.into_iter().enumerate() {
                if bc.block(&func.dfg.value_lists) != b {
                    continue;
                }
                let pargs: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
                if pargs.len() != params.len() {
                    continue;
                }
                // Pre-validate: every body-inst arg must come from a
                // `Value` parg, an earlier body result, or dominate pinst.
                // Body-def results are filled in during the clone below.
                let body_defs: FxHashSet<Value> = body
                    .iter()
                    .flat_map(|&i| func.dfg.inst_results(i).iter().copied())
                    .map(|v| func.dfg.resolve_aliases(v))
                    .collect();
                let mut ok = true;
                for &i in &body {
                    for &a in func.dfg.inst_args(i) {
                        let a = func.dfg.resolve_aliases(a);
                        if body_defs.contains(&a) {
                            continue;
                        }
                        if let Some(k) = params.iter().position(|&p| p == a) {
                            if !matches!(pargs[k], BlockArg::Value(_)) {
                                ok = false;
                            }
                            continue;
                        }
                        let dom = match func.dfg.value_def(a) {
                            ValueDef::Result(i2, _) => {
                                i2 != pinst && domtree.try_dominates(i2, pinst, &func.layout)
                            }
                            ValueDef::Param(d, _) => domtree.block_dominates(d, pb),
                            _ => false,
                        };
                        if !dom {
                            ok = false;
                        }
                    }
                }
                // And every targ must be a param (edge arg forwards
                // verbatim, markers included), a body result, or dominate.
                if ok {
                    for &v in &targs {
                        if params.contains(&v) || body_defs.contains(&v) {
                            continue;
                        }
                        let dom = match func.dfg.value_def(v) {
                            ValueDef::Result(i2, _) => {
                                i2 != pinst && domtree.try_dominates(i2, pinst, &func.layout)
                            }
                            ValueDef::Param(d, _) => domtree.block_dominates(d, pb),
                            _ => false,
                        };
                        if !dom {
                            ok = false;
                        }
                    }
                }
                if !ok {
                    continue;
                }
                // Substitution before cloning: a body result feeding the
                // jump args is usually a rematerialised constant that an
                // already-valid edge arg also carries (`jump T(-1,...,-1)`)
                // — reuse that value instead of emitting a fresh iconst.
                let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
                for (k, &p) in params.iter().enumerate() {
                    if let BlockArg::Value(v) = pargs[k] {
                        vmap.insert(p, v);
                    }
                }
                // Candidate substitutes must themselves be valid edge args
                // at pinst: Value pargs, or targs that dominate pinst (not
                // b's params or body results).
                let mut cand: Vec<Value> = pargs
                    .iter()
                    .filter_map(|a| match a {
                        BlockArg::Value(v) => Some(*v),
                        _ => None,
                    })
                    .collect();
                for &v in &targs {
                    if !params.contains(&v) && !body_defs.contains(&v) {
                        cand.push(v);
                    }
                }
                // An `iconst` already materialised in pb (before pinst) is
                // also a valid substitute — it dominates the edge.
                for i in func.layout.block_insts(pb) {
                    if i == pinst {
                        break;
                    }
                    if let InstructionData::UnaryImm {
                        opcode: Opcode::Iconst,
                        ..
                    } = func.dfg.insts[i]
                    {
                        cand.extend(func.dfg.inst_results(i).iter().copied());
                    }
                }
                for &i in &body {
                    let subs: Vec<Option<Value>> = func
                        .dfg
                        .inst_results(i)
                        .iter()
                        .map(|&r| {
                            let r = func.dfg.resolve_aliases(r);
                            cand.iter().copied().find(|&c| same_value(func, r, c))
                        })
                        .collect();
                    for (&r, s) in func.dfg.inst_results(i).iter().zip(subs.iter()) {
                        if let &Some(s) = s {
                            vmap.insert(func.dfg.resolve_aliases(r), s);
                        }
                    }
                    if subs.iter().all(|s| s.is_some()) {
                        continue;
                    }
                    let data = func.dfg.insts[i];
                    let ctv = func.dfg.ctrl_typevar(i);
                    let ni = func.dfg.make_inst(data);
                    func.set_srcloc(ni, func.srcloc(i));
                    func.dfg.make_inst_results(ni, ctv);
                    func.layout.insert_inst(ni, pinst);
                    // The clone computes the original's value: facts keyed
                    // on the original carry to it (`Pipe::renames`).
                    for (&nr, &or) in func.dfg.inst_results(ni).iter().zip(func.dfg.inst_results(i).iter()) {
                        renames.push((nr, func.dfg.resolve_aliases(or), true));
                    }
                    let nargs: Vec<Value> = func
                        .dfg
                        .inst_args(ni)
                        .iter()
                        .map(|&a| func.dfg.resolve_aliases(a))
                        .collect();
                    let mut new_args = Vec::with_capacity(nargs.len());
                    for a in nargs {
                        if let Some(&nv) = vmap.get(&a) {
                            new_args.push(nv);
                        } else if let Some(k) = params.iter().position(|&p| p == a) {
                            if let BlockArg::Value(v) = pargs[k] {
                                new_args.push(v);
                            } else {
                                new_args.push(a);
                            }
                        } else {
                            new_args.push(a);
                        }
                    }
                    func.dfg
                        .inst_args_mut(ni)
                        .iter_mut()
                        .zip(new_args)
                        .for_each(|(a, nv)| *a = nv);
                    for ((&o, s), &nr) in func
                        .dfg
                        .inst_results(i)
                        .iter()
                        .zip(subs.iter())
                        .zip(func.dfg.inst_results(ni).iter())
                    {
                        if s.is_none() {
                            vmap.insert(func.dfg.resolve_aliases(o), nr);
                        }
                    }
                }
                let mut new = Vec::with_capacity(targs.len());
                for &v in &targs {
                    if let Some(&nv) = vmap.get(&v) {
                        new.push(BlockArg::Value(nv));
                    } else if let Some(k) = params.iter().position(|&p| p == v) {
                        new.push(pargs[k]);
                    } else {
                        // Already validated to dominate pinst.
                        new.push(BlockArg::Value(v));
                    }
                }
                let nbc = BlockCall::new(t, new, &mut func.dfg.value_lists);
                let dfg = &mut func.dfg;
                dfg.insts[pinst]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[di] =
                    nbc;
                n += 1;
            }
        }
    }
    n
}

/// Retarget edges past forwarder blocks, then delete the ones left without
/// predecessors. Runs to a fixpoint so forwarder chains collapse end to end.
/// Returns edges retargeted plus traps inlined.
pub fn run(func: &mut Function, renames: &mut Vec<(Value, Value, bool)>) -> usize {
    run_with(
        func,
        renames,
        pliron_cfg::env_is("PLIRON_EDGEFWD_BRIFCONST", "1"),
    )
}

/// Same as [`run`] with an explicit `guard_brifconst` flag (used by tests).
pub fn run_with(
    func: &mut Function,
    renames: &mut Vec<(Value, Value, bool)>,
    guard_brifconst: bool,
) -> usize {
    let mut total = inline_trap_tails(func);
    for _ in 0..16 {
        let cfg = ControlFlowGraph::with_function(func);
        let n = bypass_round(func, &cfg, guard_brifconst)
            + remat_round(func, &cfg, renames, guard_brifconst);
        total += n;
        let removed = remove_unreachable_blocks(func);
        if n == 0 && removed == 0 {
            break;
        }
    }
    // Note: privatising `try_call` normal edges to shared trap blocks
    // (`try_call f, ret=shared_trap, [pad]` -> a per-site `trap` block
    // after the call) was tried and rejected: `Function::is_effectively_cold`
    // marks every trap-terminated block cold, so the private traps always
    // sink and the `callq; jmp ud2` stays — the transform only added ~1.2k
    // `ud2` instructions in regex-syntax for ~187 removed jumps.
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_reader::parse_functions;

    fn run_with_brifconst(src: &str, on: bool) -> (usize, Function) {
        let mut f = parse_functions(src).unwrap().remove(0);
        let n = run_with(&mut f, &mut Vec::new(), on);
        (n, f)
    }

    #[test]
    fn brif_crit_const_keeps_arm_forwarder_and_bypasses_jump() {
        // Two `brif` compares jump to `block2` / `block3`, which pass distinct
        // constant tags into multi-pred `block4(i8)`. A `jump` predecessor to
        // `block2` is still bypassed because its edge always executes.
        let src = "\
function %f(i32, i32) -> i8 {
block0(v0: i32, v1: i32):
    v10 = iconst.i8 1
    v11 = iconst.i8 2
    v12 = iconst.i8 7
    v2 = icmp eq v0, v1
    brif v2, block2, block1

block1:
    v3 = icmp slt v0, v1
    brif v3, block3, block5

block5:
    v4 = icmp eq v1, v0
    brif v4, block4(v12), block6

block6:
    v5 = icmp eq v0, v1
    brif v5, block7, block2

block7:
    return v12

block2:
    jump block4(v10)

block3:
    jump block4(v11)

block4(v20: i8):
    return v20
}";
        // Without the guard, `edgefwd` bypasses both `brif` arms into
        // `block4(iconst)`, forcing critical-edge constant moves before `b.eq`.
        let (n_off, f_off) = run_with_brifconst(src, false);
        assert!(n_off >= 3, "expected bypasses without guard, got {n_off}");
        let off_s = f_off.to_string();
        assert!(
            off_s.contains("brif v2, block4("),
            "expected brif bypassed without guard:\n{off_s}"
        );

        // With the guard, the `brif` edges keep their arm forwarders while the
        // empty `block6` jump (`jump block2`) is NOT what we need to test here;
        // add a separate `jump` function below for the unconditional case.
        let (_n_on, f_on) = run_with_brifconst(src, true);
        let on_s = f_on.to_string();
        assert!(
            on_s.contains("brif v2, block2, block1"),
            "brif edge should stay on forwarder block2:\n{on_s}"
        );
        assert!(
            on_s.contains("brif v3, block3, block5"),
            "brif edge should stay on forwarder block3:\n{on_s}"
        );
        assert!(
            !on_s.contains("brif v2, block4(") && !on_s.contains("brif v3, block4("),
            "no brif should carry a forwarded constant to block4:\n{on_s}"
        );

        // An unconditional `jump` predecessor to `block2` still bypasses
        // directly to `block4(v10)` because its edge always executes.
        let src_jmp = "\
function %j(i32, i32) -> i8 {
block0(v0: i32, v1: i32):
    v10 = iconst.i8 1
    v11 = iconst.i8 2
    v2 = icmp eq v0, v1
    brif v2, block2, block1

block1:
    jump block3

block2:
    jump block4(v10)

block3:
    jump block4(v11)

block4(v20: i8):
    return v20
}";
        let (nj, fj) = run_with_brifconst(src_jmp, true);
        assert_eq!(nj, 2, "block1's empty jump bypassed for both edges:\n{fj}");
        let js = fj.to_string();
        assert!(
            js.contains("brif v2, block2, block3"),
            "brif skips empty block1 but keeps const forwarders block2/block3:\n{js}"
        );
        assert!(
            !js.contains("brif v2, block4("),
            "no constant arg placed on brif critical edge:\n{js}"
        );
    }

    #[test]
    fn brif_crit_const_remat_guarded_and_single_pred_allowed() {
        // `block2` materialises `iconst 5` locally and jumps to multi-pred
        // `block4`; `remat_round` must not clone `iconst 5` before the `brif`.
        let src_multi = "\
function %f(i32, i32) -> i8 {
block0(v0: i32, v1: i32):
    v10 = iconst.i8 9
    v2 = icmp eq v0, v1
    brif v2, block2, block3

block2:
    v5 = iconst.i8 5
    jump block4(v5)

block3:
    jump block4(v10)

block4(v20: i8):
    return v20
}";
        let (n_off, _) = run_with_brifconst(src_multi, false);
        assert!(n_off >= 1, "expected remat/bypass without guard");
        let (n_on, f_on) = run_with_brifconst(src_multi, true);
        assert_eq!(n_on, 0, "expected both brif edges kept on forwarders:\n{f_on}");

        // Single-predecessor target: not a critical edge, so bypassing is safe.
        let src_single = "\
function %g(i32, i32) -> i8 {
block0(v0: i32, v1: i32):
    v10 = iconst.i8 5
    v2 = icmp eq v0, v1
    brif v2, block2, block3

block2:
    jump block4(v10)

block3:
    v11 = iconst.i8 0
    return v11

block4(v20: i8):
    return v20
}";
        let (n_on, f_on) = run_with_brifconst(src_single, true);
        assert_eq!(n_on, 1, "single-pred target should still bypass:\n{f_on}");
        assert!(f_on.to_string().contains("brif v2, block4("));
    }
}
