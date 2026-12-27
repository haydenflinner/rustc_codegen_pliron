//! Thread edges through a small merge block whose branch every incoming
//! edge decides with a constant, even when the block stores
//! (`PLIRON_MERGETHREAD=1`, opt-in).
//!
//! lol_html's tag scanner consumes a byte as `Option<u8>` and matches on
//! it; `consume_ch` bumps the position on both paths:
//!
//! ```text
//! block0:   brif (pos < len), block28, block29(0, 0)
//! block28:  ch = load; jump block29(1, ch)
//! block29(flag, ch):  pos1 = pos + 1; store pos1; brif flag, block2, block8
//! block2:   ... uses ch, pos1 ...
//! ```
//!
//! `jumpthread` only threads merges of pure ops, and `taildup`'s escape
//! repair gives up when it cannot order the use-blocks; meanwhile the
//! flag is materialized in both predecessors, tested, and the byte and
//! the input pointer shuffle between registers around it, on every byte
//! a state function's loop consumes.
//!
//! Rule: a block `r` of at most `MAX_INSTS` pure ops and plain stores,
//! ending in `brif` on one of its parameters, whose every incoming edge
//! passes an `iconst` for that parameter, whose two successors are
//! distinct, not `r`, and have `r` as their only predecessor, each
//! selected by at most one incoming edge. Every use of `r`'s values
//! outside `r` must lie in a block one of the successors dominates. Each
//! incoming edge gets a copy of `r`'s body (in place before a `jump`, or
//! in a new block on a `brif` edge) ending in a jump to the successor its
//! constant selects; uses under that successor read the copy's values,
//! and `r` is removed. The stores run once on every path, as before.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};
use rustc_hash::FxHashMap;

/// Non-terminator insts of a merge block copied per edge (`iconst`s free).
const MAX_INSTS: usize = 6;
/// Merges threaded per function (each rebuilds the CFG and dominators).
const MAX_ROUNDS: usize = 16;

fn iconst(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

fn plain_store(op: Opcode) -> bool {
    matches!(op, Opcode::Store | Opcode::Istore8 | Opcode::Istore16 | Opcode::Istore32)
}

/// `v` is defined by the merge block itself — a parameter or one of its
/// instruction results. A backedge passing such a value into the merge is
/// a loop-carried recurrence: copying the merge body into that edge cannot
/// bind the recurrence's input because the definition the input refers to
/// is one of the copies being made, not a value that dominates the edge.
fn defined_in(func: &Function, r: Block, v: Value) -> bool {
    match func.dfg.resolved_value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => func.layout.inst_block(i) == Some(r),
        ValueDef::Param(b, _) => b == r,
        _ => false,
    }
}

/// One incoming edge: the predecessor's terminator, the destination slot,
/// its arguments, and the successor index (0/1) its constant selects.
struct In {
    inst: Inst,
    slot: usize,
    args: Vec<BlockArg>,
    pick: usize,
}

struct Plan {
    r: Block,
    ins: Vec<In>,
    succ: [Block; 2],
}

/// Partial back-edge specialization plan (`PLIRON_MERGETHREAD_BACKEDGE`):
/// clone a small storing merge `r` onto incoming edge(s) whose constants
/// decide a loop back-edge `succ[pick]`, leaving `r` intact for the
/// remaining (exit) edges. When every remaining edge decides `succ[1 - pick]`,
/// `fold_rest` records `Some(1 - pick)` to fold `r`'s `brif` to a `jump`.
struct BackEdgePlan {
    r: Block,
    ins: Vec<In>,
    succ: [Block; 2],
    fold_rest: Option<usize>,
}

/// Maximum back-edges cloned from one merge block (bounds code growth).
const MAX_BACKEDGE_CLONES: usize = 2;

fn def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.resolved_value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(b, _) => Some(b),
        _ => None,
    }
}

/// Plan a partial back-edge specialization of a small storing merge `r`
/// whose `brif` is decided by constant edge arguments on at least one
/// loop back-edge (`dt.block_dominates(succ[pick], pblock)`).
fn plan_backedge(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    r: Block,
    uses: &FxHashMap<Value, Vec<Block>>,
) -> Option<BackEdgePlan> {
    let t = func.layout.last_inst(r)?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { return None };
    let arg = func.dfg.resolve_aliases(arg);
    let succ = [blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists)];
    if succ[0] == succ[1] || succ.contains(&r) || Some(r) == func.layout.entry_block() {
        return None;
    }
    let mut n = 0;
    for i in func.layout.block_insts(r) {
        if i == t {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        let pure = !(op.is_call() || op.can_load() || op.can_trap() || op.other_side_effects() || op.is_branch())
            && (!op.can_store() || plain_store(op));
        if !pure {
            return None;
        }
        if op != Opcode::Iconst {
            n += 1;
        }
    }
    if n > MAX_INSTS {
        return None;
    }

    // Collect all incoming edges of `r`.
    let mut all_edges: Vec<(Block, Inst, usize, Vec<BlockArg>, Option<usize>)> = Vec::new();
    for p in cfg.pred_iter(r) {
        if p.block == r {
            return None;
        }
        let pt = p.inst;
        if !matches!(func.dfg.insts[pt].opcode(), Opcode::Jump | Opcode::Brif) {
            return None;
        }
        let dests = func.dfg.insts[pt].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for (slot, bc) in dests.iter().enumerate() {
            if bc.block(&func.dfg.value_lists) != r {
                continue;
            }
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            let pick = if args.iter().any(|a| matches!(a, BlockArg::Value(v) if defined_in(func, r, *v))) {
                None
            } else {
                decide(func, r, &args, arg, t).map(|c| if c != 0 { 0 } else { 1 })
            };
            all_edges.push((p.block, pt, slot, args, pick));
        }
    }
    if all_edges.len() < 2 {
        return None;
    }

    // Collect defs of `r` and free values read by `r` (body + chosen succ args).
    let mut defs: Vec<Value> = func.dfg.block_params(r).to_vec();
    for i in func.layout.block_insts(r) {
        defs.extend_from_slice(func.dfg.inst_results(i));
    }

    for pick in [0usize, 1] {
        let s = succ[pick];
        let other = succ[1 - pick];
        // Soundness (zero SSA repair): every external use of any value defined
        // in `r` must be dominated by `other` (which the specialized back-edges
        // never enter, and `r` continues to dominate).
        let escapes_ok = defs.iter().all(|&v| {
            uses.get(&v).map(|u| u.as_slice()).unwrap_or(&[]).iter().all(|&ub| {
                ub == r || (dt.block_dominates(r, ub) && dt.block_dominates(other, ub))
            })
        });
        if !escapes_ok {
            continue;
        }

        // Free values read inside `r`'s body or `blocks[pick]`'s arguments.
        let mut free_vals: Vec<Value> = Vec::new();
        for i in func.layout.block_insts(r) {
            if i == t {
                continue;
            }
            for v in func.dfg.inst_values(i) {
                let v = func.dfg.resolve_aliases(v);
                if !defined_in(func, r, v) {
                    free_vals.push(v);
                }
            }
        }
        for a in blocks[pick].args(&func.dfg.value_lists) {
            if let BlockArg::Value(v) = a {
                let v = func.dfg.resolve_aliases(v);
                if !defined_in(func, r, v) {
                    free_vals.push(v);
                }
            }
        }

        let mut ins = Vec::new();
        let mut rest_all_other = true;
        let mut rest_count = 0usize;
        for (pb, pt, slot, args, epick) in &all_edges {
            // `dt.block_dominates(s, *pb)` guarantees `pb -> nb -> s` is a
            // back-edge to a dominating header, so it can never introduce an
            // irreducible loop.
            if *epick == Some(pick)
                && dt.block_dominates(s, *pb)
                && !dt.block_dominates(r, *pb)
                && free_vals
                    .iter()
                    .all(|&v| def_block(func, v).is_some_and(|db| dt.block_dominates(db, *pb)))
            {
                ins.push(In { inst: *pt, slot: *slot, args: args.clone(), pick });
            } else {
                rest_count += 1;
                if *epick != Some(1 - pick) {
                    rest_all_other = false;
                }
            }
        }
        if ins.is_empty() || ins.len() > MAX_BACKEDGE_CLONES || rest_count == 0 {
            continue;
        }
        let fold_rest = rest_all_other.then_some(1 - pick);
        return Some(BackEdgePlan { r, ins, succ, fold_rest });
    }
    None
}

fn apply_backedge(func: &mut Function, p: BackEdgePlan) {
    let r = p.r;
    for e in &p.ins {
        if func.dfg.insts[e.inst].opcode() == Opcode::Jump {
            let (_, bc) = copy_body(func, r, &e.args, e.pick, e.inst);
            let dfg = &mut func.dfg;
            dfg.insts[e.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot] = bc;
        } else {
            let pb = func.layout.inst_block(e.inst).unwrap();
            let nb = func.dfg.make_block();
            func.layout.insert_block_after(nb, pb);
            let j = FuncCursor::new(func).at_bottom(nb).ins().jump(p.succ[e.pick], &[]);
            let (_, bc) = copy_body(func, r, &e.args, e.pick, j);
            let dfg = &mut func.dfg;
            dfg.insts[j].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[0] = bc;
            let into = BlockCall::new(nb, [], &mut dfg.value_lists);
            dfg.insts[e.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot] = into;
        }
    }
    if let Some(other_idx) = p.fold_rest {
        let t = func.layout.last_inst(r).unwrap();
        let InstructionData::Brif { blocks, .. } = func.dfg.insts[t] else { unreachable!() };
        let destination = blocks[other_idx];
        func.dfg.insts[t] = InstructionData::Jump {
            opcode: Opcode::Jump,
            destination,
        };
    }
}

fn plan(func: &Function, cfg: &ControlFlowGraph, dt: &DominatorTree, r: Block, uses: &FxHashMap<Value, Vec<Block>>, eval: bool) -> Option<Plan> {
    let t = func.layout.last_inst(r)?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { return None };
    let arg = func.dfg.resolve_aliases(arg);
    // `PLIRON_MERGETHREAD_EVAL=1`: the branch may test a value `r`
    // computes from its parameters (foldhash's sponge: `len + 64 >= 129`
    // with `len` a constant on every edge); each edge's constants are
    // evaluated through `r`'s body.
    let k = func.dfg.block_params(r).iter().position(|&p| p == arg);
    if k.is_none() && !eval {
        return None;
    }
    let succ = [blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists)];
    if succ[0] == succ[1] || succ.contains(&r) || Some(r) == func.layout.entry_block() {
        return None;
    }
    let mut n = 0;
    for i in func.layout.block_insts(r) {
        if i == t {
            continue;
        }
        let op = func.dfg.insts[i].opcode();
        let pure = !(op.is_call() || op.can_load() || op.can_trap() || op.other_side_effects() || op.is_branch())
            && (!op.can_store() || plain_store(op));
        if !pure {
            return None;
        }
        if op != Opcode::Iconst {
            n += 1;
        }
    }
    if n > MAX_INSTS {
        return None;
    }
    // Each successor's only predecessor is `r`.
    for &s in &succ {
        let mut ps = cfg.pred_iter(s);
        match (ps.next(), ps.next()) {
            (Some(p), None) if p.block == r => {}
            _ => return None,
        }
    }
    // Incoming edges, each deciding the branch with a constant.
    let mut ins = Vec::new();
    let mut picked = [0usize; 2];
    for p in cfg.pred_iter(r) {
        if p.block == r {
            return None;
        }
        let pt = p.inst;
        if !matches!(func.dfg.insts[pt].opcode(), Opcode::Jump | Opcode::Brif) {
            return None;
        }
        let dests = func.dfg.insts[pt].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        for (slot, bc) in dests.iter().enumerate() {
            if bc.block(&func.dfg.value_lists) != r {
                continue;
            }
            let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
            if args.iter().any(|a| matches!(a, BlockArg::Value(v) if defined_in(func, r, *v))) {
                return None;
            }
            let c = match k {
                Some(k) => match args.get(k) {
                    Some(BlockArg::Value(v)) => iconst(func, *v)?,
                    _ => return None,
                },
                None => decide(func, r, &args, arg, t)? as i64,
            };
            let pick = if c != 0 { 0 } else { 1 };
            picked[pick] += 1;
            if picked[pick] > 1 {
                return None;
            }
            ins.push(In { inst: pt, slot, args, pick });
        }
    }
    if ins.is_empty() {
        return None;
    }
    // Every use of r's values outside r lies under one successor.
    let mut defs: Vec<Value> = func.dfg.block_params(r).to_vec();
    for i in func.layout.block_insts(r) {
        defs.extend_from_slice(func.dfg.inst_results(i));
    }
    for v in defs {
        for &b in uses.get(&v).map(|u| u.as_slice()).unwrap_or(&[]) {
            if b != r && !succ.iter().any(|&s| dt.block_dominates(s, b)) {
                return None;
            }
        }
    }
    Some(Plan { r, ins, succ })
}

/// `r`'s branch condition `arg` on an edge passing `args`: `r`'s body
/// evaluated with the constant arguments bound to its parameters.
fn decide(func: &Function, r: Block, args: &[BlockArg], arg: Value, t: Inst) -> Option<u64> {
    let mut env: FxHashMap<Value, u64> = FxHashMap::default();
    for (&p, a) in func.dfg.block_params(r).iter().zip(args) {
        if let BlockArg::Value(v) = a
            && let Some(c) = crate::jumpthread::known(func, &env, *v)
        {
            env.insert(p, c);
        }
    }
    for i in func.layout.block_insts(r) {
        if i == t {
            break;
        }
        let rs = func.dfg.inst_results(i);
        if rs.len() != 1 || func.dfg.insts[i].opcode().can_store() {
            continue;
        }
        if let Some(c) = crate::jumpthread::eval(func, &env, &|_| false, &|_| None, i) {
            env.insert(rs[0], c);
        }
    }
    crate::jumpthread::known(func, &env, arg).map(|c| u64::from(c != 0))
}

/// Copy `r`'s body before `at`, params bound to `args`; returns the map of
/// `r`'s values to the copies' and the successor call it ends in.
fn copy_body(func: &mut Function, r: Block, args: &[BlockArg], pick: usize, at: Inst) -> (FxHashMap<Value, Value>, BlockCall) {
    let mut map: FxHashMap<Value, Value> = FxHashMap::default();
    for (&p, a) in func.dfg.block_params(r).to_vec().iter().zip(args) {
        if let BlockArg::Value(v) = a {
            map.insert(p, *v);
        }
    }
    let t = func.layout.last_inst(r).unwrap();
    let body: Vec<Inst> = func.layout.block_insts(r).filter(|&i| i != t).collect();
    for i in body {
        let ni = func.dfg.clone_inst(i);
        func.set_srcloc(ni, func.srcloc(i));
        let vals: Vec<Value> = func.dfg.inst_values(ni).map(|v| {
            let v = func.dfg.resolve_aliases(v);
            *map.get(&v).unwrap_or(&v)
        }).collect();
        func.dfg.overwrite_inst_values(ni, vals.into_iter());
        func.layout.insert_inst(ni, at);
        let olds: Vec<Value> = func.dfg.inst_results(i).to_vec();
        let news: Vec<Value> = func.dfg.inst_results(ni).to_vec();
        for (o, n) in olds.into_iter().zip(news) {
            map.insert(o, n);
        }
    }
    let InstructionData::Brif { blocks, .. } = func.dfg.insts[t] else { unreachable!() };
    let bc = blocks[pick];
    let dest = bc.block(&func.dfg.value_lists);
    let nargs: Vec<BlockArg> = bc
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => {
                let v = func.dfg.resolve_aliases(v);
                BlockArg::Value(*map.get(&v).unwrap_or(&v))
            }
            other => other,
        })
        .collect();
    (map, BlockCall::new(dest, nargs, &mut func.dfg.value_lists))
}

fn apply(func: &mut Function, dt: &DominatorTree, p: Plan, uses_at: &FxHashMap<Value, Vec<Inst>>) {
    let r = p.r;
    let mut maps: [Option<FxHashMap<Value, Value>>; 2] = [None, None];
    for e in &p.ins {
        if func.dfg.insts[e.inst].opcode() == Opcode::Jump {
            let (map, bc) = copy_body(func, r, &e.args, e.pick, e.inst);
            let dfg = &mut func.dfg;
            dfg.insts[e.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot] = bc;
            maps[e.pick] = Some(map);
        } else {
            // A `brif` edge: the copy goes in a block of its own.
            let pb = func.layout.inst_block(e.inst).unwrap();
            let nb = func.dfg.make_block();
            func.layout.insert_block_after(nb, pb);
            let j = FuncCursor::new(func).at_bottom(nb).ins().jump(p.succ[e.pick], &[]);
            let (map, bc) = copy_body(func, r, &e.args, e.pick, j);
            let dfg = &mut func.dfg;
            dfg.insts[j].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[0] = bc;
            let into = BlockCall::new(nb, [], &mut dfg.value_lists);
            dfg.insts[e.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot] = into;
            maps[e.pick] = Some(map);
        }
    }
    // Uses under each successor read that successor's copy.
    for (s, map) in p.succ.iter().zip(&maps) {
        let Some(map) = map else { continue };
        for (&v, &nv) in map {
            for &u in uses_at.get(&v).map(|x| x.as_slice()).unwrap_or(&[]) {
                let Some(ub) = func.layout.inst_block(u) else { continue };
                if ub == r || !dt.block_dominates(*s, ub) {
                    continue;
                }
                let vals: Vec<Value> = func.dfg.inst_values(u).map(|x| if func.dfg.resolve_aliases(x) == v { nv } else { x }).collect();
                func.dfg.overwrite_inst_values(u, vals.into_iter());
            }
        }
    }
    // `r` has no predecessor left.
    while let Some(i) = func.layout.first_inst(r) {
        func.layout.remove_inst(i);
    }
    func.layout.remove_block(r);
}

pub fn run(func: &mut Function) -> usize {
    static EVAL: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_MERGETHREAD_EVAL", "1"));
    run_with(func, *EVAL)
}

/// `run`, with `eval` choosing whether a branch on a value the merge
/// computes from its parameters is threaded too.
pub fn run_with(func: &mut Function, eval: bool) -> usize {
    static BACKEDGE: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_MERGETHREAD_BACKEDGE", "1"));
    let allow_backedge = *BACKEDGE;
    let mut n = 0;
    for _ in 0..MAX_ROUNDS {
        // Terminator-only pre-check: both `plan` and `plan_backedge`
        // require a non-entry block ending in `Brif` to two distinct
        // successors neither of which is `b` (and when `!eval && !allow_backedge`,
        // the branch condition must be one of `b`'s block params).
        let entry = func.layout.entry_block();
        let has_cand = func.layout.blocks().any(|b| {
            if Some(b) == entry {
                return false;
            }
            let Some(t) = func.layout.last_inst(b) else {
                return false;
            };
            let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
                return false;
            };
            let s0 = blocks[0].block(&func.dfg.value_lists);
            let s1 = blocks[1].block(&func.dfg.value_lists);
            if s0 == s1 || s0 == b || s1 == b {
                return false;
            }
            if eval || allow_backedge {
                return true;
            }
            let arg = func.dfg.resolve_aliases(arg);
            func.dfg.block_params(b).contains(&arg)
        });
        if !has_cand {
            break;
        }
        let cfg = ControlFlowGraph::with_function(func);
        let dt = DominatorTree::with_function(func, &cfg);
        // Uses by value (blocks only for planning; `uses_at` is built
        // lazily only when a `Plan` succeeds — ~0.1% of calls).
        let mut uses: FxHashMap<Value, Vec<Block>> = FxHashMap::default();
        for b in func.layout.blocks() {
            for i in func.layout.block_insts(b) {
                for v in func.dfg.inst_values(i) {
                    let v = func.dfg.resolve_aliases(v);
                    uses.entry(v).or_default().push(b);
                }
            }
        }
        if let Some(p) = func
            .layout
            .blocks()
            .filter(|&b| dt.is_reachable(b))
            .find_map(|b| plan(func, &cfg, &dt, b, &uses, eval))
        {
            if !pliron_cfg::bisect("mergethread") {
                break;
            }
            let mut uses_at: FxHashMap<Value, Vec<Inst>> = FxHashMap::default();
            for b in func.layout.blocks() {
                for i in func.layout.block_insts(b) {
                    for v in func.dfg.inst_values(i) {
                        let v = func.dfg.resolve_aliases(v);
                        uses_at.entry(v).or_default().push(i);
                    }
                }
            }
            apply(func, &dt, p, &uses_at);
            // A successor no edge picked is unreachable and may still use the
            // removed merge's values.
            crate::jumpthread::remove_unreachable_blocks(func);
            n += 1;
            continue;
        }
        if allow_backedge {
            if let Some(bp) = func
                .layout
                .blocks()
                .filter(|&b| dt.is_reachable(b))
                .find_map(|b| plan_backedge(func, &cfg, &dt, b, &uses))
            {
                if !pliron_cfg::bisect("mergethread") {
                    break;
                }
                apply_backedge(func, bp);
                crate::jumpthread::remove_unreachable_blocks(func);
                n += 1;
                continue;
            }
        }
        break;
    }
    n
}
