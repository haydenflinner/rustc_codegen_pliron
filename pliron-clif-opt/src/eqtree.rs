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
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    Block, BlockArg, Function, Inst, InstBuilder, InstructionData, Opcode, Type, Value, ValueDef,
};
use rustc_hash::{FxHashMap, FxHashSet};

const MIN_CASES: usize = 6;
const LEAF: usize = 3;
const MAX_CASES: usize = 256;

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
    // `PLIRON_EQBRTAB=1` (opt-in, `cheap_br_table()` targets only): lower
    // small 2..=5-case equality chains spanning <16 values (e.g. httparse's
    // `\n`/`\r` and `\0`/`\n`/`\r` byte checks) to a single `br_table`
    // without touching native `MIN_CASES = 6`.
    let eqbrtab_on = target.cheap_br_table()
        && !target.opt_size
        && crate::env_is("PLIRON_EQBRTAB", "1");
    let table_on = table_on || eqbrtab_on;
    let min_cases = if eqbrtab_on { 2 } else { MIN_CASES };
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
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                if let Some(d) = func.dfg.resolved_value_def(v).inst()
                    && func.layout.inst_block(d) != Some(b)
                {
                    ext_users.entry(d).or_default().push(b);
                }
            }
        }
    }
    let cfg_opt = table_on.then_some(&cfg);
    let blocks: Vec<Block> = func.layout.blocks().collect();
    let mut taken: FxHashSet<Block> = FxHashSet::default();
    let mut plans: Vec<(Block, Value, Vec<Link>, Block, Vec<BlockArg>, Inst)> = Vec::new();
    for b in blocks {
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
        if links.len() < min_cases || members.contains(&default) {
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
        if links.len() < min_cases {
            continue;
        }
        // Small 2..=5-case chains only qualify when they fit a compact
        // `br_table` (`span < 16`); never turn them into a search tree.
        if links.len() < MIN_CASES {
            let ty = func.dfg.value_type(x);
            let bits = ty.bits();
            if !ty.is_int() || bits == 0 || bits > 64 {
                continue;
            }
            let norm = |k: i64| -> u64 {
                if bits >= 64 { k as u64 } else { (k as u64) & ((1u64 << bits) - 1) }
            };
            let mut ks: Vec<u64> = links.iter().map(|l| norm(l.k)).collect();
            ks.sort_unstable();
            let (lo, hi) = (ks[0], *ks.last().unwrap());
            if hi < lo || hi.wrapping_sub(lo) >= 16 {
                continue;
            }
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
        plans.push((b, x, links, default, default_args, head_t));
    }
    let mut n = 0;
    for (head, x, mut links, default, mut default_args, head_t) in plans {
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
        } else {
            while let Some(i) = func.layout.first_inst(head) {
                func.layout.remove_inst(i);
            }
        }
        if table_on
            && !target.opt_size
            && emit_dense_table(func, head, x, ty, &links, default, &default_args, eqbrtab_on, norm)
        {
            n += 1;
            continue;
        }
        if links.len() < MIN_CASES {
            continue;
        }
        emit(func, head, x, ty, &links, default, &default_args, norm);
        n += 1;
    }
    if n > 0 {
        crate::jumpthread::remove_unreachable_blocks(func);
    }
    n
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
    allow_small_wasm: bool,
    norm: impl Fn(i64) -> u64 + Copy,
) -> bool {
    use cranelift_codegen::ir::{BlockCall, JumpTableData, types};

    let min = if allow_small_wasm { 2 } else { MIN_CASES };
    if links.len() < min || !ty.is_int() || ty.bits() == 0 || ty.bits() > 64 {
        return false;
    }
    let lo = norm(links[0].k);
    let hi = norm(links.last().unwrap().k);
    let span_m1 = hi.wrapping_sub(lo);
    let max_span_m1 = if links.len() < MIN_CASES { 16 } else { 64 };
    if hi < lo || span_m1 >= max_span_m1 {
        return false;
    }
    let span = (span_m1 + 1) as usize;
    if links.len() >= MIN_CASES && links.len() * 5 < span * 2 {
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
