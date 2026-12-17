//! Equality chains against constants → a balanced search tree
//! (`PLIRON_EQTREE=1`, opt-in).
//!
//! `matches!(x, A | B | C | ..)` and `match x { A => .., B => .., .. }` over
//! sparse constants arrive as a chain of blocks, each `c = icmp eq x, K;
//! brif c, hit, next`. LLVM's SimplifyCFG turns such a chain into a switch
//! and lowers a sparse switch as a binary search on the value. lol_html's
//! `TreeBuilderSimulator::get_feedback_for_start_tag` tests a `LocalName`
//! hash against a dozen 64-bit constants (two or three instructions to
//! build each): LLVM ~4 compares per call, ours 12.
//!
//! Rule: a maximal chain of blocks, each holding only constants, one
//! `icmp eq|ne x, K` (`x` the same value throughout, `K` an `iconst`) and
//! a `brif` on it; the fall-through side of each test is the next chain
//! block, which has the chain as its only predecessor and no params. At
//! least `MIN_CASES` distinct constants. The arguments passed to the hit
//! targets must be defined outside the chain (they then dominate every
//! new block), and no value defined inside the chain may be used outside
//! its own block — the rewrite deletes every chain instruction, so an
//! escaping def (a test block's `icmp` or `iconst` re-used by its hit arm
//! or the default) would leave a use pointing at a detached instruction.
//! A repeated constant keeps its first hit (the later test
//! can never fire). The chain head is rewritten as the root of a tree:
//! `x u< K_mid` splits the sorted constants, leaves of at most `LEAF`
//! constants test them in turn and fall through to the chain's default.
//! Exactly one constant can equal `x`, so the order of tests does not
//! matter.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

const MIN_CASES: usize = 6;
const LEAF: usize = 3;
const MAX_CASES: usize = 256;
/// `PLIRON_EQTREE_WIDE`: largest `br_table` span the wide walk emits.
const WIDE_MAX_SPAN: u64 = 256;
const WIDE_MAX_HOPS: usize = 64;

fn peel_param(func: &Function, cfg: Option<&ControlFlowGraph>, mut v: Value) -> Value {
    let Some(cfg) = cfg else {
        return func.dfg.resolve_aliases(v);
    };
    for _ in 0..4 {
        v = func.dfg.resolve_aliases(v);
        let ValueDef::Param(blk, k) = func.dfg.value_def(v) else {
            return v;
        };
        let mut preds = cfg.pred_iter(blk);
        let (Some(pred), None) = (preds.next(), preds.next()) else {
            return v;
        };
        let mut found = None;
        for bc in func.dfg.insts[pred.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if bc.block(&func.dfg.value_lists) == blk {
                if found.is_some() {
                    return v;
                }
                found = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value());
            }
        }
        let Some(nv) = found else {
            return v;
        };
        v = nv;
    }
    func.dfg.resolve_aliases(v)
}

fn iconst(func: &Function, cfg: Option<&ControlFlowGraph>, v: Value) -> Option<i64> {
    let v = peel_param(func, cfg, v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

fn direct_iconst(func: &Function, v: Value) -> Option<(Type, i64)> {
    let v = func.dfg.resolve_aliases(v);
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
            Some((func.dfg.value_type(v), imm.bits()))
        }
        _ => None,
    }
}

/// One chain link: `x == k` goes to `hit` (with `args`), else to `next` (with `next_args`).
struct Link {
    k: i64,
    hit: Block,
    args: Vec<BlockArg>,
    next: Block,
    next_args: Vec<BlockArg>,
    t: Inst,
}

/// `b` as a chain link on `x` (any `x` when `None`). When `allow_prefix` is
/// true (`b` is the chain head, which stays in place), prefix instructions in
/// `b` before `t` are allowed and preserved; when `ext_cmp` is true, `ci` may
/// live in an earlier dominating block (GVN-shared compare).
fn link(
    func: &Function,
    cfg: Option<&ControlFlowGraph>,
    b: Block,
    x: Option<Value>,
    allow_prefix: bool,
    ext_cmp: bool,
) -> Option<(Value, Link)> {
    let t = func.layout.last_inst(b)?;
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { return None };
    let c = func.dfg.resolve_aliases(arg);
    let ci = func.dfg.value_def(c).inst()?;
    if !ext_cmp && func.layout.inst_block(ci) != Some(b) {
        return None;
    }
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else { return None };
    if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
        return None;
    }
    let (a0, a1) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
    let (v, k) = match (iconst(func, cfg, a0), iconst(func, cfg, a1)) {
        (None, Some(k)) => (a0, k),
        (Some(k), None) => (a1, k),
        _ => return None,
    };
    if x.is_some_and(|x| x != v) {
        return None;
    }
    if !allow_prefix {
        // Tail blocks are removed: only constants, the compare and the branch.
        for i in func.layout.block_insts(b) {
            if i == t || i == ci {
                continue;
            }
            if func.dfg.insts[i].opcode() != Opcode::Iconst {
                return None;
            }
        }
    }
    let (then_bc, else_bc) = (blocks[0], blocks[1]);
    let (hit_bc, next_bc) = if cond == IntCC::Equal { (then_bc, else_bc) } else { (else_bc, then_bc) };
    let next = next_bc.block(&func.dfg.value_lists);
    if !ext_cmp && next_bc.args(&func.dfg.value_lists).next().is_some() {
        return None;
    }
    let hit_args: Vec<BlockArg> = hit_bc.args(&func.dfg.value_lists).collect();
    let next_args: Vec<BlockArg> = next_bc.args(&func.dfg.value_lists).collect();
    if hit_args.iter().chain(&next_args).any(|a| !matches!(a, BlockArg::Value(_))) {
        return None;
    }
    Some((
        v,
        Link {
            k,
            hit: hit_bc.block(&func.dfg.value_lists),
            args: hit_args,
            next,
            next_args,
            t,
        },
    ))
}

pub fn run(func: &mut Function) -> usize {
    run_with_target(func, &pliron_cfg::target::Target::host())
}

pub fn run_with_target(func: &mut Function, target: &pliron_cfg::target::Target) -> usize {
    run_with_opts(
        func,
        target,
        pliron_cfg::env_is("PLIRON_EQTREE_TABLE", "1"),
    )
}

pub fn run_with_opts(
    func: &mut Function,
    target: &pliron_cfg::target::Target,
    table_on: bool,
) -> usize {
    let cfg = ControlFlowGraph::with_function(func);
    let single_pred = |b: Block, p: Block| -> bool {
        let mut it = cfg.pred_iter(b);
        matches!((it.next(), it.next()), (Some(q), None) if q.block == p)
    };
    // Map each instruction to the external blocks (`ub != def_block`) that use
    // its result. Total pushed entries across the map is bounded by total
    // instruction operands in `func` (strictly O(N)). Uses inside removed
    // blocks of the *same* chain do not escape when `table_on`.
    let mut ext_users: FxHashMap<Inst, Vec<Block>> = FxHashMap::default();
    // Same for block params: a param of a removed spine block used by a
    // surviving block dangles once the spine leaves (the wide walk's
    // env resolution makes these common — splink turns chain values
    // into params).
    let mut param_users: FxHashMap<Value, Vec<Block>> = FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                let rv = func.dfg.resolve_aliases(v);
                match func.dfg.value_def(rv) {
                    ValueDef::Result(d, _) => {
                        if func.layout.inst_block(d) != Some(b) {
                            ext_users.entry(d).or_default().push(b);
                        }
                    }
                    ValueDef::Param(pb, _) => {
                        if pb != b {
                            param_users.entry(rv).or_default().push(b);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let cfg_opt = table_on.then_some(&cfg);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut taken: FxHashSet<Block> = FxHashSet::default();
    let mut plans: Vec<(
        Block,
        Value,
        Vec<Link>,
        Block,
        Vec<BlockArg>,
        Inst,
        FxHashSet<Block>,
    )> = Vec::new();
    for &b in &blocks {
        if taken.contains(&b) {
            continue;
        }
        let Some((x, first)) = link(func, cfg_opt, b, None, table_on, table_on) else {
            continue;
        };
        let head_t = first.t;
        let mut members = vec![b];
        let mut links = vec![first];
        loop {
            if !links.last().unwrap().next_args.is_empty() {
                break;
            }
            let nb = links.last().unwrap().next;
            if links.len() >= MAX_CASES
                || members.contains(&nb)
                || !func.dfg.block_params(nb).is_empty()
                || !single_pred(nb, *members.last().unwrap())
            {
                break;
            }
            let Some((_, l)) = link(func, cfg_opt, nb, Some(x), false, table_on) else {
                break;
            };
            members.push(nb);
            links.push(l);
        }
        let default = links.last().unwrap().next;
        let default_args = links.last().unwrap().next_args.clone();
        if links.len() < MIN_CASES || members.contains(&default) {
            continue;
        }
        let mset: FxHashSet<Block> = members.iter().copied().collect();
        let escapes_chain = |inst: Inst| -> bool {
            ext_users.get(&inst).is_some_and(|ubs| {
                if table_on {
                    ubs.iter().any(|ub| !mset.contains(ub))
                } else {
                    !ubs.is_empty()
                }
            })
        };
        let head_esc = if table_on {
            escapes_chain(head_t)
        } else {
            func.layout.block_insts(b).any(escapes_chain)
        };
        if head_esc
            || members[1..]
                .iter()
                .any(|&m| func.layout.block_insts(m).any(escapes_chain))
        {
            continue;
        }
        // Distinct constants, first hit kept.
        let mut seen = FxHashSet::default();
        links.retain(|l| seen.insert(l.k));
        if links.len() < MIN_CASES {
            continue;
        }
        // `x` and every surviving hit/default argument must come from outside
        // the removed tail blocks (local `iconst`s in `members[1..]` are
        // rematerialized in `head` when `table_on`).
        let inside_non_const = |v: Value, allow_const: bool| -> bool {
            let v = func.dfg.resolve_aliases(v);
            if allow_const && table_on && direct_iconst(func, v).is_some() {
                return false;
            }
            match func.dfg.value_def(v).inst() {
                Some(i) => {
                    if table_on && func.layout.inst_block(i) == Some(b) {
                        i == head_t
                    } else {
                        func.layout.inst_block(i).is_some_and(|ib| mset.contains(&ib))
                    }
                }
                None => match func.dfg.value_def(v) {
                    ValueDef::Param(pb, _) => pb != b && mset.contains(&pb),
                    _ => false,
                },
            }
        };
        if inside_non_const(x, false)
            || default_args
                .iter()
                .any(|a| !matches!(a, BlockArg::Value(v) if !inside_non_const(*v, true)))
            || links.iter().any(|l| {
                l.args
                    .iter()
                    .any(|a| !matches!(a, BlockArg::Value(v) if !inside_non_const(*v, true)))
            })
        {
            continue;
        }
        for &m in &members {
            taken.insert(m);
        }
        plans.push((b, x, links, default, default_args, head_t, mset));
    }
    // Chains the strict walker cannot see: compare blocks separated by
    // param-carrying single-`jump` forwarders, with unsigned range arms
    // (`ule`/`uge`) mixed into the `eq` tests — how rustc MIR's
    // guard-block `switchInt`s arrive (toml's `match b { 0..=8 | 9 | 10
    // | 92 | 127 }` escape dispatch). `PLIRON_EQTREE_WIDE` converts the
    // dense window of such a chain to a `br_table` and re-emits the
    // out-of-window tests as a residual chain — LLVM's exact split.
    let mut wide_plans: Vec<WidePlan> = Vec::new();
    if table_on && pliron_cfg::env_is("PLIRON_EQTREE_WIDE", "1") {
        // A plan's `removed` or kept (`shared`) tail must not intersect
        // any earlier plan's rewrite region — plans emit after all
        // collects, so a block deleted by another plan would leave this
        // plan's residual/tail edges dangling — nor may this plan remove
        // a block an earlier plan keeps.
        let mut removed_all: FxHashSet<Block> = FxHashSet::default();
        let mut shared_all: FxHashSet<Block> = FxHashSet::default();
        for &b in &blocks {
            if taken.contains(&b) {
                continue;
            }
            if let Some(p) = collect_wide(func, &cfg, b, &ext_users, &param_users) {
                if p.removed
                    .iter()
                    .chain(p.shared.iter())
                    .any(|m| taken.contains(m) || shared_all.contains(m))
                {
                    continue;
                }
                for &m in &p.removed {
                    removed_all.insert(m);
                    taken.insert(m);
                }
                for &m in &p.shared {
                    shared_all.insert(m);
                }
                wide_plans.push(p);
            }
        }
    }
    let mut n = 0;
    for (head, x, mut links, default, mut default_args, head_t, mset) in plans {
        if !pliron_cfg::bisect("eqtree") {
            continue;
        }
        let ty = func.dfg.value_type(x);
        let bits = ty.bits();
        let norm = |k: i64| -> u64 { if bits >= 64 { k as u64 } else { (k as u64) & ((1u64 << bits) - 1) } };
        links.sort_by_key(|l| norm(l.k));
        // Strip `head`'s terminator (leaving any prefix instructions in `head`
        // intact when `table_on`, or clearing `head` in legacy mode).
        if table_on {
            func.layout.remove_inst(head_t);
            // Rematerialize any `iconst` branch args that lived in removed tail blocks.
            let mut remat = |args: &mut [BlockArg]| {
                for a in args {
                    if let BlockArg::Value(v) = *a {
                        let rv = func.dfg.resolve_aliases(v);
                        let in_tail = func
                            .dfg
                            .value_def(rv)
                            .inst()
                            .and_then(|i| func.layout.inst_block(i))
                            .is_some_and(|ib| ib != head && taken.contains(&ib));
                        if in_tail && let Some((cty, imm)) = direct_iconst(func, rv) {
                            let nv = FuncCursor::new(func).at_bottom(head).ins().iconst(cty, imm);
                            *a = BlockArg::Value(nv);
                        }
                    }
                }
            };
            remat(&mut default_args);
            for l in &mut links {
                remat(&mut l.args);
            }
            // The stripped terminator was the only surviving user of the
            // compare and constants that fed it; sweep them (and any dead
            // insts feeding only them) out of `head`.
            let mut keep = vec![x];
            keep.extend(default_args.iter().chain(links.iter().flat_map(|l| l.args.iter())).filter_map(
                |a| match a {
                    BlockArg::Value(v) => Some(*v),
                    _ => None,
                },
            ));
            sweep_head_dead(func, head, &ext_users, &mset, &keep);
        } else {
            while let Some(i) = func.layout.first_inst(head) {
                func.layout.remove_inst(i);
            }
        }
        if table_on
            && !target.opt_size
            && emit_dense_table(func, head, x, ty, &links, default, &default_args, norm)
        {
            n += 1;
            continue;
        }
        emit(func, head, x, ty, &links, default, &default_args, norm);
        n += 1;
    }
    for mut p in wide_plans {
        if !pliron_cfg::bisect("eqtree") {
            continue;
        }
        func.layout.remove_inst(p.head_t);
        remat_tail_args(func, p.head, &mut p.default_args);
        if let Some((_, targs)) = &mut p.tail {
            remat_tail_args(func, p.head, targs);
        }
        for l in &mut p.links {
            remat_tail_args(func, p.head, &mut l.args);
        }
        let mut keep = vec![p.x];
        keep.extend(
            p.default_args
                .iter()
                .chain(
                    p.tail
                        .as_ref()
                        .map(|(_, a)| a.as_slice())
                        .unwrap_or(&[])
                        .iter(),
                )
                .chain(p.links.iter().flat_map(|l| l.args.iter()))
                .filter_map(|a| match a {
                    BlockArg::Value(v) => Some(*v),
                    _ => None,
                }),
        );
        sweep_head_dead(func, p.head, &ext_users, &p.removed, &keep);
        emit_wide(func, &p);
        n += 1;
    }
    if n > 0 {
        crate::jumpthread::remove_unreachable_blocks(func);
    }
    n
}

/// Drop `head`'s dead tail-feeders after its old terminator was
/// stripped: the compare and constants that fed it have no other
/// surviving user. `keep` holds the values the rewrite's new code
/// references (`x` plus the emitted branch args, post-remat); only
/// trivially removable opcodes are candidates.
fn sweep_head_dead(
    func: &mut Function,
    head: Block,
    ext_users: &FxHashMap<Inst, Vec<Block>>,
    dead_blocks: &FxHashSet<Block>,
    keep: &[Value],
) {
    let insts: Vec<Inst> = func.layout.block_insts(head).collect();
    let inset: FxHashSet<Inst> = insts.iter().copied().collect();
    let deadable: FxHashSet<Inst> = insts
        .iter()
        .copied()
        .filter(|&i| {
            matches!(
                func.dfg.insts[i].opcode(),
                Opcode::Iconst | Opcode::F32const | Opcode::F64const | Opcode::Icmp | Opcode::Fcmp
            )
        })
        .collect();
    let mut needed: FxHashSet<Inst> = FxHashSet::default();
    for &i in &insts {
        if !deadable.contains(&i)
            || ext_users
                .get(&i)
                .is_some_and(|ubs| ubs.iter().any(|&ub| !dead_blocks.contains(&ub)))
        {
            needed.insert(i);
        }
    }
    for &v in keep {
        if let Some(d) = func.dfg.resolved_value_def(v).inst()
            && inset.contains(&d)
        {
            needed.insert(d);
        }
    }
    loop {
        let mut changed = false;
        for &i in &insts {
            if !needed.contains(&i) {
                continue;
            }
            for v in func.dfg.inst_values(i).collect::<Vec<_>>() {
                if let Some(d) = func.dfg.resolved_value_def(v).inst()
                    && inset.contains(&d)
                    && needed.insert(d)
                {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    for i in insts {
        if deadable.contains(&i) && !needed.contains(&i) {
            func.layout.remove_inst(i);
        }
    }
}

/// Rematerialize `iconst` branch args defined outside `head` into fresh
/// `iconst`s at its bottom (which dominates the rewrite); a duplicated
/// upstream constant is harmless.
fn remat_tail_args(func: &mut Function, head: Block, args: &mut [BlockArg]) {
    for a in args {
        if let BlockArg::Value(v) = *a {
            let rv = func.dfg.resolve_aliases(v);
            let outside = func
                .dfg
                .value_def(rv)
                .inst()
                .and_then(|i| func.layout.inst_block(i))
                .is_some_and(|ib| ib != head);
            if outside && let Some((cty, imm)) = direct_iconst(func, rv) {
                let nv = FuncCursor::new(func).at_bottom(head).ins().iconst(cty, imm);
                *a = BlockArg::Value(nv);
            }
        }
    }
}

/// Emit a single `br_table` when `links` (sorted, distinct, `>= MIN_CASES`)
/// spans at most 64 values with >= 40% density.
#[allow(clippy::too_many_arguments)]
fn emit_dense_table(
    func: &mut Function,
    at: Block,
    x: Value,
    ty: Type,
    links: &[Link],
    default: Block,
    default_args: &[BlockArg],
    norm: impl Fn(i64) -> u64 + Copy,
) -> bool {
    use cranelift_codegen::ir::{BlockCall, JumpTableData, types};

    if links.len() < MIN_CASES || !ty.is_int() || ty.bits() == 0 || ty.bits() > 64 {
        return false;
    }
    let lo = norm(links[0].k);
    let hi = norm(links.last().unwrap().k);
    let span_m1 = hi.wrapping_sub(lo);
    if hi < lo || span_m1 >= 64 {
        return false;
    }
    let span = (span_m1 + 1) as usize;
    if links.len() * 5 < span * 2 {
        return false;
    }
    let idx = {
        let mut pos = FuncCursor::new(func).at_bottom(at);
        if lo == 0 {
            x
        } else {
            let imm_lo = if ty.bits() < 64 {
                (lo & ((1u64 << ty.bits()) - 1)) as i64
            } else {
                lo as i64
            };
            let klo = pos.ins().iconst(ty, imm_lo);
            pos.ins().isub(x, klo)
        }
    };
    let (tbl_blk, idx32) = if ty.bits() > 32 {
        let ok = func.dfg.make_block();
        func.layout.insert_block_after(ok, at);
        {
            let mut pos = FuncCursor::new(func).at_bottom(at);
            let max_k = pos.ins().iconst(ty, span_m1 as i64);
            let oob = pos.ins().icmp(IntCC::UnsignedGreaterThan, idx, max_k);
            pos.ins().brif(oob, default, default_args, ok, &[]);
        }
        let idx32 = FuncCursor::new(func).at_bottom(ok).ins().ireduce(types::I32, idx);
        (ok, idx32)
    } else if ty.bits() < 32 {
        let idx32 = FuncCursor::new(func).at_bottom(at).ins().uextend(types::I32, idx);
        (at, idx32)
    } else {
        (at, idx)
    };
    let mut targets: Vec<(Block, &[BlockArg])> = vec![(default, default_args); span];
    for l in links {
        targets[(norm(l.k) - lo) as usize] = (l.hit, &l.args);
    }
    let jt = {
        let pool = &mut func.dfg.value_lists;
        let def_bc = BlockCall::new(default, default_args.iter().copied(), pool);
        let entries: Vec<BlockCall> = targets
            .into_iter()
            .map(|(b, args)| BlockCall::new(b, args.iter().copied(), pool))
            .collect();
        func.create_jump_table(JumpTableData::new(def_bc, &entries))
    };
    FuncCursor::new(func).at_bottom(tbl_blk).ins().br_table(idx32, jt);
    true
}

/// Fill `at` with a balanced search tree testing `x` against `links` (sorted).
#[allow(clippy::too_many_arguments)]
fn emit(
    func: &mut Function,
    at: Block,
    x: Value,
    ty: Type,
    links: &[Link],
    default: Block,
    default_args: &[BlockArg],
    norm: impl Fn(i64) -> u64 + Copy,
) {
    if links.len() <= LEAF {
        // Linear tests; each miss falls to the next block, the last to
        // the default.
        let mut cur = at;
        for (j, l) in links.iter().enumerate() {
            let next = if j + 1 == links.len() {
                None
            } else {
                let nb = func.dfg.make_block();
                func.layout.insert_block_after(nb, cur);
                Some(nb)
            };
            let mut pos = FuncCursor::new(func).at_bottom(cur);
            let imm_k = if ty.bits() < 64 {
                ((l.k as u64) & ((1u64 << ty.bits()) - 1)) as i64
            } else {
                l.k
            };
            let k = pos.ins().iconst(ty, imm_k);
            let c = pos.ins().icmp(IntCC::Equal, x, k);
            let (miss, margs): (Block, &[BlockArg]) = match next {
                Some(nb) => (nb, &[]),
                None => (default, default_args),
            };
            pos.ins().brif(c, l.hit, &l.args, miss, margs);
            if let Some(nb) = next {
                cur = nb;
            }
        }
        return;
    }
    let mid = links.len() / 2;
    let lo = func.dfg.make_block();
    let hi = func.dfg.make_block();
    func.layout.insert_block_after(lo, at);
    func.layout.insert_block_after(hi, lo);
    let mut pos = FuncCursor::new(func).at_bottom(at);
    let imm_k = if ty.bits() < 64 {
        ((links[mid].k as u64) & ((1u64 << ty.bits()) - 1)) as i64
    } else {
        links[mid].k
    };
    let k = pos.ins().iconst(ty, imm_k);
    let c = pos.ins().icmp(IntCC::UnsignedLessThan, x, k);
    pos.ins().brif(c, lo, &[], hi, &[]);
    let _ = norm(links[mid].k);
    emit(func, lo, x, ty, &links[..mid], default, default_args, norm);
    emit(func, hi, x, ty, &links[mid..], default, default_args, norm);
}

// ---------------- windowed tables across forwarders ----------------
//
// `PLIRON_EQTREE_WIDE=1` (needs `PLIRON_EQTREE_TABLE` machinery). rustc
// MIR lowers `match b { 0..=8 | 9 | 10 | 92 | 127 }` to guard-block
// `switchInt`s, which arrive as compare chains whose compare blocks are
// separated by single-`jump` forwarder blocks carrying block args; the
// strict walker above stops at the first arg or param. The wide walk
// crosses forwarders while they are single-pred and pure (`iconst`s +
// `jump`), tracking a block-param → arg environment so later compares
// and hit/default args resolve through it. `ule`/`uge` (and `ult`/`ugt`
// via ±1) count as interval tests alongside `eq` points. A contiguous
// window covering enough distinct case values becomes one `br_table`
// with first-match fill; every test reaching outside the window
// re-emits as a residual compare after the table, in chain order —
// LLVM's exact split for the toml escape dispatch: a table over the
// dense range, then `==92`, `==127` on the miss path.

/// One wide-chain test on `x`: hits `hit` when `x` lies in its set.
enum WTest {
    Eq(u64),
    Le(u64), // x <= k
    Ge(u64), // x >= k
}

impl WTest {
    /// Raw accepted interval in `[0, mask]` before window clipping.
    fn raw(&self, mask: u64) -> (u64, u64) {
        match *self {
            WTest::Eq(k) => (k, k),
            WTest::Le(k) => (0, k),
            WTest::Ge(k) => (k, mask),
        }
    }
    /// Accepted values inside `[lo, hi]`, if any.
    fn covered(&self, lo: u64, hi: u64, mask: u64) -> Option<(u64, u64)> {
        let (a, b) = self.raw(mask);
        let (a, b) = (a.max(lo), b.min(hi));
        (a <= b).then_some((a, b))
    }
    /// Every accepted value lies in `[lo, hi]` (safe to drop from the
    /// residual chain).
    fn within(&self, lo: u64, hi: u64, mask: u64) -> bool {
        let (a, b) = self.raw(mask);
        a >= lo && b <= hi
    }
}

struct WLink {
    test: WTest,
    hit: Block,
    args: Vec<BlockArg>,
    /// The compare block this link's test came from.
    blk: Block,
}

struct WidePlan {
    head: Block,
    head_t: Inst,
    x: Value,
    ty: Type,
    links: Vec<WLink>,
    default: Block,
    default_args: Vec<BlockArg>,
    removed: FxHashSet<Block>,
    /// Spine blocks kept in place: everything from the first
    /// non-removable (multi-pred) link block down to `default`, plus any
    /// multi-pred forwarders. The residual enters this kept tail at
    /// `tail.0` so the original code replays the remaining tests — its
    /// blocks may use earlier tail params as free variables, which only
    /// an entry through `tail.0`'s own param binding can satisfy.
    shared: FxHashSet<Block>,
    /// Residual continuation: jump into the kept tail's head block with
    /// these (env-resolved) args. `None` when no block was shared — the
    /// residual ends at `default` instead.
    tail: Option<(Block, Vec<BlockArg>)>,
    /// `default` may be re-emitted in a fresh block with env-resolved
    /// operands — then the residual bypasses the kept tail entirely
    /// (the tail replays in-window tests that cannot hit, which measur-
    /// ably loses on the dominant all-miss path).
    def_cloneable: bool,
    /// Spine env at the point `default` was reached: param bindings for
    /// every entered block, resolved to values dominating `head`.
    env: FxHashMap<Block, Vec<Value>>,
    win: (u64, u64),
}

/// Resolve `v` through aliases and the spine env (params of entered
/// forwarder/compare blocks bound to their edge args).
fn wresolve(func: &Function, env: &FxHashMap<Block, Vec<Value>>, mut v: Value) -> Option<Value> {
    for _ in 0..8 {
        v = func.dfg.resolve_aliases(v);
        match func.dfg.value_def(v) {
            ValueDef::Param(b, k) => match env.get(&b).and_then(|a| a.get(k)) {
                Some(&nv) => v = nv,
                None => return Some(v),
            },
            _ => return Some(v),
        }
    }
    None
}

fn wiconst(func: &Function, env: &FxHashMap<Block, Vec<Value>>, v: Value) -> Option<i64> {
    let i = func.dfg.value_def(wresolve(func, env, v)?).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
        _ => None,
    }
}

/// `b` is a pure forwarder: only `iconst`s plus a closing `jump`.
fn forwarder_bc(func: &Function, b: Block) -> Option<cranelift_codegen::ir::BlockCall> {
    let t = func.layout.last_inst(b)?;
    let InstructionData::Jump { destination, .. } = func.dfg.insts[t] else { return None };
    for i in func.layout.block_insts(b) {
        if i != t && func.dfg.insts[i].opcode() != Opcode::Iconst {
            return None;
        }
    }
    Some(destination)
}

/// Follow a branch target through pure forwarders (any pred count — a
/// forwarded block stays in place for its other preds), returning the
/// real destination and its args resolved to spine terms. Every block
/// passed through is recorded in `consumed`: its `iconst` defs may show
/// up in the returned args and must be rematerialized, and the block
/// may become unreachable once its spine pred is rewritten.
fn chase(
    func: &Function,
    spine: &FxHashMap<Block, Vec<Value>>,
    mut blk: Block,
    mut args: Vec<Value>,
    consumed: &mut FxHashSet<Block>,
) -> (Block, Vec<BlockArg>) {
    for _ in 0..8 {
        let Some(next) = forwarder_bc(func, blk) else { break };
        let mut env = spine.clone();
        env.insert(blk, args.clone());
        let mut nargs = Vec::new();
        let mut ok = true;
        for a in next.args(&func.dfg.value_lists) {
            match a.as_value().and_then(|v| wresolve(func, &env, v)) {
                Some(v) => nargs.push(v),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            break;
        }
        consumed.insert(blk);
        blk = next.block(&func.dfg.value_lists);
        args = nargs;
    }
    (blk, args.into_iter().map(BlockArg::Value).collect())
}

/// Collect a windowed-table plan starting at `head`, or `None`. The
/// walk stops (making the last hop the default) on: a block that is not
/// a compare on `x`, a non-single-pred block, a cycle into the spine, or
/// an unresolvable edge arg.
fn collect_wide(
    func: &Function,
    cfg: &ControlFlowGraph,
    head: Block,
    ext_users: &FxHashMap<Inst, Vec<Block>>,
    param_users: &FxHashMap<Value, Vec<Block>>,
) -> Option<WidePlan> {
    let single_pred = |b: Block, p: Block| -> bool {
        let mut it = cfg.pred_iter(b);
        matches!((it.next(), it.next()), (Some(q), None) if q.block == p)
    };
    let mut env: FxHashMap<Block, Vec<Value>> = FxHashMap::default();
    let mut links: Vec<WLink> = Vec::new();
    let mut removed: FxHashSet<Block> = FxHashSet::default();
    // Compare blocks with other preds (an arm's rejoin edge): collected
    // as links but kept — the residual re-enters the chain at the first
    // kept block and lets the original tail replay the rest.
    let mut shared: FxHashSet<Block> = FxHashSet::default();
    let mut consumed: FxHashSet<Block> = FxHashSet::default();
    // Spine blocks (forwarders and compares) in walk order: the kept
    // tail is a suffix of it.
    let mut spine: Vec<Block> = Vec::new();
    let mut x: Option<Value> = None;
    let mut ty = None;
    let mut head_t = None;
    let mut hops = 0usize;
    let mut cur = head;

    let (default, default_args) = 'walk: loop {
        hops += 1;
        if hops > WIDE_MAX_HOPS {
            return None;
        }
        // Try `cur` as a compare block testing `x` (head keeps its
        // prefix insts; a GVN-shared cmp may live above it).
        let parsed: Option<cranelift_codegen::ir::BlockCall> = (|| {
            let t = func.layout.last_inst(cur)?;
            let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else { return None };
            let c = wresolve(func, &env, arg)?;
            let ci = func.dfg.value_def(c).inst()?;
            if func.layout.inst_block(ci) != Some(cur) && cur != head {
                return None;
            }
            let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
                return None;
            };
            let (op, k, cond) = match (
                wiconst(func, &env, args[0]),
                wiconst(func, &env, args[1]),
            ) {
                (None, Some(k)) => (args[0], k, cond),
                (Some(k), None) => (args[1], k, cond.swap_args()),
                _ => return None,
            };
            let op = wresolve(func, &env, op)?;
            match x {
                None => {
                    let t_ = func.dfg.value_type(op);
                    if !t_.is_int() || t_.bits() == 0 || t_.bits() > 64 {
                        return None;
                    }
                    x = Some(op);
                    ty = Some(t_);
                }
                Some(xx) if xx != op => return None,
                _ => {}
            }
            if cur != head {
                for i in func.layout.block_insts(cur) {
                    if i != t
                        && i != ci
                        && func.dfg.insts[i].opcode() != Opcode::Iconst
                    {
                        return None;
                    }
                }
            }
            let ty_ = ty.unwrap();
            let bits = ty_.bits();
            let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let kn = (k as u64) & mask;
            let (then_bc, else_bc) = (blocks[0], blocks[1]);
            let (test, hit_bc, next_bc) = match cond {
                IntCC::Equal => (WTest::Eq(kn), then_bc, else_bc),
                IntCC::NotEqual => (WTest::Eq(kn), else_bc, then_bc),
                IntCC::UnsignedLessThanOrEqual => (WTest::Le(kn), then_bc, else_bc),
                IntCC::UnsignedGreaterThanOrEqual => (WTest::Ge(kn), then_bc, else_bc),
                IntCC::UnsignedLessThan if kn > 0 => (WTest::Le(kn - 1), then_bc, else_bc),
                IntCC::UnsignedGreaterThan if kn < mask => {
                    (WTest::Ge(kn + 1), then_bc, else_bc)
                }
                _ => return None,
            };
            // The hit target may itself hide behind forwarders.
            let mut hargs: Vec<Value> = Vec::new();
            for a in hit_bc.args(&func.dfg.value_lists) {
                match a.as_value().and_then(|v| wresolve(func, &env, v)) {
                    Some(v) => hargs.push(v),
                    None => return None,
                }
            }
            let (hit, hargs) = chase(func, &env, hit_bc.block(&func.dfg.value_lists), hargs, &mut consumed);
            links.push(WLink { test, hit, args: hargs, blk: cur });
            if cur == head {
                head_t = Some(t);
            }
            Some(next_bc)
        })();
        let Some(next_bc) = parsed else {
            // Not a compare on `x` → chain default (with resolved args).
            let args = env
                .get(&cur)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(BlockArg::Value)
                .collect();
            break 'walk (cur, args);
        };
        if cur != head && !shared.contains(&cur) {
            removed.insert(cur);
        }
        // Follow the miss edge through pure forwarders.
        let mut ebc = next_bc;
        let mut tip = cur;
        loop {
            hops += 1;
            if hops > WIDE_MAX_HOPS {
                return None;
            }
            let eblk = ebc.block(&func.dfg.value_lists);
            if removed.contains(&eblk) || shared.contains(&eblk) || eblk == head {
                // `eblk` may still be a forwarder — chase gives the real
                // landing block (it stays for its other preds).
                let mut eargs = Vec::new();
                for a in ebc.args(&func.dfg.value_lists) {
                    match a.as_value().and_then(|v| wresolve(func, &env, v)) {
                        Some(v) => eargs.push(v),
                        None => {
                            let raw: Vec<BlockArg> =
                                ebc.args(&func.dfg.value_lists).collect();
                            break 'walk (eblk, raw);
                        }
                    }
                }
                let (d, dargs) = chase(func, &env, eblk, eargs, &mut consumed);
                break 'walk (d, dargs);
            }
            // Feed `eblk`'s params from the resolved edge args.
            let mut vals = Vec::new();
            for a in ebc.args(&func.dfg.value_lists) {
                match a.as_value().and_then(|v| wresolve(func, &env, v)) {
                    Some(v) => vals.push(v),
                    None => {
                        let raw: Vec<BlockArg> = ebc.args(&func.dfg.value_lists).collect();
                        break 'walk (eblk, raw);
                    }
                }
            }
            env.insert(eblk, vals);
            spine.push(eblk);
            // A block with other preds survives — its compare feeds the
            // plan but it is not ours to remove.
            let keep = !single_pred(eblk, tip);
            match forwarder_bc(func, eblk) {
                Some(bc2) => {
                    if keep {
                        shared.insert(eblk);
                    } else {
                        removed.insert(eblk);
                    }
                    tip = eblk;
                    ebc = bc2;
                }
                None => {
                    if keep {
                        shared.insert(eblk);
                    }
                    cur = eblk;
                    continue 'walk;
                }
            }
        }
    };

    let (x, ty) = (x?, ty?);
    let head_t = head_t?;
    if links.is_empty() {
        return None;
    }
    // The kept tail starts at the first link whose block survives
    // (`shared`): from there to `default` the original blocks must all
    // remain — the residual enters at that block, binding its params,
    // and the tail replays the rest of the chain (downstream blocks
    // read the tail head's params as free variables). Everything on the
    // spine from that point on leaves `removed`.
    let s0 = links.iter().position(|l| shared.contains(&l.blk));
    let mut tail = None;
    if let Some(s0) = s0 {
        let Some(pos0) = spine.iter().position(|&b| b == links[s0].blk) else {
            return None;
        };
        for &b in &spine[pos0..] {
            if removed.remove(&b) {
                shared.insert(b);
            }
        }
        // Forwarders `chase`d on a hit/default path that sit inside the
        // kept tail are spine blocks too — unmark them as consumable.
        consumed.retain(|b| !shared.contains(b));
        let tblk = links[s0].blk;
        let targs: Vec<BlockArg> = env
            .get(&tblk)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(BlockArg::Value)
            .collect();
        tail = Some((tblk, targs));
    }
    // A link whose hit target is itself a compare on `x` means the
    // chain was a search tree, not a flat switch: those values still
    // run the remaining tests after the table, so the table only adds
    // dispatch cost on top of a path that was already a few compares
    // (serde_json's `deserialize_any` byte dispatch: uge→uge→eq).
    {
        let cont = |b: Block, args: &[BlockArg]| -> bool {
            let mut env2 = env.clone();
            env2.insert(
                b,
                args.iter().filter_map(|a| a.as_value()).collect(),
            );
            let Some(t) = func.layout.last_inst(b) else { return false };
            let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
                return false;
            };
            let Some(c) = wresolve(func, &env2, arg) else { return false };
            let Some(ci) = func.dfg.value_def(c).inst() else { return false };
            let InstructionData::IntCompare { args: cargs, .. } = func.dfg.insts[ci]
            else {
                return false;
            };
            cargs.iter().any(|&a| wresolve(func, &env2, a) == Some(x))
        };
        if links.iter().any(|l| cont(l.hit, &l.args)) {
            return None;
        }
    }
    // Range-only staircases early-exit cheaply (the first `ule` catches
    // the common case), while a `br_table` pays the full index math per
    // dispatch — and LLVM emits a data LUT for them anyway. Require real
    // `eq` cases: the sparse-switch shape (toml's escape dispatch).
    if links
        .iter()
        .filter(|l| matches!(l.test, WTest::Eq(_)))
        .count()
        < 3
    {
        return None;
    }
    let bits = ty.bits();
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };

    // `x`, every hit/default arg must be defined outside the rewrite
    // region (`removed` spine blocks and forwarders `consumed` by hit /
    // default chasing — the latter may die once their spine pred is
    // gone), unless it is a remat-able `iconst`; hit/default targets
    // must be live blocks.
    let argset: FxHashSet<Block> = removed.union(&consumed).copied().collect();
    // `shared` compare blocks survive, but anything they define sits
    // downstream of `head` — it can't feed emitted code either.
    let in_scope = |b: Block| argset.contains(&b) || shared.contains(&b);
    let inside_non_const = |v: Value, allow_const: bool| -> bool {
        let v = func.dfg.resolve_aliases(v);
        if allow_const && direct_iconst(func, v).is_some() {
            return false;
        }
        match func.dfg.value_def(v).inst() {
            Some(i) => func.layout.inst_block(i).is_some_and(|ib| in_scope(ib)),
            None => match func.dfg.value_def(v) {
                ValueDef::Param(pb, _) => in_scope(pb),
                _ => false,
            },
        }
    };
    let bad_arg = |a: &BlockArg| !matches!(a, BlockArg::Value(v) if !inside_non_const(*v, true));
    if inside_non_const(x, false)
        || default_args.iter().any(bad_arg)
        || tail.as_ref().is_some_and(|(_, ta)| ta.iter().any(bad_arg))
        || links.iter().any(|l| l.args.iter().any(bad_arg))
        || links
            .iter()
            .any(|l| argset.contains(&l.hit) || shared.contains(&l.hit) || l.hit == head)
        || argset.contains(&default)
        || default == head
    {
        return None;
    }
    // No value defined in the rewrite region — neither an inst result
    // nor a block param — may be used by a block outside `removed` (the
    // certainly-deleted spine). A use in a surviving block dangles once
    // the def's block leaves or stops dominating the new jump target.
    for &m in &argset {
        for i in func.layout.block_insts(m) {
            if ext_users
                .get(&i)
                .is_some_and(|ubs| ubs.iter().any(|ub| !removed.contains(ub)))
            {
                return None;
            }
        }
        for &pv in func.dfg.block_params(m) {
            if param_users
                .get(&pv)
                .is_some_and(|ubs| ubs.iter().any(|ub| !removed.contains(ub)))
            {
                return None;
            }
        }
    }

    // With a kept tail the residual could instead bypass it entirely:
    // re-test every out-of-window link in fresh blocks and replay
    // `default` in a clone. That needs `default` to be re-emittable:
    // a plain `jump` terminator and every operand resolving to a value
    // defined outside the rewrite region (`env` resolves spine params;
    // in-region `iconst`s are re-emitted). Anything defined in `default`
    // itself or a `shared` tail block that the residual now skips would
    // otherwise dangle.
    let def_cloneable = tail.is_some() && {
        let insts: Vec<Inst> = func.layout.block_insts(default).collect();
        matches!(
            insts.last().map(|&t| &func.dfg.insts[t]),
            Some(InstructionData::Jump { .. })
        ) && insts.iter().all(|&i| {
            func.dfg.inst_values(i).all(|v| {
                let Some(r) = wresolve(func, &env, v) else {
                    return false;
                };
                let r = func.dfg.resolve_aliases(r);
                !inside_non_const(r, true)
                    && !matches!(func.dfg.value_def(r), ValueDef::Param(pb, _) if pb == default)
            })
        })
    };

    // Pick the window: merged union of all tests' accepted intervals,
    // then the best `[lo, hi]` by covered-value count (then smallest
    // span). Require >= MIN_CASES covered values at >= 40% density.
    let mut ivs: Vec<(u64, u64)> = links.iter().map(|l| l.test.raw(mask)).collect();
    ivs.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ivs.len());
    for (a, b) in ivs {
        if let Some(last) = merged.last_mut()
            && a <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(b);
            continue;
        }
        merged.push((a, b));
    }
    if merged.is_empty() {
        return None;
    }
    let los: Vec<u64> = merged.iter().map(|&(a, _)| a).collect();
    let his: Vec<u64> = merged.iter().map(|&(_, b)| b).collect();
    let cover = |lo: u64, hi: u64| -> u64 {
        merged
            .iter()
            .map(|&(a, b)| (b.min(hi)).saturating_sub(a.max(lo)) + u64::from(b.min(hi) >= a.max(lo)))
            .sum()
    };
    let mut best: Option<(u64, u64, u64, u64)> = None; // (cov, lo, hi, span)
    for &lo in &los {
        for &hi in &his {
            if hi < lo || hi - lo >= WIDE_MAX_SPAN {
                continue;
            }
            let cov = cover(lo, hi);
            let span = hi - lo + 1;
            if cov * 5 < span * 2 {
                continue;
            }
            if best.is_none_or(|(bc, _, _, bs)| cov > bc || (cov == bc && span < bs)) {
                best = Some((cov, lo, hi, span));
            }
        }
    }
    let Some((cov, lo, hi, _)) = best else { return None };
    if cov < MIN_CASES as u64 || links.len() < 3 {
        return None;
    }
    // A table is a dispatch: it needs at least two real destinations.
    // Simulate the first-match fill — a lone arm covering the window
    // (e.g. a stray `x <= K` bound) is just a bounds check.
    {
        let mut filled = vec![false; (hi - lo + 1) as usize];
        let mut hits = FxHashSet::default();
        for l in &links {
            if let Some((a, b)) = l.test.covered(lo, hi, mask) {
                let mut any = false;
                for v in a..=b {
                    let s = &mut filled[(v - lo) as usize];
                    if !*s {
                        *s = true;
                        any = true;
                    }
                }
                if any {
                    hits.insert(l.hit);
                }
            }
        }
        if hits.len() < 2 {
            return None;
        }
    }

    Some(WidePlan {
        head,
        head_t,
        x,
        ty,
        links,
        default,
        default_args,
        removed: argset,
        shared,
        tail,
        def_cloneable,
        env,
        win: (lo, hi),
    })
}

/// Emit `plan`: `isub` + (bounds check for >32 bits) + `br_table` over
/// `win`, then a residual chain for tests reaching outside `win`.
fn emit_wide(func: &mut Function, p: &WidePlan) {
    use cranelift_codegen::ir::{BlockCall, JumpTableData, types};

    let (lo, hi) = p.win;
    let span_m1 = hi - lo;
    let ty = p.ty;
    let bits = ty.bits();
    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    // Re-test every out-of-window link in fresh blocks — in-window
    // tests cannot hit on the residual path, and shared (kept) links'
    // tests re-emit identically with env-resolved arms.
    let residual: Vec<&WLink> = p
        .links
        .iter()
        .filter(|l| !l.test.within(lo, hi, mask))
        .collect();
    // Where the chain ends: a replay clone of `default` (bypassing the
    // kept tail), else an entry jump into the kept tail's head — or the
    // plain default when nothing was shared.
    let clone_blk = p.def_cloneable.then(|| func.dfg.make_block());
    let (fin_blk, fin_args): (Block, &[BlockArg]) = if let Some(nb) = clone_blk {
        (nb, &[])
    } else {
        match &p.tail {
            Some((b, a)) => (*b, a),
            None => (p.default, &p.default_args),
        }
    };

    // Residual blocks (created only if needed), chained in order.
    let mut res_blocks: Vec<Block> = Vec::with_capacity(residual.len());
    for _ in 0..residual.len() {
        res_blocks.push(func.dfg.make_block());
    }

    // Emit index math + bounds at the head bottom.
    let idx = {
        let mut pos = FuncCursor::new(func).at_bottom(p.head);
        if lo == 0 {
            p.x
        } else {
            let imm_lo = if bits < 64 { (lo & mask) as i64 } else { lo as i64 };
            let klo = pos.ins().iconst(ty, imm_lo);
            pos.ins().isub(p.x, klo)
        }
    };
    let res0 = if residual.is_empty() { fin_blk } else { res_blocks[0] };
    let res0_args: &[BlockArg] = if residual.is_empty() { fin_args } else { &[] };
    let (tbl_blk, idx32) = if bits > 32 {
        let ok = func.dfg.make_block();
        func.layout.insert_block_after(ok, p.head);
        {
            let mut pos = FuncCursor::new(func).at_bottom(p.head);
            let max_k = pos.ins().iconst(ty, span_m1 as i64);
            let oob = pos.ins().icmp(IntCC::UnsignedGreaterThan, idx, max_k);
            pos.ins().brif(oob, res0, res0_args, ok, &[]);
        }
        let idx32 = FuncCursor::new(func).at_bottom(ok).ins().ireduce(types::I32, idx);
        (ok, idx32)
    } else if bits < 32 {
        let idx32 = FuncCursor::new(func).at_bottom(p.head).ins().uextend(types::I32, idx);
        (p.head, idx32)
    } else {
        (p.head, idx)
    };
    // First-match table fill in chain order.
    let span = (span_m1 + 1) as usize;
    let mut targets: Vec<Option<(Block, &[BlockArg])>> = vec![None; span];
    for l in &p.links {
        if let Some((a, b)) = l.test.covered(lo, hi, mask) {
            for v in a..=b {
                let slot = &mut targets[(v - lo) as usize];
                if slot.is_none() {
                    *slot = Some((l.hit, &l.args));
                }
            }
        }
    }
    let jt = {
        let pool = &mut func.dfg.value_lists;
        // Each entry gets its own list: a shared `def_bc` would alias
        // every hole, and a later pass mutating one entry's args
        // (`bc.remove`) would corrupt them all.
        let def_bc = BlockCall::new(res0, res0_args.iter().copied(), pool);
        let entries: Vec<BlockCall> = targets
            .into_iter()
            .map(|t| match t {
                Some((b, args)) => BlockCall::new(b, args.iter().copied(), pool),
                None => BlockCall::new(res0, res0_args.iter().copied(), pool),
            })
            .collect();
        func.create_jump_table(JumpTableData::new(def_bc, &entries))
    };
    FuncCursor::new(func).at_bottom(tbl_blk).ins().br_table(idx32, jt);

    // Residual compares, in chain order; last miss → kept tail or
    // original default.
    let mut prev = tbl_blk;
    for (j, l) in residual.iter().enumerate() {
        let b = res_blocks[j];
        func.layout.insert_block_after(b, prev);
        let next = if j + 1 == residual.len() {
            (fin_blk, fin_args.to_vec())
        } else {
            (res_blocks[j + 1], Vec::new())
        };
        let (imm_k, cc) = match l.test {
            WTest::Eq(k) | WTest::Le(k) => (k, IntCC::UnsignedLessThanOrEqual),
            WTest::Ge(k) => (k, IntCC::UnsignedGreaterThanOrEqual),
        };
        let cc = if matches!(l.test, WTest::Eq(_)) { IntCC::Equal } else { cc };
        let mut pos = FuncCursor::new(func).at_bottom(b);
        let imm = if bits < 64 { (imm_k & mask) as i64 } else { imm_k as i64 };
        let k = pos.ins().iconst(ty, imm);
        let c = pos.ins().icmp(cc, p.x, k);
        pos.ins().brif(c, l.hit, &l.args, next.0, &next.1);
        prev = b;
    }

    if let Some(nb) = clone_blk {
        func.layout.insert_block_after(nb, prev);
        clone_default_into(func, p, nb);
    }
}

/// Re-emit `p.default`'s body (including its `jump` terminator) into
/// `nb` with every operand resolved through the plan env — the residual
/// path's equivalent of running the chain's tail end. Spine params and
/// in-region `iconst`s become values `head` dominates; `nb` must already
/// be in the layout.
fn clone_default_into(func: &mut Function, p: &WidePlan, nb: Block) {
    let src = p.default;
    let insts: Vec<Inst> = func.layout.block_insts(src).collect();
    let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
    // `iconst` operands defined in the rewrite region (or downstream of
    // the rewritten head) get fresh copies at the top of `nb`.
    let mut csts: FxHashMap<(Type, i64), Value> = FxHashMap::default();
    for &i in &insts {
        for v in func.dfg.inst_values(i).collect::<Vec<_>>() {
            let Some(r) = wresolve(func, &p.env, v) else { continue };
            let r = func.dfg.resolve_aliases(r);
            let in_src = match func.dfg.value_def(r) {
                ValueDef::Result(d, _) => func.layout.inst_block(d) == Some(src),
                ValueDef::Param(pb, _) => pb == src,
                _ => false,
            };
            if in_src {
                continue; // cloned in place below
            }
            if let Some((cty, imm)) = direct_iconst(func, r) {
                csts.entry((cty, imm))
                    .or_insert_with(|| FuncCursor::new(func).at_bottom(nb).ins().iconst(cty, imm));
            }
        }
    }
    for i in insts {
        let mut remap: FxHashMap<Value, Value> = FxHashMap::default();
        for v in func.dfg.inst_values(i).collect::<Vec<_>>() {
            if remap.contains_key(&v) {
                continue;
            }
            let rv = func.dfg.resolve_aliases(v);
            let nv = if let Some(&nv) = vmap.get(&rv) {
                nv
            } else if let Some(r) = wresolve(func, &p.env, v) {
                let r = func.dfg.resolve_aliases(r);
                direct_iconst(func, r)
                    .and_then(|key| csts.get(&key).copied())
                    .unwrap_or(r)
            } else {
                v
            };
            remap.insert(v, nv);
        }
        let ni = func.dfg.clone_inst(i);
        func.set_srcloc(ni, func.srcloc(i));
        let mut data = func.dfg.insts[ni];
        {
            let dfg = &mut func.dfg;
            data.map_values(
                &mut dfg.value_lists,
                &mut dfg.jump_tables,
                &mut dfg.exception_tables,
                |v| remap.get(&v).copied().unwrap_or(v),
            );
        }
        func.dfg.insts[ni] = data;
        func.layout.append_inst(ni, nb);
        for (o, n) in func
            .dfg
            .inst_results(i)
            .to_vec()
            .into_iter()
            .zip(func.dfg.inst_results(ni).to_vec())
        {
            vmap.insert(o, n);
        }
    }
}
