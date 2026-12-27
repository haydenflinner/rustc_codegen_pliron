//! Full unrolling of small loops whose control flow is decided by constants
//! (`PLIRON_UNROLL`). From a loop's single entry edge, the header's incoming
//! constants are propagated through the loop and each branch on the path is
//! evaluated. If every branch is decided and the path leaves the loop within
//! `MAX_ITERS` header visits, the whole trip becomes one straight-line block
//! (results that evaluate to constants become `iconst`s) and the entry edge
//! jumps to it; the original loop is left unreachable. Fixed-size copies such
//! as md5's `[u32; 16]` input loop then store to constant offsets, which
//! `loadfwd` forwards and slot DSE deletes.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Function, Inst, InstBuilder, InstructionData, Opcode, StackSlot,
    Value,
};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::jumpthread::{NonNull, eval, known};

const MAX_ITERS: usize = 32;

fn max_iters() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let v = *V.get_or_init(|| {
        crate::env_get("PLIRON_UNROLL_ITERS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_ITERS)
    });
    v.min(ROUND_ITERS.with(|c| c.get()))
}
/// Cap on instructions emitted into the straight-line replacement block —
/// the whole loop is gone, so the cost is pure code size. Must cover
/// nested loops the trip simulation walks through: nbody's `advance`
/// pair loop emits ~600 insts (10 inner iterations x ~55 each).
/// `PLIRON_UNROLL_INSTS` overrides.
const MAX_INSTS: usize = 1024;
const MAX_LOOPS: usize = 8;

fn max_insts() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let v = *V.get_or_init(|| {
        crate::env_get("PLIRON_UNROLL_INSTS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_INSTS)
    });
    v.min(ROUND_CAP.with(|c| c.get()))
}

/// `PLIRON_UNROLL_LATE_FOLD` (default off; `=1` on): in `unroll.rs`, do not
/// charge the instruction budget for zero-cost vector-to-vector `bitcast`s,
/// and in the late `unroll3` round allow tiny (`<= 4` trips) pure loops up to
/// `MAX_INSTS` when unrolling folds away at least 2 interior `brif`s (such as
/// constant-index slice bounds checks) per iteration.
fn late_fold_on() -> bool {
    pliron_cfg::env_is("PLIRON_UNROLL_LATE_FOLD", "1")
}

/// The late round's own emission cap (`PLIRON_UNROLL2_INSTS`, default
/// [`LATE_INSTS`]): a 2x3 by 3x2 product unrolls in a few dozen
/// instructions, and on the dsa corpus the round's big growers (a block
/// RNG's refill, uuid's parser, a 112-entry `binary_search`) were all
/// past 256.
const LATE_INSTS: usize = 256;
const LATE_LOOPS: usize = 32;

thread_local! {
    /// `max_insts` for the round in progress (`run_opts` / `run_late`).
    static ROUND_CAP: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    /// `max_iters` for the round in progress (`run_late`).
    static ROUND_ITERS: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    /// True during `run_late_probe` so `PLIRON_UNROLL_LATE_FOLD=1` can extend
    /// `LATE_INSTS` up to `MAX_INSTS` only for tiny (`<= 4` trip) loops that
    /// eliminate `>= 2` interior `brif`s per iteration.
    static IN_LATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tight late pure-loop unroll (post-`mergechain`/pre-`egraph2`): unrolls
/// small branchless constant-trip loops that only became branchless after
/// `ifconv2` + `cmp3` + `mergechain` (e.g. `core::slice::binary_search` over
/// static Unicode/lookup tables like `regex_syntax::is_word_character`).
/// Capped at 16 iterations and 256 emitted insts, pure-only (no calls).
pub fn run_late(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
) -> usize {
    run_late_probe(func, an, loads, derived, prof, None)
}

pub fn run_late_probe(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    probe: Option<&crate::loopvec::VecProbe<'_>>,
) -> usize {
    let lf = late_fold_on();
    ROUND_CAP.with(|c| c.set(if lf { usize::MAX } else { LATE_INSTS }));
    ROUND_ITERS.with(|c| c.set(16));
    IN_LATE.with(|c| c.set(lf));
    let n = run_round(func, an, loads, derived, prof, false, true, MAX_LOOPS, probe);
    IN_LATE.with(|c| c.set(false));
    ROUND_CAP.with(|c| c.set(usize::MAX));
    ROUND_ITERS.with(|c| c.set(usize::MAX));
    n
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
) -> usize {
    run_with(func, an, loads, derived, prof, false)
}

/// [`run`]; with `symon` the trip walk also tracks `outside value +
/// constant` cursors (`PLIRON_UNROLL_SYM`), so a pointer loop over a
/// fixed-size array (`for b in arr.iter_mut()`: `p == arr + N*size`)
/// has a decided exit. nbody's position update is that loop.
pub fn run_with(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    symon: bool,
) -> usize {
    run_opts(func, an, loads, derived, prof, symon, false)
}

/// [`run_with`]; with `pure_only` a loop whose body calls a function or
/// holds a `black_box` is left alone. The late round (`PLIRON_UNROLL2`)
/// is for small arithmetic nests: a call costs more than the loop's own
/// branch, and copying a benchmark's `black_box` loop only moves code
/// (wasm `k_fib`'s eight `fib(black_box(28))` calls).
pub fn run_opts(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    symon: bool,
    pure_only: bool,
) -> usize {
    run_opts_probe(func, an, loads, derived, prof, symon, pure_only, None)
}

pub fn run_opts_probe(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    symon: bool,
    pure_only: bool,
    probe: Option<&crate::loopvec::VecProbe<'_>>,
) -> usize {
    let cap = if pure_only {
        crate::env_get("PLIRON_UNROLL2_INSTS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(LATE_INSTS)
    } else {
        usize::MAX
    };
    // The late round's loop budget (`PLIRON_UNROLL2_LOOPS`, default
    // [`LATE_LOOPS`]): with nalgebra's products inlined
    // (`PLIRON_INLINE_LEANCOST`), rapier2d's `assemble_operator` holds six
    // small loops per product and both rounds stopped at `MAX_LOOPS`.
    let max_loops = if pure_only {
        crate::env_get("PLIRON_UNROLL2_LOOPS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(LATE_LOOPS)
    } else {
        // `PLIRON_UNROLL_LOOPS=<n>`: the early round's loop budget
        // (`PLIRON_UNROLL_LOOPS_A64` for an aarch64 function when that is
        // unset: crc32fast's 256-byte path is its 17th to 24th loop).
        crate::env_get("PLIRON_UNROLL_LOOPS")
            .or_else(|| {
                TARGET_A64.with(|c| c.get()).then(|| crate::env_get("PLIRON_UNROLL_LOOPS_A64")).flatten()
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_LOOPS)
    };
    ROUND_CAP.with(|c| c.set(cap));
    let n = run_round(func, an, loads, derived, prof, symon, pure_only, max_loops, probe);
    ROUND_CAP.with(|c| c.set(usize::MAX));
    n
}

fn run_round(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    loads: &FxHashSet<Value>,
    derived: &VMap<Value>,
    prof: &FxHashMap<Block, u64>,
    symon: bool,
    pure_only: bool,
    max_loops: usize,
    probe: Option<&crate::loopvec::VecProbe<'_>>,
) -> usize {
    // PGO ablation: PLIRON_PGO_LOOP=0 blinds all profile reads.
    let empty_prof = FxHashMap::default();
    let prof: &FxHashMap<Block, u64> = if crate::pass_enabled("PLIRON_PGO_LOOP") {
        prof
    } else {
        &empty_prof
    };
    let mut tried: FxHashSet<Block> = FxHashSet::default();
    let mut n = 0;
    // Facts on pre-existing values are invariant across unrolls (the
    // transform only clones into `nb` and rewrites uses); a fresh clone
    // simply has no entry — `nn` treats it as unknown, which is the
    // conservative answer. One build serves all rounds instead of an
    // O(E) fixpoint per unrolled loop. Built lazily: NonNull::new is a
    // whole-function fixpoint and most functions have no candidate.
    let mut nn: Option<NonNull> = None;
    // `uses` feeds each candidate's `used_out` query: without it the
    // outside-use scan is O(fn) per loop header. The shared index when
    // one is built for this IR state, else built by the first candidate
    // that gets that far (most headers are rejected before it, and a
    // function without loops has none) and handed to `an` when the round
    // ends unchanged; an unroll's `an.invalidate()` drops it.
    'outer: while n < max_loops {
        // Fetched before `cfg_dt` — its `&mut` borrow would block the
        // shared index call.
        let mut u = an.uses_cached(func);
        let had = u.is_some();
        let (cfg, dt) = an.cfg_dt(func);
        // Only natural loop headers (blocks dominating at least one
        // reachable predecessor) can be unroll candidates. Filtering
        // here avoids `latches`/`body`/`outside` work on every non-header
        // block and skips `candidate` completely on loop-free functions.
        let blocks: Vec<Block> = func
            .layout
            .blocks()
            .filter(|&b| {
                dt.is_reachable(b)
                    && cfg
                        .pred_iter(b)
                        .any(|p| dt.is_reachable(p.block) && dt.block_dominates(b, p.block))
            })
            .collect();
        if blocks.is_empty() {
            break;
        }
        for h in blocks {
            if !tried.insert(h) {
                continue;
            }
            // PGO: measured-dead loop — the straight-line clone is pure
            // code size.
            if prof.get(&h) == Some(&0) {
                continue;
            }
            let Some((pred, pinst, body, entry, used_out)) =
                candidate(func, cfg, dt, &mut u, h, pure_only)
            else {
                continue;
            };
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::unroll", "unroll: candidate {h} ({} blocks)", body.len())
                };
            }
            let nn = nn.get_or_insert_with(|| NonNull::new(func, cfg, loads, derived));
            let mut kept: Vec<(Inst, Block, FxHashMap<Value, Value>)> = Vec::new();
            let mut last_map = FxHashMap::default();
            match trip(func, nn, &body, h, entry.clone(), None, symon, &mut kept) {
                Some((_, _, map, _)) if used_out.iter().all(|v| map.contains_key(v)) => {
                    if !kept.is_empty() {
                        last_map = map;
                    }
                }
                _ => {
                    if pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::unroll", tracing::Level::TRACE)
                    {
                        let ub = bound_ub(func, cfg, dt, h, &body, pred, pinst);
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::unroll", "unroll: candidate {h} undecidable, bound_ub={ub:?}")
                        };
                    }
                    continue;
                }
            }
            if let Some(vp) = probe {
                let exact = crate::loopvec::wants_loop(func, cfg, dt, h, vp);
                let defer = !exact && vp.defer_pre_egraph && crate::loopvec::may_vectorize(func, dt, h, &body);
                if exact || defer {
                    if pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
                    {
                        let why = if exact { "loopvec wants loop" } else { "defer for loopvec" };
                        tracing::debug!(target: "pliron::unroll", "unroll: skip {h} — {why} ({})", vp.fname);
                    }
                    continue;
                }
            }
            // Kept exits: loop values used past the loop go through the
            // exit edges (the last step before anything is emitted).
            if !kept.is_empty()
                && !used_out.is_empty()
                && !close_exits(
                    func,
                    cfg,
                    dt,
                    // `candidate` built it on the way to `Some`.
                    u.as_deref().expect("candidate fills uses"),
                    h,
                    &body,
                    &kept,
                    &used_out,
                    &last_map,
                )
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::unroll", "unroll: no: kept exit with a loop value used elsewhere {h}");
                }
                continue;
            }
            let nb = func.dfg.make_block();
            func.layout.insert_block_after(nb, pred);
            let (exit, out, map, last) =
                trip(func, &nn, &body, h, entry, Some(nb), symon, &mut kept).unwrap();
            let last = last.unwrap_or(nb);
            // Uses past the loop see the last trip's definitions (the loop is
            // only entered via `pred`, so `nb` dominates them now).
            if !used_out.is_empty() {
                let outside: Vec<Block> = func
                    .layout
                    .blocks()
                    .filter(|b| !body.contains(b) && *b != nb)
                    .collect();
                for b in outside {
                    let insts: Vec<Inst> = func.layout.block_insts(b).collect();
                    for i in insts {
                        let old: Vec<Value> = func.dfg.inst_values(i).collect();
                        let new: Vec<Value> = old
                            .iter()
                            .map(|&v| {
                                let r = func.dfg.resolve_aliases(v);
                                if used_out.contains(&r) { map[&r] } else { v }
                            })
                            .collect();
                        if new != old {
                            func.dfg.overwrite_inst_values(i, new.into_iter());
                        }
                    }
                }
            }
            let out: Vec<BlockArg> = out.into_iter().map(BlockArg::Value).collect();
            FuncCursor::new(func).at_bottom(last).ins().jump(exit, &out);
            let dfg = &mut func.dfg;
            for bc in dfg.insts[pinst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
            {
                if bc.block(&dfg.value_lists) == h {
                    *bc = BlockCall::new(nb, std::iter::empty(), &mut dfg.value_lists);
                }
            }
            n += 1;
            // The preheader block + edge retargets rewired the CFG.
            an.invalidate(func);
            continue 'outer;
        }
        if !had && let Some(u) = u {
            an.adopt_uses(func, u);
        }
        break;
    }
    n
}

/// Natural loop at `h` with exactly one entry edge (a `jump`/`brif` from
/// outside): (pred, its branch, loop blocks, entry arguments, loop values used
/// outside the loop).
fn candidate(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    uses: &mut Option<std::rc::Rc<crate::uses::Uses>>,
    h: Block,
    pure_only: bool,
) -> Option<(Block, Inst, FxHashSet<Block>, Vec<Value>, FxHashSet<Value>)> {
    if !dt.is_reachable(h) {
        return None;
    }
    let latches: Vec<Block> = cfg
        .pred_iter(h)
        .map(|p| p.block)
        .filter(|&p| dt.is_reachable(p) && dt.block_dominates(h, p))
        .collect();
    if latches.is_empty() {
        return None;
    }
    let mut body: FxHashSet<Block> = FxHashSet::default();
    body.insert(h);
    let mut work = latches;
    while let Some(b) = work.pop() {
        if body.insert(b) {
            work.extend(
                cfg.pred_iter(b)
                    .map(|p| p.block)
                    .filter(|&p| dt.is_reachable(p)),
            );
        }
    }
    // For `pure_only` rounds (`unroll2`/`unroll3`), reject loops with calls
    // or `black_box` before building `outside`/`defs`/`Uses::new`.
    // A panic path (`call panic_*; trap`) never reaches a latch, so it is
    // outside `body` and does not count.
    if pure_only
        && body.iter().any(|&b| {
            func.layout.block_insts(b).any(|i| {
                let op = func.dfg.insts[i].opcode();
                op.is_call() || op == cranelift_codegen::ir::Opcode::BlackBox
            })
        })
    {
        return None;
    }
    let outside: Vec<_> = cfg
        .pred_iter(h)
        .filter(|p| !body.contains(&p.block))
        .collect();
    let [ref e] = outside[..] else {
        return None;
    };
    if !matches!(
        func.dfg.insts[e.inst],
        InstructionData::Jump { .. } | InstructionData::Brif { .. }
    ) {
        return None;
    }
    let pool = &func.dfg.value_lists;
    let calls: Vec<BlockCall> = func.dfg.insts[e.inst]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .filter(|bc| bc.block(pool) == h)
        .copied()
        .collect();
    let [bc] = calls[..] else {
        return None;
    };
    let mut entry = Vec::new();
    for a in bc.args(pool) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        entry.push(func.dfg.resolve_aliases(v));
    }
    let mut defs: FxHashSet<Value> = FxHashSet::default();
    for &b in &body {
        defs.extend(func.dfg.block_params(b).iter().copied());
        for i in func.layout.block_insts(b) {
            defs.extend(func.dfg.inst_results(i).iter().copied());
        }
    }
    // A def "used outside" is any site whose block is not in the body —
    // `uses.sites` already resolves aliases, so this is O(defs x uses)
    // instead of a whole-function scan per header.
    let uses = uses.get_or_insert_with(|| std::rc::Rc::new(crate::uses::Uses::new(func)));
    let mut used_out = FxHashSet::default();
    for &v in &defs {
        if uses.sites(v).iter().any(|&(b, _)| !body.contains(&b)) {
            used_out.insert(v);
        }
    }
    Some((e.block, e.inst, body, entry, used_out))
}

/// Taken successor of terminator `t` and its arguments, if `env` decides it.
fn decide(func: &Function, env: &FxHashMap<Value, u64>, t: Inst) -> Option<(Block, Vec<Value>)> {
    let bc = match func.dfg.insts[t] {
        InstructionData::Jump { destination, .. } => destination,
        InstructionData::Brif { arg, blocks, .. } => {
            blocks[if known(func, env, arg)? != 0 { 0 } else { 1 }]
        }
        InstructionData::BranchTable { arg, table, .. } => {
            let c = known(func, env, arg)?;
            let jt = &func.dfg.jump_tables[table];
            usize::try_from(c)
                .ok()
                .and_then(|c| jt.as_slice().get(c).copied())
                .unwrap_or(jt.default_block())
        }
        _ => return None,
    };
    let pool = &func.dfg.value_lists;
    let mut args = Vec::new();
    for a in bc.args(pool) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        args.push(func.dfg.resolve_aliases(v));
    }
    Some((bc.block(pool), args))
}

/// Walk one trip through the loop from its entry. With `nb`, also emit it
/// into `nb`. Returns the exit block and its (emitted) arguments.
fn trip(
    func: &mut Function,
    nn: &NonNull,
    body: &FxHashSet<Block>,
    h: Block,
    entry: Vec<Value>,
    nb: Option<Block>,
    symon: bool,
    kept: &mut Vec<(Inst, Block, FxHashMap<Value, Value>)>,
) -> Option<(Block, Vec<Value>, FxHashMap<Value, Value>, Option<Block>)> {
    // With `PLIRON_UNROLL_GUARD`, emission moves on to a new block after
    // each guard it keeps (`guard_trap`): `nb` is the block being filled.
    let mut nb = nb;
    let mut guards = 0usize;
    kept.clear();
    let max_exits = max_exits();
    let mut env: FxHashMap<Value, u64> = FxHashMap::default();
    // Nothing below mutates `func` until the walk: one predecessor index
    // serves every query.
    let mut preds: Preds = None;
    // Constants defined before the loop that `known` alone can't see.
    for &b in body {
        for i in func.layout.block_insts(b) {
            for v in func.dfg.inst_values(i) {
                let v = func.dfg.resolve_aliases(v);
                if !env.contains_key(&v)
                    && let Some(c) = cval_p(func, body, v, cval_depth(), &mut preds)
                {
                    env.insert(v, c);
                }
            }
        }
    }
    for &a in &entry {
        if let Some(c) = cval_p(func, body, a, cval_depth(), &mut preds) {
            env.insert(a, c);
        }
    }
    // Block param -> the value it was bound to outside any param (for non-null facts).
    let mut src: FxHashMap<Value, Value> = FxHashMap::default();
    // Original value -> emitted value.
    let mut map: FxHashMap<Value, Value> = FxHashMap::default();
    // Stack-slot addresses of loop values in the current trip, the bytes last
    // stored to each slot byte, and the bytes making up emitted load results.
    let mut slots: FxHashMap<Value, (StackSlot, i64)> = FxHashMap::default();
    let mut mem: FxHashMap<(StackSlot, i64), Byte> = FxHashMap::default();
    let mut vbytes: FxHashMap<Value, Vec<Option<Byte>>> = FxHashMap::default();
    // Loop values that are `outside value + constant` in the current trip
    // (a slice iterator's cursor): `p == end` is decided by the offsets.
    let mut sym: FxHashMap<Value, (Value, i64)> = FxHashMap::default();
    let (mut b, mut args) = (h, entry);
    let (mut visits, mut steps, mut insts, mut decided_brifs) = (0usize, 0usize, 0usize, 0usize);
    let lf = late_fold_on();
    let in_late = IN_LATE.with(|c| c.get());
    // Cap total simulated block visits so an inner cycle inside `body`
    // that never returns to `h` (with constant-folded or empty ops so
    // `insts` never grows) cannot spin forever (rustlantis seed 308218).
    let max_steps = max_iters()
        .saturating_mul(body.len().clamp(1, 128))
        .max(max_iters().saturating_mul(max_iters()));
    loop {
        if !body.contains(&b) {
            if in_late && insts > LATE_INSTS {
                // Only allow exceeding `LATE_INSTS` (up to `MAX_INSTS`) when
                // the loop is tiny (`<= 4` trips) and unrolling eliminated
                // interior branches/bounds checks (`>= 2` extra `brif`s per
                // trip beyond the latch exit test).
                let interior_brifs = decided_brifs.saturating_sub(visits);
                if visits > 4 || interior_brifs < visits.saturating_mul(2) {
                    return why("late_insts");
                }
            }
            let out = args.iter().map(|v| *map.get(v).unwrap_or(v)).collect();
            return Some((b, out, map, nb));
        }
        steps += 1;
        if steps > max_steps {
            return why("steps");
        }
        if b == h {
            visits += 1;
            if visits > max_iters() {
                return why("iters");
            }
        }
        let params = func.dfg.block_params(b).to_vec();
        if params.len() != args.len() {
            return why("arity");
        }
        let bind: Vec<_> = args
            .iter()
            .map(|&a| {
                (
                    known(func, &env, a),
                    *map.get(&a).unwrap_or(&a),
                    *src.get(&a).unwrap_or(&a),
                    addr_of(func, &env, &slots, body, a),
                    if symon { symof(func, body, &sym, a, 6) } else { None },
                )
            })
            .collect();
        for (&p, (c, m, s, sa, sy)) in params.iter().zip(bind) {
            match sa {
                Some(sa) => slots.insert(p, sa),
                None => slots.remove(&p),
            };
            match sy {
                Some(sy) => sym.insert(p, sy),
                None => sym.remove(&p),
            };
            match c {
                Some(c) => env.insert(p, c),
                None => env.remove(&p),
            };
            map.insert(p, m);
            src.insert(p, s);
        }
        let all: Vec<Inst> = func.layout.block_insts(b).collect();
        let (&t, rest) = all.split_last()?;
        for &i in rest {
            let op = func.dfg.insts[i].opcode();
            if op.is_branch() || op.is_terminator() || op.is_return() {
                return why("term in body");
            }
            let rs = func.dfg.inst_results(i).to_vec();
            if rs.len() == 1 {
                match addr_step(func, &env, &slots, body, i) {
                    Some(a) => slots.insert(rs[0], a),
                    None => slots.remove(&rs[0]),
                };
                match if symon { sym_step(func, body, &sym, &env, i) } else { None } {
                    Some(a) => sym.insert(rs[0], a),
                    None => sym.remove(&rs[0]),
                };
            }
            let mut lbytes = None;
            match func.dfg.insts[i] {
                InstructionData::Store {
                    opcode,
                    args,
                    offset,
                    ..
                } => {
                    let n = match opcode {
                        Opcode::Store => func.dfg.value_type(args[0]).bytes(),
                        Opcode::Istore8 => 1,
                        Opcode::Istore16 => 2,
                        Opcode::Istore32 => 4,
                        _ => 0,
                    } as usize;
                    match addr_of(func, &env, &slots, body, args[1]) {
                        Some((ss, o)) if n > 0 => {
                            let o = o.wrapping_add(i64::from(i32::from(offset)));
                            let val = func.dfg.resolve_aliases(args[0]);
                            let bytes: Vec<Option<Byte>> = match known(func, &env, val) {
                                Some(c) if n <= 8 => (0..n)
                                    .map(|k| Some(Byte::C((c >> (8 * k)) as u8)))
                                    .collect(),
                                _ => {
                                    let e = *map.get(&val).unwrap_or(&val);
                                    match vbytes.get(&e) {
                                        Some(b) if b.len() >= n => b[..n].to_vec(),
                                        _ => (0..n).map(|k| Some(Byte::V(e, k as u8))).collect(),
                                    }
                                }
                            };
                            for (k, b) in bytes.into_iter().enumerate() {
                                let key = (ss, o.wrapping_add(k as i64));
                                match b {
                                    Some(b) => mem.insert(key, b),
                                    None => mem.remove(&key),
                                };
                            }
                        }
                        _ => mem.clear(),
                    }
                }
                InstructionData::Load {
                    opcode: Opcode::Load,
                    arg,
                    offset,
                    ..
                } if rs.len() == 1 => {
                    if let Some((ss, o)) = addr_of(func, &env, &slots, body, arg) {
                        let o = o.wrapping_add(i64::from(i32::from(offset)));
                        let ty = func.dfg.value_type(rs[0]);
                        let n = ty.bytes() as usize;
                        let bytes: Vec<Option<Byte>> = (0..n)
                            .map(|k| mem.get(&(ss, o.wrapping_add(k as i64))).copied())
                            .collect();
                        let consts: Option<Vec<u8>> = bytes
                            .iter()
                            .map(|b| match b {
                                Some(Byte::C(c)) => Some(*c),
                                _ => None,
                            })
                            .collect();
                        if let Some(cs) = consts.filter(|_| ty.is_int() && n <= 8) {
                            let c = cs
                                .iter()
                                .enumerate()
                                .fold(0u64, |a, (k, &b)| a | (u64::from(b) << (8 * k)));
                            env.insert(rs[0], c);
                            let v = match nb {
                                Some(nb) => FuncCursor::new(func)
                                    .at_bottom(nb)
                                    .ins()
                                    .iconst(ty, c as i64),
                                None => rs[0],
                            };
                            map.insert(rs[0], v);
                            continue;
                        }
                        if let Some(Some(Byte::V(e, 0))) = bytes.first()
                            && func.dfg.value_type(*e) == ty
                            && bytes
                                .iter()
                                .enumerate()
                                .all(|(k, b)| *b == Some(Byte::V(*e, k as u8)))
                        {
                            env.remove(&rs[0]);
                            map.insert(rs[0], *e);
                            continue;
                        }
                        if bytes.iter().any(Option::is_some) {
                            lbytes = Some(bytes);
                        }
                    }
                }
                _ => {
                    let op = func.dfg.insts[i].opcode();
                    if op.is_call() || op.can_store() || op.other_side_effects() {
                        mem.clear();
                    }
                }
            }
            let c = if rs.len() == 1 {
                let f: &Function = func;
                eval(
                    f,
                    &env,
                    &|x| nn.is(f, *src.get(&f.dfg.resolve_aliases(x)).unwrap_or(&x)),
                    &|_| None,
                    i,
                )
            } else {
                None
            };
            let c = c.or_else(|| if symon { sym_cmp(func, body, &sym, i) } else { None });
            if let Some(c) = c {
                env.insert(rs[0], c);
                let v = match nb {
                    // `env` only tracks 64 bits; folding a wider result would
                    // fabricate the high half (and `iconst` tops out at i64).
                    Some(nb) => {
                        let ty = func.dfg.value_type(rs[0]);
                        if ty.bits() > 64 {
                            map.insert(rs[0], rs[0]);
                            continue;
                        }
                        FuncCursor::new(func)
                            .at_bottom(nb)
                            .ins()
                            .iconst(ty, c as i64)
                    }
                    None => rs[0],
                };
                map.insert(rs[0], v);
                continue;
            }
            for r in &rs {
                env.remove(r);
            }
            let free_vec_bitcast = lf
                && matches!(
                    func.dfg.insts[i],
                    InstructionData::LoadNoOffset {
                        opcode: Opcode::Bitcast,
                        arg,
                        ..
                    } if rs.len() == 1
                        && func.dfg.value_type(rs[0]).is_vector()
                        && func.dfg.value_type(arg).is_vector()
                );
            if !free_vec_bitcast {
                insts += 1;
                if insts > max_insts() {
                    return why("insts");
                }
            }
            if let Some(nb) = nb {
                let ni = func.dfg.clone_inst(i);
                // `-g`: the copy is the same source operation.
                func.set_srcloc(ni, func.srcloc(i));
                let vals: Vec<Value> = func
                    .dfg
                    .inst_values(ni)
                    .map(|v| {
                        let v = func.dfg.resolve_aliases(v);
                        *map.get(&v).unwrap_or(&v)
                    })
                    .collect();
                func.dfg.overwrite_inst_values(ni, vals.into_iter());
                func.layout.append_inst(ni, nb);
                let nrs = func.dfg.inst_results(ni).to_vec();
                if let Some(b) = lbytes {
                    vbytes.insert(nrs[0], b);
                }
                for (r, nr) in rs.into_iter().zip(nrs) {
                    map.insert(r, nr);
                }
            } else {
                if let Some(b) = lbytes {
                    vbytes.insert(rs[0], b);
                }
                for r in rs {
                    map.insert(r, r);
                }
            }
        }
        let decided = decide(func, &env, t);
        if decided.is_some()
            && matches!(func.dfg.insts[t], InstructionData::Brif { .. })
        {
            decided_brifs += 1;
        }
        let mut d = decided.or_else(|| {
            merge_arms(func, nb, &mut env, &mut map, &mut src, &mut slots, &mut insts, t)
        });
        if d.is_none() && guard_on() && guards < MAX_GUARDS {
            if let Some((g, next)) = guard_trap(func, body, &map, t, nb) {
                guards += 1;
                nb = next;
                d = Some(g);
            }
        }
        if d.is_none() && kept.len() < max_exits {
            if let Some((g, next, xb)) = keep_exit(func, body, &map, t, nb) {
                kept.push((t, xb, map.clone()));
                nb = next;
                d = Some(g);
            }
        }
        let Some(d) = d else {
            return why(&format!("undecided {b} {}", func.dfg.display_inst(t)));
        };
        (b, args) = d;
    }
}

/// `PLIRON_UNROLL_GUARD=1` (opt-in): a branch the trip cannot decide is
/// kept when one side leaves the loop into a block that only traps
/// (`call panic_bounds_check(..); trap`): the copy keeps the test, with a
/// clone of the trapping block of its own, and the trip goes on along the
/// other side. rustfft's `for chunk in 0..4 { .. twiddle_chunk[4 * chunk
/// - 1] .. }` under `chunks_exact(15)` checks the chunk's length, which
/// the trip does not know (the iterator's `None` join hides that it is
/// 15), and stayed a loop that kept its `[__m256d; 16]` in memory.
///
/// `PLIRON_UNROLL_GUARD_A64` (default on since 2026-12-25) is the same for
/// an aarch64 function (crc32fast's `calculate_pmull`: `a[..16]` in its
/// 16-stream loop); `PLIRON_UNROLL_GUARD=0` is off on every target.
fn guard_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_GUARD", "1"));
    static X64: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_GUARD_X64", "1"));
    static A64: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_GUARD_A64", "1"));
    static OFF: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_GUARD", "0"));
    !*OFF && (*ON || (*X64 && TARGET_X64.with(|c| c.get())) || (*A64 && TARGET_A64.with(|c| c.get())))
}

/// `PLIRON_UNROLL_SYMSEL=1` (any target) or `PLIRON_UNROLL_SYMSEL_A64`
/// (aarch64, default on since 2026-12-25; `PLIRON_UNROLL_SYMSEL=0` off): a `select` whose condition the trip knows is the symbolic
/// cursor of the arm it picks (`sym_step`).
fn symsel_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_SYMSEL", "1"));
    static A64: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_SYMSEL_A64", "1"));
    static OFF: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_SYMSEL", "0"));
    !*OFF && (*ON || (*A64 && TARGET_A64.with(|c| c.get())))
}

thread_local! {
    /// The function being optimized is for x86-64 (`set_target_x64`).
    static TARGET_X64: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The function being optimized is for aarch64 (`set_target_a64`).
    static TARGET_A64: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// As `set_target_x64`, for the `_A64` spellings of `PLIRON_UNROLL_GUARD`,
/// `PLIRON_UNROLL_SYMSEL` and `PLIRON_UNROLL_LOOPS`.
pub fn set_target_a64(on: bool) {
    TARGET_A64.with(|c| c.set(on));
}

/// The pipeline says whether the function is for x86-64 before each
/// round: `PLIRON_UNROLL_GUARD_X64` (default on since 2026-12-22, `=0`
/// off) is `PLIRON_UNROLL_GUARD` there, where it was measured.
pub fn set_target_x64(on: bool) {
    TARGET_X64.with(|c| c.set(on));
}

/// `b` is the trapping side `guard_trap` takes: outside `body`, no
/// parameters, no branch, ending in `trap`.
fn trap_only(func: &Function, body: &FxHashSet<Block>, b: Block) -> bool {
    !body.contains(&b)
        && func.dfg.num_block_params(b) == 0
        && func.layout.last_inst(b).is_some_and(|l| func.dfg.insts[l].opcode() == Opcode::Trap)
        && func.layout.block_insts(b).all(|i| {
            let op = func.dfg.insts[i].opcode();
            op == Opcode::Trap || !(op.is_branch() || op.is_terminator() || op.is_return())
        })
}

/// Guards one unroll may keep.
const MAX_GUARDS: usize = 64;

/// The trap side of `t` for `PLIRON_UNROLL_GUARD`: `t` is `brif` with one
/// successor outside `body` that takes no arguments and holds no branch,
/// ending in `trap`. Returns the other side and, when emitting, the block
/// emission continues in (`nb` ends in the kept `brif`; the trapping block
/// is cloned with the trip's values).
fn guard_trap(
    func: &mut Function,
    body: &FxHashSet<Block>,
    map: &FxHashMap<Value, Value>,
    t: Inst,
    nb: Option<Block>,
) -> Option<((Block, Vec<Value>), Option<Block>)> {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let traps = |b: Block| trap_only(func, body, b);
    let (tb, fb) = (blocks[0], blocks[1]);
    let (trap_side, go) = match (traps(tb.block(pool)), traps(fb.block(pool))) {
        (true, false) if tb.args(pool).next().is_none() => (0, fb),
        (false, true) if fb.args(pool).next().is_none() => (1, tb),
        _ => return None,
    };
    let mut args = Vec::new();
    for a in go.args(pool) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        args.push(func.dfg.resolve_aliases(v));
    }
    let next_b = go.block(pool);
    let tblock = blocks[trap_side].block(pool);
    let Some(cur) = nb else {
        return Some(((next_b, args), None));
    };
    let mapv = |func: &Function, v: Value| {
        let v = func.dfg.resolve_aliases(v);
        *map.get(&v).unwrap_or(&v)
    };
    let cold = func.dfg.make_block();
    func.layout.append_block(cold);
    func.layout.set_cold(cold);
    let tinsts: Vec<Inst> = func.layout.block_insts(tblock).collect();
    let mut cmap: FxHashMap<Value, Value> = FxHashMap::default();
    for i in tinsts {
        let ni = func.dfg.clone_inst(i);
        func.set_srcloc(ni, func.srcloc(i));
        let vals: Vec<Value> = func
            .dfg
            .inst_values(ni)
            .map(|v| {
                let r = func.dfg.resolve_aliases(v);
                cmap.get(&r).copied().unwrap_or_else(|| mapv(func, r))
            })
            .collect();
        func.dfg.overwrite_inst_values(ni, vals.into_iter());
        func.layout.append_inst(ni, cold);
        let (rs, nrs) = (func.dfg.inst_results(i).to_vec(), func.dfg.inst_results(ni).to_vec());
        for (r, nr) in rs.into_iter().zip(nrs) {
            cmap.insert(r, nr);
        }
    }
    let next = func.dfg.make_block();
    func.layout.insert_block_after(next, cur);
    let c = mapv(func, arg);
    let mut pos = FuncCursor::new(func).at_bottom(cur);
    if trap_side == 0 {
        pos.ins().brif(c, cold, &[], next, &[]);
    } else {
        pos.ins().brif(c, next, &[], cold, &[]);
    }
    Some(((next_b, args), Some(next)))
}

/// `PLIRON_UNROLL_EXITS=<n>` (opt-in, off by default): a full unroll may
/// keep up to `n` branches the trip cannot decide whose other side leaves
/// the loop (a search loop's data exit: httparse's `offsetnz` scans the
/// eight bytes of a `u64` with `iter().copied().enumerate()` and returns
/// at the first non-zero one). LLVM unrolls such loops fully and keeps
/// the exits; the copies fold to one `tst` a byte. Taken only when no
/// loop value is used past the loop except through exit edge arguments
/// (`run_round` checks `used_out`).
fn max_exits() -> usize {
    static V: pliron_cfg::EnvMemo<usize> = pliron_cfg::EnvMemo::new(|| {
        crate::env_get("PLIRON_UNROLL_EXITS").and_then(|v| v.parse().ok()).unwrap_or(0)
    });
    *V
}

/// The kept exit for `PLIRON_UNROLL_EXITS`: `t` is `brif` with exactly one
/// successor outside `body`. Returns the in-loop side and, when emitting,
/// the block emission continues in (`nb` ends in `brif c', exit(args'),
/// next`, the exit's arguments mapped to this trip's values).
fn keep_exit(
    func: &mut Function,
    body: &FxHashSet<Block>,
    map: &FxHashMap<Value, Value>,
    t: Inst,
    nb: Option<Block>,
) -> Option<((Block, Vec<Value>), Option<Block>, Block)> {
    let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let (tb, fb) = (blocks[0], blocks[1]);
    let (exit_side, go) = match (body.contains(&tb.block(pool)), body.contains(&fb.block(pool))) {
        (false, true) => (0, fb),
        (true, false) => (1, tb),
        _ => return None,
    };
    let mut args = Vec::new();
    for a in go.args(pool) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        args.push(func.dfg.resolve_aliases(v));
    }
    let next_b = go.block(pool);
    let xb = blocks[exit_side];
    let xblock = xb.block(pool);
    // A block the guard rule takes is never a kept exit, even once the
    // walk has spent its guards: `close_exits` would give it a parameter
    // between the probe and the emitting walk, which then refuses it as a
    // guard from the first branch on and decides differently (rav1e's
    // `cdef_analyze_superblock`: `run_round`'s `trip(..).unwrap()`).
    if guard_on() && trap_only(func, body, xblock) {
        return None;
    }
    let mut xargs = Vec::new();
    for a in xb.args(pool) {
        let BlockArg::Value(v) = a else {
            return None;
        };
        xargs.push(func.dfg.resolve_aliases(v));
    }
    let Some(cur) = nb else {
        return Some(((next_b, args), None, xblock));
    };
    let mapv = |v: Value| *map.get(&v).unwrap_or(&v);
    let xargs: Vec<BlockArg> = xargs.into_iter().map(|v| BlockArg::Value(mapv(v))).collect();
    let next = func.dfg.make_block();
    func.layout.insert_block_after(next, cur);
    let c = mapv(func.dfg.resolve_aliases(arg));
    let mut pos = FuncCursor::new(func).at_bottom(cur);
    if exit_side == 0 {
        pos.ins().brif(c, xblock, &xargs, next, &[]);
    } else {
        pos.ins().brif(c, next, &[], xblock, &xargs);
    }
    Some(((next_b, args), Some(next), xblock))
}

/// Loop-closed form for the exits `PLIRON_UNROLL_EXITS` keeps: every use
/// past the loop of a loop value must lie under one kept exit block `X`
/// whose only predecessor is the loop branch that leaves to it; `X` then
/// takes the value as a new parameter (the original edge passes it), so
/// each unrolled copy's exit edge passes its own. `false` (nothing
/// changed) when a use is elsewhere.
fn close_exits(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    uses: &crate::uses::Uses,
    h: Block,
    body: &FxHashSet<Block>,
    kept: &[(Inst, Block, FxHashMap<Value, Value>)],
    used_out: &FxHashSet<Value>,
    last: &FxHashMap<Value, Value>,
) -> bool {
    // A value every exit sees as one value from outside the loop (a
    // parameter the loop passes along unchanged) is that value past the
    // loop, whichever exit was taken.
    let outside = |w: Value| match func.dfg.value_def(w) {
        cranelift_codegen::ir::ValueDef::Result(i, _) => {
            func.layout.inst_block(i).is_some_and(|b| !body.contains(&b))
        }
        cranelift_codegen::ir::ValueDef::Param(b, _) => !body.contains(&b),
        _ => false,
    };
    let mut same: Vec<(Value, Value)> = Vec::new();
    for &v in used_out {
        let Some(&w) = last.get(&v) else { continue };
        if outside(w) && kept.iter().all(|(_, _, m)| m.get(&v) == Some(&w)) {
            same.push((v, w));
        }
    }
    let mut xs: Vec<(Inst, Block)> = Vec::new();
    for &(t, x, _) in kept {
        if xs.iter().any(|&(_, y)| y == x) {
            continue;
        }
        // Every edge into `x` leaves the loop (a dedicated exit): each
        // passes its own value of what `x`'s region reads.
        if !cfg.pred_iter(x).all(|p| {
            body.contains(&p.block)
                && matches!(func.dfg.insts[p.inst], InstructionData::Jump { .. } | InstructionData::Brif { .. })
        }) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unroll", "close_exits: exit {x} is also entered from outside the loop");
            }
            return false;
        }
        xs.push((t, x));
    }
    // Blocks a kept exit reaches without re-entering the loop: a use
    // outside them sees only the last trip (the rewrite in `run_round`).
    let mut reach: Option<FxHashSet<Block>> = None;
    let reach_of = |func: &Function| -> Option<FxHashSet<Block>> {
        let mut seen: FxHashSet<Block> = FxHashSet::default();
        let mut stack: Vec<Block> = xs.iter().map(|&(_, x)| x).collect();
        while let Some(b) = stack.pop() {
            if body.contains(&b) || !seen.insert(b) {
                continue;
            }
            if seen.len() > 4096 {
                return None;
            }
            if let Some(t) = func.layout.last_inst(b) {
                for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                    stack.push(bc.block(&func.dfg.value_lists));
                }
            }
        }
        Some(seen)
    };
    // (exit, value, use sites), decided before anything changes.
    let mut plan: Vec<(usize, Value, Vec<Inst>)> = Vec::new();
    // (merge, value, use sites): `PLIRON_UNROLL_EXITMERGE`.
    let mut merges: Vec<(Block, Value, Vec<Inst>)> = Vec::new();
    let exitmerge = exitmerge_on();
    let mut vals: Vec<Value> =
        used_out.iter().copied().filter(|v| !same.iter().any(|(s, _)| s == v)).collect();
    vals.sort();
    for v in vals {
        for &(b, i) in uses.sites(v) {
            if body.contains(&b) {
                continue;
            }
            let Some(k) = xs.iter().position(|&(_, x)| dt.block_dominates(x, b)) else {
                if reach.is_none() {
                    match reach_of(func) {
                        Some(r) => reach = Some(r),
                        None => return false,
                    }
                }
                if reach.as_ref().is_some_and(|r| !r.contains(&b)) {
                    continue;
                }
                if exitmerge {
                    let r = reach.as_ref().unwrap();
                    if let Some(m) = exit_merge(cfg, dt, h, body, &xs, r, b) {
                        match merges.iter_mut().find(|(n, w, _)| *n == m && *w == v) {
                            Some((_, _, is)) => {
                                if !is.contains(&i) {
                                    is.push(i);
                                }
                            }
                            None => merges.push((m, v, vec![i])),
                        }
                        continue;
                    }
                }
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::unroll", "close_exits: {v} used in {b} under no kept exit");
                }
                return false;
            };
            match plan.iter_mut().find(|(j, w, _)| *j == k && *w == v) {
                Some((_, _, is)) => {
                    if !is.contains(&i) {
                        is.push(i);
                    }
                }
                None => plan.push((k, v, vec![i])),
            }
        }
    }
    // A merge's edge from under kept exit `k` passes `k`'s parameter for
    // the value: make sure that parameter exists.
    for (m, v, _) in &merges {
        for p in cfg.pred_iter(*m) {
            if let Some(k) = xs.iter().position(|&(_, x)| dt.block_dominates(x, p.block)) {
                if !plan.iter().any(|(j, w, _)| *j == k && w == v) {
                    plan.push((k, *v, Vec::new()));
                }
            }
        }
    }
    for &(v, w) in &same {
        let sites: Vec<Inst> = uses
            .sites(v)
            .iter()
            .filter(|(b, _)| !body.contains(b))
            .map(|&(_, i)| i)
            .collect();
        for i in sites {
            let vals: Vec<Value> = func
                .dfg
                .inst_values(i)
                .map(|a| if func.dfg.resolve_aliases(a) == v { w } else { a })
                .collect();
            func.dfg.overwrite_inst_values(i, vals.into_iter());
        }
    }
    let mut params: FxHashMap<(usize, Value), Value> = FxHashMap::default();
    for (k, v, is) in plan {
        let (t, x) = xs[k];
        let ty = func.dfg.value_type(v);
        let p = func.dfg.append_block_param(x, ty);
        params.insert((k, v), p);
        for i in is {
            let vals: Vec<Value> = func
                .dfg
                .inst_values(i)
                .map(|a| if func.dfg.resolve_aliases(a) == v { p } else { a })
                .collect();
            func.dfg.overwrite_inst_values(i, vals.into_iter());
        }
        let _ = t;
        let pis: Vec<Inst> = cfg.pred_iter(x).map(|p| p.inst).collect();
        let mut done: Vec<Inst> = Vec::new();
        for pi in pis {
            if done.contains(&pi) {
                continue;
            }
            done.push(pi);
            let dfg = &mut func.dfg;
            for bc in dfg.insts[pi].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                if bc.block(&dfg.value_lists) == x {
                    bc.append_argument(v, &mut dfg.value_lists);
                }
            }
        }
    }
    // SSA repair at a merge of kept exits and the final path: the merge
    // takes the value as a parameter; an edge from under kept exit `k`
    // passes `k`'s parameter, any other edge (the path out of the last
    // trip) passes `v`, which `run_round` then reads as the last trip's.
    for (m, v, is) in merges {
        let ty = func.dfg.value_type(v);
        let q = func.dfg.append_block_param(m, ty);
        for i in is {
            let vals: Vec<Value> = func
                .dfg
                .inst_values(i)
                .map(|a| if func.dfg.resolve_aliases(a) == v { q } else { a })
                .collect();
            func.dfg.overwrite_inst_values(i, vals.into_iter());
        }
        let preds: Vec<(Block, Inst)> = cfg.pred_iter(m).map(|p| (p.block, p.inst)).collect();
        let mut done: Vec<Inst> = Vec::new();
        for (pb, pi) in preds {
            if done.contains(&pi) {
                continue;
            }
            done.push(pi);
            let arg = match xs.iter().position(|&(_, x)| dt.block_dominates(x, pb)) {
                Some(k) => params[&(k, v)],
                None => v,
            };
            let dfg = &mut func.dfg;
            for bc in dfg.insts[pi].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                if bc.block(&dfg.value_lists) == m {
                    bc.append_argument(arg, &mut dfg.value_lists);
                }
            }
        }
    }
    true
}

/// `PLIRON_UNROLL_EXITMERGE` (default on since 2026-12-23, `=0` off): a use past the loop that no kept
/// exit dominates but a kept exit reaches (httparse's `offsetnz`: the
/// found-a-byte exit and the scanned-all-eight exit join before the
/// carried byte is read) goes through a merge block.
fn exitmerge_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_EXITMERGE", "1"));
    *ON
}

/// The merge for a use in `b` (`close_exits`): `b` or a dominator of it,
/// outside the loop, whose every predecessor lies under one kept exit or
/// under the loop header but where no kept exit reaches (the last trip's
/// way out). `None` when there is no such block within a few steps.
#[allow(clippy::too_many_arguments)]
fn exit_merge(
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    xs: &[(Inst, Block)],
    reach: &FxHashSet<Block>,
    b: Block,
) -> Option<Block> {
    let mut m = b;
    for _ in 0..16 {
        if body.contains(&m) || !reach.contains(&m) {
            return None;
        }
        let mut any_x = false;
        let ok = cfg.pred_iter(m).all(|p| {
            if body.contains(&p.block) {
                return false;
            }
            if xs.iter().any(|&(_, x)| dt.block_dominates(x, p.block)) {
                any_x = true;
                return true;
            }
            !reach.contains(&p.block) && dt.block_dominates(h, p.block)
        });
        if ok && any_x {
            return Some(m);
        }
        if pliron_cfg::tracing_on() {
            let ps: Vec<String> = cfg
                .pred_iter(m)
                .map(|p| {
                    format!(
                        "{}(body={} x={} reach={} h={})",
                        p.block,
                        body.contains(&p.block),
                        xs.iter().any(|&(_, x)| dt.block_dominates(x, p.block)),
                        reach.contains(&p.block),
                        dt.block_dominates(h, p.block)
                    )
                })
                .collect();
            tracing::trace!(target: "pliron::unroll", "exit_merge: {m} no: {}", ps.join(" "));
        }
        m = dt.idom(m)?;
    }
    None
}

/// `brif c, B(t_args), B(f_args)` whose arms reconverge on one block: the
/// trip doesn't need `c` decided — the merged edge binds each param of
/// `B` to `select c, t_j, f_j`. Binary-search bodies update `base`/`size`
/// through exactly this diamond (`Ordering`'s `cmp == Greater` pick)
/// before `ifconv`/`armmerge` can flatten it, and the trip count doesn't
/// depend on which arm runs — letting `trip` through unrolls
/// `unicode_data`'s `skip_search`/`binary_search` loops into the
/// select-chain LLVM emits.
///
/// Emitting: each differing param gets a real `select` appended to `nb`
/// (right after the current block's clones, so operands dominate it).
/// Feasibility (no `nb`): the arg maps to the param itself with its
/// env/map/src/slot facts cleared — self-binding reads "unknown".
///
/// The emission `trip` is `unwrap`ed after the feasibility `trip` runs —
/// so every check here is decided before any `select` is emitted, and
/// the checks don't depend on `nb`: feasibility failing means emission
/// would have failed identically (select insts still count toward
/// `max_insts` in both modes to keep that true).
fn merge_arms(
    func: &mut Function,
    nb: Option<Block>,
    env: &mut FxHashMap<Value, u64>,
    map: &mut FxHashMap<Value, Value>,
    src: &mut FxHashMap<Value, Value>,
    slots: &mut FxHashMap<Value, (StackSlot, i64)>,
    insts: &mut usize,
    t: Inst,
) -> Option<(Block, Vec<Value>)> {
    if !crate::pass_enabled("PLIRON_UNROLL_MERGE") {
        return None;
    }
    let InstructionData::Brif { arg: c, blocks, .. } = func.dfg.insts[t] else {
        return None;
    };
    let pool = &func.dfg.value_lists;
    let dst = blocks[0].block(pool);
    if dst != blocks[1].block(pool) {
        return None;
    }
    let c = func.dfg.resolve_aliases(c);
    let ce = *map.get(&c).unwrap_or(&c);
    let cty = func.dfg.value_type(ce);
    // `select`'s cond must be i8.
    if !(cty.is_int() && cty.bits() == 8) {
        return None;
    }
    let params: Vec<Value> = func.dfg.block_params(dst).to_vec();
    let mut arms = Vec::with_capacity(2);
    for bc in &blocks {
        let mut v = Vec::with_capacity(params.len());
        for a in bc.args(pool) {
            let BlockArg::Value(x) = a else {
                return None;
            };
            v.push(func.dfg.resolve_aliases(x));
        }
        arms.push(v);
    }
    let [targs, fargs] = &arms[..] else { return None };
    if targs.len() != params.len() || fargs.len() != params.len() {
        return None;
    }
    // Validate the whole merge first — a `select` emitted for an early
    // param must not be orphaned by a later param's bail (the emitting
    // caller cannot fail).
    let mut plan: Vec<Value> = Vec::with_capacity(targs.len());
    let mut picks: Vec<(usize, Value, Value)> = Vec::new();
    for (j, (&ta, &fa)) in targs.iter().zip(fargs).enumerate() {
        if ta == fa {
            plan.push(ta);
            continue;
        }
        let (te, fe) = (*map.get(&ta).unwrap_or(&ta), *map.get(&fa).unwrap_or(&fa));
        if te == fe {
            plan.push(te);
            continue;
        }
        if let (Some(k), Some(k2)) = (known(func, env, ta), known(func, env, fa))
            && k == k2
        {
            // Both arms fold to the same constant — keep it env-known.
            plan.push(ta);
            continue;
        }
        let ty = func.dfg.value_type(params[j]);
        if !(ty.is_int() || ty.is_float()) {
            return None;
        }
        picks.push((j, te, fe));
        plan.push(params[j]);
    }
    if picks.len() > 8 {
        // A select per param per level blows up the straight-line clone —
        // binary-search diamonds carry a handful.
        return None;
    }
    *insts += picks.len();
    if *insts > max_insts() {
        return None;
    }
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
    {
        tracing::debug!(
            target: "pliron::unroll",
            "unroll: merge {} param(s) through brif {}",
            picks.len(),
            func.dfg.display_inst(t)
        );
    }
    if let Some(nb) = nb {
        for &(j, te, fe) in &picks {
            plan[j] = FuncCursor::new(func)
                .at_bottom(nb)
                .ins()
                .select(ce, te, fe);
        }
    } else {
        // Self-binding: clear facts a stale trip left on the param so
        // the bind reads it as a fresh unknown.
        for &(j, _, _) in &picks {
            let p = params[j];
            env.remove(&p);
            map.remove(&p);
            src.remove(&p);
            slots.remove(&p);
        }
    }
    Some((dst, plan))
}

fn why<T>(r: &str) -> Option<T> {
    if pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::unroll", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unroll", "unroll: no: {r}")
        };
    }
    None
}

/// Constant value of `v`, defined outside `body`, folding a few integer ops
/// (and `(x + c) - x`) and block params whose every incoming argument folds to
/// the same constant.
/// `v` as `base + offset`: `base` is defined outside the loop, `offset`
/// wraps in `v`'s width. Loop values answer from `sym` (the current
/// trip's bindings); outside values peel their own `iadd`/`isub` of a
/// constant.
fn symof(
    func: &Function,
    body: &FxHashSet<Block>,
    sym: &FxHashMap<Value, (Value, i64)>,
    v: Value,
    depth: u32,
) -> Option<(Value, i64)> {
    use cranelift_codegen::ir::ValueDef;
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.bits() > 64 {
        return None;
    }
    if let Some(&s) = sym.get(&v) {
        return Some(s);
    }
    match func.dfg.value_def(v) {
        ValueDef::Result(i, 0) => {
            if func.layout.inst_block(i).is_some_and(|b| body.contains(&b)) {
                return None;
            }
            if depth > 0
                && let InstructionData::Binary { opcode, args } = func.dfg.insts[i]
                && matches!(opcode, Opcode::Iadd | Opcode::Isub)
            {
                let k = |x: Value| cval(func, body, x, 4).map(|c| c as i64);
                let peeled = match (opcode, k(args[0]), k(args[1])) {
                    (Opcode::Iadd, _, Some(c)) => Some((args[0], c)),
                    (Opcode::Iadd, Some(c), _) => Some((args[1], c)),
                    (Opcode::Isub, _, Some(c)) => Some((args[0], c.wrapping_neg())),
                    _ => None,
                };
                if let Some((x, c)) = peeled
                    && let Some((base, o)) = symof(func, body, sym, x, depth - 1)
                {
                    return Some((base, o.wrapping_add(c)));
                }
            }
            Some((v, 0))
        }
        ValueDef::Param(b, _) if !body.contains(&b) => Some((v, 0)),
        _ => None,
    }
}

/// The `base + offset` of loop instruction `i`'s result, if it steps a
/// tracked value by a known constant.
fn sym_step(
    func: &Function,
    body: &FxHashSet<Block>,
    sym: &FxHashMap<Value, (Value, i64)>,
    env: &FxHashMap<Value, u64>,
    i: Inst,
) -> Option<(Value, i64)> {
    let k = |x: Value| known(func, env, x).map(|c| c as i64);
    // `PLIRON_UNROLL_SYMSEL=1`: a `select` the trip decides is the cursor
    // it picks (zip's `Option` join passes `select(p == end, p, p + 16)`).
    if let InstructionData::Ternary { opcode: Opcode::Select, args } = func.dfg.insts[i]
        && symsel_on()
        && let Some(c) = k(args[0])
    {
        return symof(func, body, sym, args[if c != 0 { 1 } else { 2 }], 6);
    }
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    let (x, c) = match (opcode, k(args[0]), k(args[1])) {
        (Opcode::Iadd, _, Some(c)) => (args[0], c),
        (Opcode::Iadd, Some(c), _) => (args[1], c),
        (Opcode::Isub, _, Some(c)) => (args[0], c.wrapping_neg()),
        _ => return None,
    };
    let (base, o) = symof(func, body, sym, x, 6)?;
    Some((base, o.wrapping_add(c)))
}

/// `icmp eq/ne` of two values on the same base: equal exactly when the
/// offsets agree in the operands' width (no wrap assumption needed).
fn sym_cmp(
    func: &Function,
    body: &FxHashSet<Block>,
    sym: &FxHashMap<Value, (Value, i64)>,
    i: Inst,
) -> Option<u64> {
    use cranelift_codegen::ir::condcodes::IntCC;
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
        return None;
    };
    if !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
        return None;
    }
    let (bx, ox) = symof(func, body, sym, args[0], 6)?;
    let (by, oy) = symof(func, body, sym, args[1], 6)?;
    if bx != by {
        return None;
    }
    let w = func.dfg.value_type(func.dfg.resolve_aliases(args[0])).bits();
    let d = ox.wrapping_sub(oy) as u64;
    let d = if w >= 64 { d } else { d & ((1u64 << w) - 1) };
    Some(u64::from((d == 0) == (cond == IntCC::Equal)))
}

fn cval(func: &Function, body: &FxHashSet<Block>, v: Value, depth: u32) -> Option<u64> {
    cval_p(func, body, v, depth, &mut None)
}

/// Each block's branching predecessors (their terminators, layout order),
/// built on the first block-param query of an unmutated `func`.
type Preds = Option<FxHashMap<Block, Vec<Inst>>>;

fn preds_of<'a>(func: &Function, preds: &'a mut Preds) -> &'a FxHashMap<Block, Vec<Inst>> {
    preds.get_or_insert_with(|| {
        let mut m: FxHashMap<Block, Vec<Inst>> = FxHashMap::default();
        for p in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(p) else { continue };
            for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                let v = m.entry(bc.block(&func.dfg.value_lists)).or_default();
                if v.last() != Some(&t) {
                    v.push(t);
                }
            }
        }
        m
    })
}

/// `cval` sharing a predecessor index across calls on one unmutated `func`.
/// A param's answer is the one constant every incoming edge agrees on, so
/// visiting the edges through the index finds the same answer as the
/// whole-layout scan it replaces.
fn cval_p(func: &Function, body: &FxHashSet<Block>, v: Value, depth: u32, preds: &mut Preds) -> Option<u64> {
    CVAL_WORK.with(|c| c.set(CVAL_BUDGET));
    cv(func, body, v, depth, preds)
}

thread_local! {
    /// Steps left to one top-level `cval_p` (`cv` and `edge_feasible`
    /// calls): with `PLIRON_UNROLL_PATHVAL` a query fans out over
    /// predecessors as well as operands.
    static CVAL_WORK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
const CVAL_BUDGET: u32 = 512;

/// The trip walk's look-back depth for a loop's entry values: deeper with
/// `PLIRON_UNROLL_PATHVAL`, whose edge tests cost depth too.
fn cval_depth() -> u32 {
    if pathval_on() { 14 } else { 6 }
}

fn spend() -> bool {
    CVAL_WORK.with(|c| {
        let n = c.get();
        c.set(n.saturating_sub(1));
        n > 0
    })
}

fn cv(func: &Function, body: &FxHashSet<Block>, v: Value, depth: u32, preds: &mut Preds) -> Option<u64> {
    use cranelift_codegen::ir::{Opcode, ValueDef};
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.bits() > 64 || depth == 0 || !spend() {
        return None;
    }
    let w = ty.bits();
    let m = |x: u64| if w >= 64 { x } else { x & ((1u64 << w) - 1) };
    match func.dfg.value_def(v) {
        ValueDef::Result(i, 0) => {
            if func.layout.inst_block(i).is_some_and(|b| body.contains(&b)) {
                return None;
            }
            match func.dfg.insts[i] {
                InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm,
                } => Some(m(imm.bits() as u64)),
                InstructionData::Binary { opcode, args } => {
                    let (x, y) = (
                        func.dfg.resolve_aliases(args[0]),
                        func.dfg.resolve_aliases(args[1]),
                    );
                    if opcode == Opcode::Isub
                        && let Some(xi) = func.dfg.value_def(x).inst()
                        && let InstructionData::Binary {
                            opcode: Opcode::Iadd,
                            args: [p, q],
                        } = func.dfg.insts[xi]
                    {
                        let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
                        if p == y {
                            return cv(func, body, q, depth - 1, preds);
                        }
                        if q == y {
                            return cv(func, body, p, depth - 1, preds);
                        }
                    }
                    let a = cv(func, body, x, depth - 1, preds)?;
                    let b = cv(func, body, y, depth - 1, preds)?;
                    Some(m(match opcode {
                        Opcode::Iadd => a.wrapping_add(b),
                        Opcode::Isub => a.wrapping_sub(b),
                        Opcode::Imul => a.wrapping_mul(b),
                        Opcode::Udiv if b != 0 => a / b,
                        Opcode::Urem if b != 0 => a % b,
                        Opcode::Band => a & b,
                        Opcode::Bor => a | b,
                        Opcode::Bxor => a ^ b,
                        Opcode::Ishl if pathval_on() => a.wrapping_shl((b % w as u64) as u32),
                        Opcode::Ushr if pathval_on() => a.wrapping_shr((b % w as u64) as u32),
                        _ => return None,
                    }))
                }
                // `PLIRON_UNROLL_PATHVAL`: the ops a range iterator's trip
                // count is computed with ahead of the egraph (`StepBy`'s
                // `(end - start) / step` and its remainder test).
                InstructionData::Unary { opcode: op @ (Opcode::Ireduce | Opcode::Uextend | Opcode::Sextend), arg }
                    if pathval_on() =>
                {
                    let sw = func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits();
                    let a = cv(func, body, arg, depth - 1, preds)?;
                    Some(m(if op == Opcode::Sextend && sw < 64 {
                        (((a << (64 - sw)) as i64) >> (64 - sw)) as u64
                    } else {
                        a
                    }))
                }
                InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args } if pathval_on() => {
                    use cranelift_codegen::ir::condcodes::IntCC;
                    let sw = func.dfg.value_type(func.dfg.resolve_aliases(args[0])).bits();
                    let a = cv(func, body, args[0], depth - 1, preds)?;
                    let b = cv(func, body, args[1], depth - 1, preds)?;
                    let sx = |x: u64| if sw >= 64 { x as i64 } else { ((x << (64 - sw)) as i64) >> (64 - sw) };
                    let r = match cond {
                        IntCC::Equal => a == b,
                        IntCC::NotEqual => a != b,
                        IntCC::UnsignedLessThan => a < b,
                        IntCC::UnsignedLessThanOrEqual => a <= b,
                        IntCC::UnsignedGreaterThan => a > b,
                        IntCC::UnsignedGreaterThanOrEqual => a >= b,
                        IntCC::SignedLessThan => sx(a) < sx(b),
                        IntCC::SignedLessThanOrEqual => sx(a) <= sx(b),
                        IntCC::SignedGreaterThan => sx(a) > sx(b),
                        IntCC::SignedGreaterThanOrEqual => sx(a) >= sx(b),
                    };
                    Some(r as u64)
                }
                InstructionData::Ternary { opcode: Opcode::Select, args } if pathval_on() => {
                    let c = cv(func, body, args[0], depth - 1, preds)?;
                    cv(func, body, args[if c != 0 { 1 } else { 2 }], depth - 1, preds)
                }
                _ => None,
            }
        }
        ValueDef::Param(b, k) => {
            if body.contains(&b) {
                return None;
            }
            let Some(cfg_preds) = preds_of(func, preds).get(&b).cloned() else {
                return None;
            };
            let mut out = None;
            let mut any = false;
            for t in cfg_preds {
                if pathval_on() && !edge_feasible(func, body, t, b, depth - 1, preds) {
                    continue;
                }
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.block(&func.dfg.value_lists) != b {
                        continue;
                    }
                    let BlockArg::Value(a) = bc.args(&func.dfg.value_lists).nth(k)? else {
                        return None;
                    };
                    let c = cv(func, body, a, depth - 1, preds)?;
                    if out.is_some_and(|o| o != c) {
                        return None;
                    }
                    out = Some(c);
                    any = true;
                }
            }
            if any { out } else { None }
        }
        _ => None,
    }
}

/// `PLIRON_UNROLL_PATHVAL=1` (opt-in): `cval` follows a value through
/// block parameters along the edges that can run, skipping an edge whose
/// `brif` condition it evaluates to the other side (or whose source block
/// only such edges reach), and evaluates `icmp`, `select`, shifts and
/// extensions. sha2's SHA-512 rounds `for t in (16..80).step_by(16)`
/// enter their loop with `StepBy`'s count as a join of `64 >> 4` and
/// `(64 >> 4) + 1` behind the test `64 & 15 != 0`: the trip walk saw an
/// undecided count and kept the loop (and the `rk(t)` bounds checks
/// LLVM's full unroll folds).
fn pathval_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UNROLL_PATHVAL", "1"));
    *ON
}

/// Whether the edge(s) from terminator `t` into `dest` may run: false only
/// when proven dead (a `brif` whose condition `cval` decides for its other
/// side, or a source block every one of whose incoming edges is dead).
/// Unknown is feasible.
fn edge_feasible(func: &Function, body: &FxHashSet<Block>, t: Inst, dest: Block, depth: u32, preds: &mut Preds) -> bool {
    if let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] {
        let (yes, no) = (blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists));
        if yes != no
            && let Some(c) = cv(func, body, arg, depth.saturating_sub(1), preds)
            && (if c != 0 { yes } else { no }) != dest
        {
            return false;
        }
    }
    let Some(src) = func.layout.inst_block(t) else { return true };
    if depth == 0 || !spend() || body.contains(&src) || func.layout.entry_block() == Some(src) {
        return true;
    }
    let Some(ps) = preds_of(func, preds).get(&src).cloned() else { return true };
    if ps.is_empty() {
        return true;
    }
    ps.into_iter().any(|p| edge_feasible(func, body, p, src, depth - 1, preds))
}

#[derive(Clone, Copy, PartialEq)]
enum Byte {
    C(u8),
    /// Byte `k` (little-endian) of an emitted value.
    V(Value, u8),
}

fn in_body(func: &Function, body: &FxHashSet<Block>, v: Value) -> bool {
    use cranelift_codegen::ir::ValueDef;
    match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i).is_some_and(|b| body.contains(&b)),
        ValueDef::Param(b, _) => body.contains(&b),
        _ => false,
    }
}

/// Stack slot and offset that `v` points at in the current trip.
fn addr_of(
    func: &Function,
    env: &FxHashMap<Value, u64>,
    slots: &FxHashMap<Value, (StackSlot, i64)>,
    body: &FxHashSet<Block>,
    v: Value,
) -> Option<(StackSlot, i64)> {
    let v = func.dfg.resolve_aliases(v);
    if let Some(&a) = slots.get(&v) {
        return Some(a);
    }
    if in_body(func, body, v) {
        return None;
    }
    addr_step(func, env, slots, body, func.dfg.value_def(v).inst()?)
}

fn addr_step(
    func: &Function,
    env: &FxHashMap<Value, u64>,
    slots: &FxHashMap<Value, (StackSlot, i64)>,
    body: &FxHashSet<Block>,
    i: Inst,
) -> Option<(StackSlot, i64)> {
    match func.dfg.insts[i] {
        InstructionData::StackAddr {
            stack_slot, offset, ..
        } => Some((stack_slot, i64::from(i32::from(offset)))),
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let (p, c) = match (known(func, env, a), known(func, env, b)) {
                (_, Some(c)) => (a, c),
                (Some(c), _) => (b, c),
                _ => return None,
            };
            let (s, o) = addr_of(func, env, slots, body, p)?;
            Some((s, o.wrapping_add(c as i64)))
        }
        _ => None,
    }
}

/// Upper bound on trips when the loop's exit test is a counted
/// `a cc bound` (punroll's `Cnt`) and dominating facts bound `bound`.
/// The entry edge's own `brif` fact plus facts of `pred`'s dominators
/// apply. `None` when undecidable without the const environment.
fn bound_ub(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    pred: Block,
    pinst: Inst,
) -> Option<i64> {
    use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
    let pool = &func.dfg.value_lists;
    let hparams: Vec<Value> = func.dfg.block_params(h).iter().copied().collect();
    let mut backedges = Vec::new();
    for p in cfg.pred_iter(h) {
        if !body.contains(&p.block) {
            continue;
        }
        for bc in func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        {
            if bc.block(pool) == h {
                backedges.push(*bc);
            }
        }
    }
    if backedges.is_empty() {
        return None;
    }
    // The counted exit test: a body brif with one successor outside.
    let mut cnt = None;
    'scan: for &b in body {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t] else {
            continue;
        };
        let out = [blocks[0], blocks[1]]
            .iter()
            .filter(|bc| !body.contains(&bc.block(pool)))
            .count();
        if out == 0 {
            continue;
        }
        let Some(i) = crate::jumpthread::cond_icmp(func, arg) else {
            continue;
        };
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
            continue;
        };
        if let Some(c) = crate::punroll::latch_count(
            func, h, body, cfg, dt, args[0], args[1], cond, &hparams, &backedges,
        ) {
            cnt = Some(c);
            break 'scan;
        }
    }
    let Some(cnt) = cnt else {
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::unroll", tracing::Level::TRACE)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unroll", "unroll: candidate {h} no latch_count")
            };
        }
        return None;
    };
    if cnt.signed || cnt.eq {
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::unroll", tracing::Level::TRACE)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unroll", "unroll: candidate {h} cnt signed/eq")
            };
        }
        return None;
    }
    // Facts on the edge pred -> h plus dominated facts at pred.
    let mut facts =
        crate::jumpthread::facts_at(dt, &crate::jumpthread::edge_facts(func, cfg), pred);
    if let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[pinst]
        && let Some(i) = crate::jumpthread::cond_icmp(func, arg)
        && let Some(mut c) = crate::jumpthread::norm_icmp(func, i)
    {
        if blocks[1].block(pool) == h {
            c.0 = c.0.complement();
        }
        facts.push(c);
    }
    // bound <= K from a fact `bound cc K` (or mirrored).
    let mut ub = None;
    for (cc, x, y) in facts {
        let x = func.dfg.resolve_aliases(x);
        let y = func.dfg.resolve_aliases(y);
        let k = match cc {
            IntCC::UnsignedLessThan if x == cnt.bound => {
                crate::punroll::iconst(func, y).map(|k| k - 1)
            }
            IntCC::UnsignedLessThanOrEqual if x == cnt.bound => crate::punroll::iconst(func, y),
            IntCC::UnsignedGreaterThan if y == cnt.bound => {
                crate::punroll::iconst(func, x).map(|k| k - 1)
            }
            IntCC::UnsignedGreaterThanOrEqual if y == cnt.bound => crate::punroll::iconst(func, x),
            _ => None,
        };
        if let Some(k) = k
            && ub.is_none_or(|u| k < u)
        {
            ub = Some(k);
        }
    }
    // `umin`/`umin`-ish bounds are self-proving.
    if ub.is_none()
        && let Some(bi) = func.dfg.value_def(cnt.bound).inst()
    {
        match func.dfg.insts[bi] {
            InstructionData::Binary {
                opcode: Opcode::Umin,
                args: [x, y],
            } => {
                for c in [x, y] {
                    if let Some(k) = crate::punroll::iconst(func, c) {
                        ub = Some(k);
                    }
                }
            }
            _ => {
                if pliron_cfg::tracing_on()
                    && tracing::enabled!(target: "pliron::unroll", tracing::Level::TRACE)
                {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::unroll", "unroll: {h} bound inst {:?}", func.dfg.insts[bi].opcode())
                    };
                }
            }
        }
    }
    let Some(k) = ub else {
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::unroll", tracing::Level::TRACE)
        {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unroll", "unroll: candidate {h} cnt ok, no bound fact (bound={:?})", cnt.bound)
            };
        }
        return None;
    };
    // a = p + d steps +s while `a cc bound`; worst case p starts at 0,
    // so trips <= (K - d + s - 1 + le) / s when d <= K, else unbounded.
    let k = k.checked_sub(cnt.d)?;
    if k < 0 {
        return Some(0);
    }
    Some(k / cnt.step + i64::from(cnt.le) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for rustlantis seed 308218: a loop body containing an inner
    /// constant-folded cycle that never returns to the outer header must bail
    /// out of `trip` instead of spinning forever.
    #[test]
    fn inner_cycle_bails_without_hanging() {
        let src = "function %f(i32) -> i32 {
        block0(v0: i32):
            v1 = iconst.i32 0
            jump block1(v1)
        block1(v2: i32):
            v3 = iconst.i32 1
            v4 = iadd v2, v3
            v5 = iconst.i32 10
            v6 = icmp ult v4, v5
            brif v6, block2(v4), block4(v4)
        block2(v7: i32):
            v8 = iconst.i32 1
            v9 = icmp eq v8, v8
            brif v9, block2(v7), block1(v7)
        block4(v10: i32):
            return v10
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let changed = run(
            &mut func,
            &mut an,
            &FxHashSet::default(),
            &VMap::default(),
            &FxHashMap::default(),
        );
        assert_eq!(changed, 0);
    }

    /// `run_late` fully unrolls a branchless constant-size halving binary-search
    /// loop (`size = 796; size -= size >> 1; while size >= 2`).
    #[test]
    fn late_unrolls_constant_binary_search() {
        let src = "function %f(i64, i32) -> i64 {
        block0(v0: i64, v1: i32):
            v2 = iconst.i64 796
            v3 = iconst.i64 0
            jump block1(v2, v3)
        block1(v4: i64, v5: i64):
            v6 = iconst.i64 1
            v7 = ushr v4, v6
            v8 = iadd v5, v7
            v9 = iconst.i64 3
            v10 = ishl v8, v9
            v11 = iadd v0, v10
            v12 = load.i32 notrap v11
            v13 = isub v4, v7
            v14 = iconst.i64 2
            v15 = icmp uge v13, v14
            v16 = icmp ule v12, v1
            v17 = select v16, v8, v5
            brif v15, block1(v13, v17), block2(v17)
        block2(v18: i64):
            return v18
        }";
        let mut func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let mut an = crate::pipeline::Analysis::default();
        let changed = run_late(
            &mut func,
            &mut an,
            &FxHashSet::default(),
            &VMap::default(),
            &FxHashMap::default(),
        );
        assert_eq!(changed, 1);
    }
}

