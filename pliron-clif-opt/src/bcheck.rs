//! Bounds-check loop versioning.
//!
//! A `for i in 0..n { ... a[idx] ... }` loop checks `idx < len` every
//! iteration. When `idx` is affine in the loop counter, its last-iteration
//! value `hi` can be computed in the preheader: `hi < len` implies every
//! iteration's check passes, so the loop is cloned and the checks in the
//! clone jump straight to their in-bounds successor. The original stays as
//! the slow path and still panics on the same iteration, so this is exact.
//!
//! `hi` is evaluated in double-width arithmetic (i128 for i64 indices): a
//! wrapped recurrence or empty/degenerate trip range makes `hi` huge and the
//! guard fails to the slow path — no separate overflow/domain tests needed.
//! When every affine contribution is non-negative the same wrap-catching
//! falls out of native add/sub/mul carry flags, so the guard is emitted in
//! the index type with `!carry` ANDed in — the i128 path only survives for
//! checks with negative terms.
//!
//! Monotonicity: idx = b + i*m for i in [0, T). As an unsigned machine value
//! m is >= 0 in true-arithmetic terms, so idx is non-decreasing in i and
//! idx(T-1) = hi is the max. If hi < len fits the index type, no
//! intermediate i*m or b + i*m wrapped either, so every iteration's
//! machine-computed idx equals its true value and is < len.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::instructions::InstructionMapper;
use cranelift_codegen::ir::{
    Block, BlockArg, BlockCall, Constant, DynamicStackSlot, ExceptionTable, ExceptionTableItem,
    FuncRef, Function, GlobalValue, Immediate, Inst, InstBuilder, InstructionData, JumpTable,
    JumpTableData, Opcode, SigRef, StackSlot, Type, Value, ValueList, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::loopidiom::deepest_first;

const MAX_LOOPS: usize = 8;
const MAX_BODY: usize = 48;
const MAX_CHECKS: usize = 8;
const MAX_AFFINE_DEPTH: usize = 4;
const MAX_VERSIONS: usize = 4;
const MAX_REGION_EXTRA: usize = 32;

/// `v * k` scaled linear term, emitted widened to the guard type.
#[derive(Clone, Copy)]
struct Term {
    v: Lin,
    k: i64,
}

#[derive(Clone, Copy)]
enum Lin {
    K(i64),
    V(Value),
    /// Entry value of header param N (the guard block's param N).
    P(usize),
    /// `-(v)` widened: only produced when an `isub` negates an affine expr.
    N(Value),
}

/// `idx = m * i + sum(b)` over true integers (`i` = counter value).
#[derive(Clone)]
struct Aff {
    m: Lin,
    b: SmallVec<[Term; 2]>,
}

#[derive(Clone, Copy)]
struct Edge {
    inst: Inst,
    slot: usize,
}

/// A `P + step` backedge update; step may be a runtime value or a constant.
#[derive(Clone, Copy)]
enum Step {
    V(Value),
    K(i64),
}

/// Trip count of a pointer walk. `K` is a constant number of steps.
#[derive(Clone, Copy)]
enum TripN {
    V(Value),
    K(i64),
}

/// `ptr` starts at `base`, steps by `stride`, and the header exits when
/// `ptr == base + n*stride`. That is `n` iterations when `n*stride` does
/// not wrap.
#[derive(Clone, Copy)]
struct Span {
    base: Value,
    stride: i64,
    n: TripN,
}

struct LoopInfo {
    /// Header param stepping by `istep` per iteration.
    iv: Value,
    /// Param index of `iv`; the entry value is the guard block's param.
    iv0: usize,
    /// The iv's entry value when constant and identical on all entry edges.
    iv0k: Option<i64>,
    /// Loop-invariant exit bound.
    bound: Value,
    /// Last executed counter value: `bound - adj`.
    adj: i64,
    /// Stepped header params: `P_i = init + i*step` (init = entry param idx).
    stepped: FxHashMap<Value, (usize, Step)>,
    /// Guard block; `block_params(g)[i]` is the entry value of param i.
    g: Option<Block>,
    /// Header block.
    h: Block,
    /// Backedge arg for each header param (None = unanalyzable).
    bargs: Vec<Option<Value>>,
    /// Resolved entry arg for each header param when all entry edges pass
    /// the same value (None = they disagree or are unanalyzable).
    eargs: Vec<Option<Value>>,
    /// Pointer-walk trip. `bound` is unused; the guard uses `entry(iv) + n`
    /// and rejects a wrapping `n*stride`.
    span: Option<Span>,
}

/// A `brif` whose in-bounds edge is provably always taken given `hi < len`.
struct Chk {
    inst: Inst,
    safe_slot: usize,
    aff: Aff,
    le: bool,
    len: Value,
    /// Bound-subsumption check on `iv + k` (no counting iv): the header's
    /// own `idx < B` test bounds every in-body iteration, so the guard is
    /// `B - adj + k < len` rather than a trip-count `hi`.
    bsub: Option<i64>,
    /// `PLIRON_BCHECK_NARROW`: a constant limit instead of `len`
    /// (`idx <= lenk`), for a range requirement or an add-overflow test.
    lenk: Option<u64>,
    /// The width of the type whose range `lenk` bounds.
    kbits: u32,
    /// A range requirement of check group `group`'s index (it folds
    /// nothing itself); the group's real check stands or falls with it.
    synth: bool,
    group: u32,
    /// The `uextend` whose operand range a `synth` check bounds.
    ext: Option<Value>,
}

/// `PLIRON_BCHECK_NARROW` (default off): `affine` reads through `ishl` by a
/// constant, `ireduce` and `uextend`, and `x u> x + K` add-overflow tests
/// are checks. Machine add, sub, multiply, shift and truncation are
/// congruent to the true value mod `2^n`, so a check whose true index is
/// proven inside `[0, len)` with `len < 2^n` sees the true value; a
/// `uextend` is not congruent, and adds a requirement that its operand's
/// true value stays in `[0, 2^n)`, checked by the same guard. image's
/// `get_pixel(left + i as u32, y)`: `x < width` in `u32`, then
/// `(y*w + x as usize) * 4` against the buffer's length.
fn narrow_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_BCHECK_NARROW", "1"));
    *ON
}

/// `PLIRON_BCHECK_NESTONE` (see `run_loop`): a loop inside another loop
/// is not versioned for a single real check.
fn nestone_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_BCHECK_NESTONE", "1"));
    *ON
}

/// What `affine_r` collected beyond the affine form: the `uextend`
/// operands whose true range the guard must bound, and whether any of the
/// `PLIRON_BCHECK_NARROW` operations was read.
#[derive(Default)]
struct Narrow {
    reqs: Vec<(Aff, u32, Value)>,
    used: bool,
}


fn iconst(func: &Function, v: Value) -> Option<i64> {
    let i = func.dfg.resolved_value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits()),
        _ => None,
    }
}

fn iconst_masked(pos: &mut FuncCursor, t: Type, k: i64) -> Value {
    if t == types::I128 {
        let lo = pos.ins().iconst(types::I64, k);
        let hi = pos.ins().iconst(types::I64, k >> 63);
        return pos.ins().iconcat(lo, hi);
    }
    let mask = if t.bits() < 64 {
        (1i64 << t.bits()) - 1
    } else {
        -1
    };
    pos.ins().iconst(t, k & mask)
}

/// `v` provably equals `p` or `e` at runtime: it is one of them, or a body
/// block param whose every incoming edge arg recursively is. Used to show a
/// loop param fed through forwarded params stays invariant.
fn feeds(
    func: &Function,
    cfg: &ControlFlowGraph,
    body: &FxHashSet<Block>,
    p: Value,
    e: Value,
    v: Value,
    seen: &mut FxHashSet<Value>,
    depth: usize,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if v == p || v == e {
        return true;
    }
    if depth == 0 || !seen.insert(v) {
        return false;
    }
    let (Some(b), cranelift_codegen::ir::ValueDef::Param(_, n)) =
        (def_block(func, v), func.dfg.value_def(v))
    else {
        return false;
    };
    if !body.contains(&b) {
        return false;
    }
    edges_to(func, cfg, b)
        .iter()
        .all(|edge| match edge_arg(func, edge, n) {
            Some(a) => feeds(func, cfg, body, p, e, a, seen, depth - 1),
            None => false,
        })
}

fn def_block(func: &Function, v: Value) -> Option<Block> {
    use cranelift_codegen::ir::ValueDef;
    match func.dfg.resolved_value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(b, _) => Some(b),
        ValueDef::Union(..) => None,
    }
}

fn edges_to(func: &Function, cfg: &ControlFlowGraph, h: Block) -> Vec<Edge> {
    let mut out = Vec::new();
    for p in cfg.pred_iter(h) {
        for (slot, bc) in func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            if bc.block(&func.dfg.value_lists) == h {
                out.push(Edge { inst: p.inst, slot });
            }
        }
    }
    out
}

fn edge_arg(func: &Function, e: &Edge, idx: usize) -> Option<Value> {
    let bc = func.dfg.insts[e.inst]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[e.slot];
    match bc.args(&func.dfg.value_lists).nth(idx)? {
        BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
        _ => None,
    }
}

/// Every entry edge feeds header param `p` with the constant 0.
fn zero_entry(func: &Function, params: &[Value], eargs: &[Option<Value>], p: Value) -> bool {
    let Some(i) = params.iter().position(|&q| q == p) else {
        return false;
    };
    eargs
        .get(i)
        .and_then(|v| *v)
        .is_some_and(|v| iconst(func, v) == Some(0))
}

/// `arg` is `P + step` for header param `P`: the per-iteration delta.
fn step_of(func: &Function, p: Value, arg: Value) -> Option<Step> {
    let arg = func.dfg.resolve_aliases(arg);
    let i = func.dfg.value_def(arg).inst()?;
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            if a == p {
                Some(iconst(func, b).map(Step::K).unwrap_or(Step::V(b)))
            } else if b == p {
                Some(iconst(func, a).map(Step::K).unwrap_or(Step::V(a)))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `iadd v, 0` is a copy. One peel is not always enough (`iadd (iadd v, 0), 0`).
fn peel_add0(func: &Function, v: Value) -> Value {
    let mut v = func.dfg.resolve_aliases(v);
    for _ in 0..4 {
        let Some(i) = func.dfg.value_def(v).inst() else {
            break;
        };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } = func.dfg.insts[i]
        else {
            break;
        };
        let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
        let next = if iconst(func, b) == Some(0) {
            a
        } else if iconst(func, a) == Some(0) {
            b
        } else {
            break;
        };
        if next == v {
            break;
        }
        v = next;
    }
    v
}

fn iadd_pair(func: &Function, v: Value) -> Option<(Value, Value)> {
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => Some((func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b))),
        _ => None,
    }
}

/// `delta` is `n << log`, and `log` is in range for `delta`'s type so the
/// shift is a multiply by `1 << log` rather than a masked count.
fn shl_arg(func: &Function, delta: Value, log: i64) -> Option<Value> {
    let delta = func.dfg.resolve_aliases(delta);
    let bits = func.dfg.value_type(delta).bits() as i64;
    if log < 0 || log >= bits {
        return None;
    }
    let i = func.dfg.value_def(delta).inst()?;
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            (iconst(func, b) == Some(log)).then_some(a)
        }
        // `n * 2^log` (`PLIRON_BCHECK_NARROW`): `Vec::as_ptr() + len`
        // after the egraph keeps the multiply.
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [a, b],
        } if narrow_on() => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            let k = 1i64 << log;
            if iconst(func, b) == Some(k) {
                Some(a)
            } else if iconst(func, a) == Some(k) {
                Some(b)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Same address, not only the same SSA value. Two `stack_addr`s of one
/// slot, two `symbol_value`s of one symbol, or two equal constants.
fn same_addr(func: &Function, a: Value, b: Value) -> bool {
    let a = peel_add0(func, a);
    let b = peel_add0(func, b);
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (iconst(func, a), iconst(func, b)) {
        return x == y;
    }
    let (Some(ia), Some(ib)) = (func.dfg.value_def(a).inst(), func.dfg.value_def(b).inst()) else {
        return false;
    };
    match (func.dfg.insts[ia], func.dfg.insts[ib]) {
        (
            InstructionData::StackAddr {
                stack_slot: sa,
                offset: oa,
                ..
            },
            InstructionData::StackAddr {
                stack_slot: sb,
                offset: ob,
                ..
            },
        ) => sa == sb && oa == ob,
        (
            InstructionData::UnaryGlobalValue {
                opcode: Opcode::SymbolValue,
                global_value: ga,
            },
            InstructionData::UnaryGlobalValue {
                opcode: Opcode::SymbolValue,
                global_value: gb,
            },
        ) => ga == gb,
        _ => false,
    }
}

/// `end` is `base + n*stride` (or `n << log2(stride)` when `base` is 0).
/// `n` is the number of `stride`-steps from `base` to `end`.
fn span_n(func: &Function, end: Value, base: Value, stride: i64) -> Option<TripN> {
    if stride <= 0 {
        return None;
    }
    let base = peel_add0(func, base);
    let end = func.dfg.resolve_aliases(end);
    let delta = if let Some((a, b)) = iadd_pair(func, end) {
        let (a, b) = (peel_add0(func, a), peel_add0(func, b));
        if same_addr(func, a, base) {
            b
        } else if same_addr(func, b, base) {
            a
        } else {
            return None;
        }
    } else if iconst(func, base) == Some(0) {
        end
    } else {
        return None;
    };
    let delta = peel_add0(func, delta);
    if let Some(c) = iconst(func, delta) {
        if c > 0 && c % stride == 0 {
            return Some(TripN::K(c / stride));
        }
        return None;
    }
    if stride.count_ones() != 1 {
        return None;
    }
    let n = shl_arg(func, delta, stride.trailing_zeros() as i64)?;
    Some(TripN::V(func.dfg.resolve_aliases(n)))
}

fn dominates_header(
    func: &Function,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    h: Block,
    v: Value,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if iconst(func, v).is_some() {
        return true;
    }
    match def_block(func, v) {
        Some(b) if b != h && !body.contains(&b) => dt.try_dominates(b, h, &func.layout),
        _ => false,
    }
}

/// Header `brif` whose continue-condition is `p != end`.
fn header_ne(func: &Function, body: &FxHashSet<Block>, h: Block, p: Value) -> Option<Value> {
    let i = func.layout.last_inst(h)?;
    if func.dfg.insts[i].opcode() != Opcode::Brif {
        return None;
    }
    let dests =
        func.dfg.insts[i].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
    let mut cs = None;
    for (s, bc) in dests.iter().enumerate() {
        if body.contains(&bc.block(&func.dfg.value_lists)) {
            if cs.replace(s).is_some() {
                return None;
            }
        }
    }
    let cs = cs?;
    if body.contains(&dests[1 - cs].block(&func.dfg.value_lists)) {
        return None;
    }
    let InstructionData::Brif { arg: c, .. } = func.dfg.insts[i] else {
        return None;
    };
    let ci = func.dfg.resolved_value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [x, y],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let cond = if cs == 0 { cond } else { cond.complement() };
    if cond != IntCC::NotEqual {
        return None;
    }
    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
    if x == p {
        Some(y)
    } else if y == p {
        Some(x)
    } else {
        None
    }
}

/// A digit loop whose exit is `ptr == base + n*stride` and whose index
/// steps by 1. The index values that enter the body are `entry .. entry+n`
/// when `n*stride` does not wrap; the guard checks that and keeps the
/// original loop otherwise. Native was not timed.
/// `PLIRON_BCHECK_SCEV=1`: fallback IV discovery via `crate::scev::analyze`
/// when `bcheck`'s `{latch, h}` single-`iadd` matcher finds no counting IV.
/// Covers middle-block exit tests that dominate all latches, multi-instruction
/// affine steps, multi-latch consistent `+1` steps, and `looprot`-style
/// `p + 1 != bound` exits with constant zero entry.
#[allow(clippy::too_many_arguments)]
fn scev_counted(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    body: &FxHashSet<Block>,
    params: &[Value],
    entries: &[Edge],
    bargs: &[Option<Value>],
    eargs: &[Option<Value>],
) -> Option<(LoopInfo, Inst)> {
    use crate::scev::{Rec, Step as SStep};
    let sc = crate::scev::analyze(func, cfg, dt, la, lp)?;
    if sc.params.len() != params.len() {
        return None;
    }
    let h = la.loop_header(lp);
    let latch_blocks: Vec<Block> = sc
        .latches
        .iter()
        .filter_map(|l| func.layout.inst_block(l.inst))
        .collect();
    if latch_blocks.is_empty() {
        return None;
    }
    for e in &sc.exits {
        if e.d != Some(1) || e.ivs.len() != 1 {
            continue;
        }
        // Skip cold (panic/trap) exits: those are bounds checks to fold,
        // not the loop's real exit condition.
        let dests = func.dfg.insts[e.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        if dests
            .get(e.slot)
            .is_some_and(|bc| func.layout.is_cold(bc.block(&func.dfg.value_lists)))
        {
            continue;
        }
        let idx = e.ivs[0];
        if !matches!(sc.recs[idx], Rec::Add(SStep::K(1))) {
            continue;
        }
        let p = sc.params[idx];
        let ty = func.dfg.value_type(p);
        if !ty.is_int() || ty.bits() > 64 || e.ty != ty {
            continue;
        }
        // Normalize `lhs stay rhs` so `p + k_l` is on the left and a single
        // loop-invariant value `bound` (k_r == 0) is on the right.
        let mut lhs = &e.lhs;
        let mut rhs = &e.rhs;
        let mut stay = e.stay;
        if lhs.t.len() == 1 && rhs.t.len() == 1 && rhs.t[0] == (p, 1) {
            std::mem::swap(&mut lhs, &mut rhs);
            stay = stay.swap_args();
        }
        if lhs.t.as_slice() != [(p, 1)] || rhs.t.len() != 1 || rhs.t[0].1 != 1 || rhs.k != 0 {
            continue;
        }
        let bound = func.dfg.resolve_aliases(rhs.t[0].0);
        if sc.params.contains(&bound) && !matches!(sc.recs[sc.params.iter().position(|&q| q == bound)?], Rec::Inv) {
            continue;
        }
        let k_l = lhs.k;
        if !matches!(k_l, 0 | 1) {
            continue;
        }
        let eb = func.layout.inst_block(e.inst)?;
        let in_header = eb == h;
        if !in_header && !latch_blocks.iter().all(|&lb| dt.block_dominates(eb, lb)) {
            continue;
        }
        // Entry value constant check (needed for `NotEqual` wrap safety).
        let mut iv0k = None;
        let mut same = true;
        for ent in entries {
            match edge_arg(func, ent, idx).and_then(|v| iconst(func, v)) {
                Some(c) if iv0k.is_none_or(|k| k == c) => iv0k = Some(c),
                _ => {
                    same = false;
                    break;
                }
            }
        }
        if !same {
            iv0k = None;
        }
        let adj = match (in_header, k_l, stay) {
            (true, 0, IntCC::UnsignedLessThan) => 1,
            (true, 0, IntCC::UnsignedLessThanOrEqual) => 0,
            (true, 0, IntCC::NotEqual) if iv0k == Some(0) => 1,
            (false, 1, IntCC::UnsignedLessThan) => 1,
            (false, 1, IntCC::UnsignedLessThanOrEqual) => 0,
            (false, 0, IntCC::UnsignedLessThan) => 0,
            (false, 1, IntCC::NotEqual) if iv0k == Some(0) => 1,
            _ => continue,
        };
        let mut lo = LoopInfo {
            iv: p,
            iv0: idx,
            iv0k,
            bound,
            adj,
            stepped: FxHashMap::default(),
            g: None,
            h,
            bargs: bargs.to_vec(),
            eargs: eargs.to_vec(),
            span: None,
        };
        if !invariant_v(func, cfg, dt, &lo, body, bound, &mut FxHashSet::default(), 8) {
            continue;
        }
        for (j, &q) in sc.params.iter().enumerate() {
            if j == idx {
                continue;
            }
            let s = match sc.recs[j] {
                Rec::Add(SStep::K(k)) => Step::K(k),
                Rec::Add(SStep::V(sv)) => {
                    let sv = func.dfg.resolve_aliases(sv);
                    if !invariant_v(func, cfg, dt, &lo, body, sv, &mut FxHashSet::default(), 8) {
                        continue;
                    }
                    Step::V(sv)
                }
                _ => continue,
            };
            lo.stepped.insert(q, (j, s));
        }
        return Some((lo, e.inst));
    }
    None
}

/// `v`, or the one value every edge into its block passes for it when `v`
/// is a block parameter (`unswitch`'s dispatch block hands the loop's entry
/// values on as parameters, so the iterator's start pointer is no longer
/// the base its end was computed from). A parameter fed only itself and one
/// other value is that value. At most eight blocks back.
fn uniform_src(func: &Function, cfg: &ControlFlowGraph, v: Value) -> Value {
    let mut v = func.dfg.resolve_aliases(v);
    for _ in 0..8 {
        let cranelift_codegen::ir::ValueDef::Param(b, n) = func.dfg.value_def(v) else {
            break;
        };
        let mut src: Option<Value> = None;
        for pr in cfg.pred_iter(b) {
            for bc in func.dfg.insts[pr.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.block(&func.dfg.value_lists) != b {
                    continue;
                }
                let Some(BlockArg::Value(x)) = bc.args(&func.dfg.value_lists).nth(n) else {
                    return v;
                };
                let x = func.dfg.resolve_aliases(x);
                if x == v {
                    continue;
                }
                if src.replace(x).is_some_and(|s| s != x) {
                    return v;
                }
            }
        }
        match src {
            Some(s) => v = s,
            None => break,
        }
    }
    v
}

fn ptr_counted(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    params: &[Value],
    eargs: &[Option<Value>],
    bargs: &[Option<Value>],
) -> Option<LoopInfo> {
    let mut ptr_i = None;
    let mut stride = 0;
    for (i, &p) in params.iter().enumerate() {
        let ty = func.dfg.value_type(p);
        if !ty.is_int() || ty.bits() > 64 {
            continue;
        }
        let Some(ba) = bargs.get(i).copied().flatten() else {
            continue;
        };
        let Some(Step::K(k)) = step_of(func, p, ba) else {
            continue;
        };
        if k <= 0 {
            continue;
        }
        if header_ne(func, body, h, p).is_some() {
            ptr_i = Some(i);
            stride = k;
            break;
        }
    }
    let i = ptr_i?;
    let p = params[i];
    let end = header_ne(func, body, h, p)?;
    let base = eargs.get(i).copied().flatten()?;
    // `PLIRON_BCHECK_NARROW`: through uniform block parameters.
    let base = if narrow_on() { uniform_src(func, cfg, base) } else { base };
    if !dominates_header(func, dt, body, h, base) || !dominates_header(func, dt, body, h, end) {
        return None;
    }
    let n = span_n(func, end, base, stride)?;
    if let TripN::V(v) = n {
        let ty = func.dfg.value_type(p);
        if func.dfg.value_type(v) != ty || !dominates_header(func, dt, body, h, v) {
            return None;
        }
    }
    let mut idx = None;
    for (j, &q) in params.iter().enumerate() {
        if j == i {
            continue;
        }
        let ty = func.dfg.value_type(q);
        if !ty.is_int() || ty.bits() > 64 || ty != func.dfg.value_type(p) {
            continue;
        }
        let Some(ba) = bargs.get(j).copied().flatten() else {
            continue;
        };
        if !matches!(step_of(func, q, ba), Some(Step::K(1))) {
            continue;
        }
        if let Some(e) = eargs.get(j).copied().flatten() {
            if !dominates_header(func, dt, body, h, e) {
                continue;
            }
        }
        idx = Some(j);
        break;
    }
    let idx = idx?;
    let mut stepped = FxHashMap::default();
    for (j, &q) in params.iter().enumerate() {
        if j == idx {
            continue;
        }
        let Some(ba) = bargs.get(j).copied().flatten() else {
            continue;
        };
        if let Some(Step::K(k)) = step_of(func, q, ba) {
            stepped.insert(q, (j, Step::K(k)));
        }
    }
    let iv0k = eargs.get(idx).copied().flatten().and_then(|v| iconst(func, v));
    Some(LoopInfo {
        iv: params[idx],
        iv0: idx,
        iv0k,
        bound: params[idx],
        adj: 1,
        stepped,
        g: None,
        h,
        bargs: bargs.to_vec(),
        eargs: eargs.to_vec(),
        span: Some(Span {
            base,
            stride,
            n,
        }),
    })
}

/// `v` is loop-invariant: defined outside the body, or a header param whose
/// backedge passes it through unchanged.
fn invariant(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    info: &LoopInfo,
    body: &FxHashSet<Block>,
    v: Value,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    // Constants are trivially invariant no matter where the iconst sits.
    if iconst(func, v).is_some() {
        return true;
    }
    match def_block(func, v) {
        Some(b) if b == info.h => {
            if let cranelift_codegen::ir::ValueDef::Param(_, n) = func.dfg.value_def(v)
                && let Some(Some(ba)) = info.bargs.get(n)
            {
                let ba = func.dfg.resolve_aliases(*ba);
                if ba == v {
                    return true;
                }
                // The param's value each iteration is `ba`; when every
                // source of `ba` is the param itself or the
                // identical-on-all-entries entry value, the param never
                // changes across iterations.
                if let Some(Some(ea)) = info.eargs.get(n) {
                    let ea = func.dfg.resolve_aliases(*ea);
                    let mut seen = FxHashSet::default();
                    seen.insert(v);
                    return feeds(func, cfg, body, v, ea, ba, &mut seen, 8);
                }
            }
            false
        }
        // Outside `body` alone is not enough: the def must dominate the
        // header `h` — i.e. every entry edge's source, hence the guard `g`
        // all entries get retargeted to. Nested loops hit this: a value
        // defined in an OUTER loop's body is outside `body` but does not
        // dominate the inner preheader.
        Some(b) => !body.contains(&b) && dt.try_dominates(b, info.h, &func.layout),
        None => true,
    }
}

/// (x64 wt) Unsigned bound of `v` when `clifpeep::vmax` proves one tighter
/// than the value's own type — `uload8`/`uload16` loads, `uextend`s, masks.
/// Used to version data-dependent but range-limited checks (`cnt[a[i]]`
/// with a u8 `a`): the synthesized "affine" hi is the constant bound, so
/// the guard is `tymax < len`. Only small-table bounds are worth a clone:
/// a guard that can never pass (u32-range bound vs a realistic slice len)
/// is pure bloat.
fn ubound(func: &Function, v: Value) -> Option<u64> {
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.is_vector() {
        return None;
    }
    let ty_umax = if ty.bits() >= 64 {
        u64::MAX
    } else {
        (1u64 << ty.bits()) - 1
    };
    let k = crate::clifpeep::vmax(func, v);
    (k < ty_umax && k <= 0xFFFF).then_some(k)
}

/// `PLIRON_BCHECK_UBOUND=0` disables bounded-index versioning.
fn ubound_on() -> bool {
    crate::pass_enabled("PLIRON_BCHECK_UBOUND")
}

/// `PLIRON_BCHECK_DIAMOND=0` disables non-panic (rejoining-bad-edge)
/// checks — see the comment at the admission site.
fn diamond_on() -> bool {
    crate::pass_enabled("PLIRON_BCHECK_DIAMOND")
}

/// `PLIRON_BCHECK_SKIP_REVSUB=1` skips versioning bounds checks of the
/// `slice::reverse` shape `(bound - 1) - iv < bound` (and `(bound - iv) - 1 <
/// bound`, `bound - iv <= bound`) when a dominating header test guarantees
/// `0 <= iv < bound`. `celim` folds these unconditionally later in the pipeline.
fn skip_revsub_on() -> bool {
    pliron_cfg::env_is("PLIRON_BCHECK_SKIP_REVSUB", "1")
}

/// `PLIRON_BCHECK_FOLD_REVSUB=1` (with `SKIP_REVSUB`): a revsub tautology
/// is folded where `bcheck` proves it, its `brif` becoming a jump to the
/// safe side. `celim` folds the same checks, but only after `punroll`:
/// by then each unrolled copy of `slice::reverse`'s swap carries its own
/// `(n - 1) - (i + k) < n` test, with the header fact gone (`sortw`: eight
/// `cmp; b.hs` per eight swaps).
fn fold_revsub_on() -> bool {
    pliron_cfg::env_is("PLIRON_BCHECK_FOLD_REVSUB", "1")
}

/// Rewrites each `(brif, safe slot)` of `folds` into a jump to its safe
/// side. Returns how many it rewrote.
fn apply_revsub_folds(func: &mut Function, folds: &[(Inst, usize)]) -> usize {
    let mut n = 0;
    for &(t, slot) in folds {
        let Some(b) = func.layout.inst_block(t) else {
            continue;
        };
        if func.layout.last_inst(b) != Some(t) || !func.dfg.insts[t].opcode().is_branch() {
            continue;
        }
        let dests = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        if dests.len() != 2 {
            continue;
        }
        let bc = dests[slot];
        let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let d = bc.block(&func.dfg.value_lists);
        func.layout.remove_inst(t);
        let mut pos = FuncCursor::new(func).at_bottom(b);
        pos.ins().jump(d, &args);
        n += 1;
    }
    n
}

fn is_const_bits(func: &Function, v: Value, bits: u32, want: u64) -> bool {
    let m = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    iconst(func, v).is_some_and(|k| (k as u64 & m) == (want & m))
}

/// True when `v` is `target - 1` (`isub target, 1` or `iadd target, -1`).
fn is_sub_one(func: &Function, v: Value, target: Value, bits: u32) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let Some(i) = func.dfg.value_def(v).inst() else {
        return false;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [x, y],
        } => func.dfg.resolve_aliases(x) == target && is_const_bits(func, y, bits, 1),
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [x, y],
        } => {
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            (x == target && is_const_bits(func, y, bits, u64::MAX))
                || (y == target && is_const_bits(func, x, bits, u64::MAX))
        }
        _ => false,
    }
}

/// True when unsigned `a < len` (or `a <= len` when `le`) is unconditionally
/// guaranteed by `0 <= iv < bound` (hence `bound >= 1`):
/// - `a == (bound - 1) - iv`
/// - `a == (bound - iv) - 1`
/// - `le && a == bound - iv`
fn is_revsub_tautology(
    func: &Function,
    a: Value,
    len: Value,
    le: bool,
    iv: Value,
    bound: Value,
) -> bool {
    let (a, len, iv, bound) = (
        func.dfg.resolve_aliases(a),
        func.dfg.resolve_aliases(len),
        func.dfg.resolve_aliases(iv),
        func.dfg.resolve_aliases(bound),
    );
    if len != bound {
        return false;
    }
    let ty = func.dfg.value_type(iv);
    if !ty.is_int() || func.dfg.value_type(len) != ty || func.dfg.value_type(a) != ty {
        return false;
    }
    let bits = ty.bits();
    let Some(i) = func.dfg.value_def(a).inst() else {
        return false;
    };
    let is_bound_minus_iv = |v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        let Some(j) = func.dfg.value_def(v).inst() else {
            return false;
        };
        matches!(
            func.dfg.insts[j],
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [p, q],
            } if func.dfg.resolve_aliases(p) == bound && func.dfg.resolve_aliases(q) == iv
        )
    };
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [x, y],
        } => {
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            (y == iv && is_sub_one(func, x, bound, bits))
                || (le && x == bound && y == iv)
                || (is_const_bits(func, y, bits, 1) && is_bound_minus_iv(x))
        }
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [x, y],
        } => {
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            (is_const_bits(func, y, bits, u64::MAX) && is_bound_minus_iv(x))
                || (is_const_bits(func, x, bits, u64::MAX) && is_bound_minus_iv(y))
        }
        _ => false,
    }
}

/// `v` is loop-invariant *by value*: `invariant()` (defined outside the
/// body / pass-through header param) plus in-body insts that are pure and
/// speculatable with recursively invariant operands — an in-header `imul`
/// of outer-loop values that licm declined to hoist (cubecl's
/// memory_write `idx = step + tbase*steps`). The clone-side counterpart
/// is `remat_guard`, which re-emits such a def tree at the guard block.
/// `depth` bounds recursion; `seen` is per-query cycle protection.
fn invariant_v(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    info: &LoopInfo,
    body: &FxHashSet<Block>,
    v: Value,
    seen: &mut FxHashSet<Value>,
    depth: usize,
) -> bool {
    let v = func.dfg.resolve_aliases(v);
    if invariant(func, cfg, dt, info, body, v) {
        return true;
    }
    if depth == 0 || !seen.insert(v) {
        return false;
    }
    let Some(i) = func.dfg.resolved_value_def(v).inst() else {
        return false;
    };
    // Only single-result speculatable insts are re-emittable; keep this in
    // lockstep with `remat_guard`'s acceptance so a term admitted here is
    // reproducible at the guard.
    if func.dfg.inst_results(i).len() != 1 || !crate::licm::speculatable(func, i) {
        return false;
    }
    func.dfg
        .inst_args(i)
        .iter()
        .all(|&a| invariant_v(func, cfg, dt, info, body, a, seen, depth - 1))
}

/// Emit `v`'s in-body-invariant def chain at `pos` (the guard block) and
/// return the cloned root, so a guard term that `invariant_v` admitted
/// has a dominating value. Leaves: constants (rematerialized), values
/// defined outside `body` (already dominating), and pass-through header
/// params (rewritten to their uniform entry arg or `gp[n]`, exactly like
/// the `gval` param rule). Anything else fails `invariant_v` already, so
/// reaching a `None` chain here is just belt-and-braces.
#[allow(clippy::too_many_arguments)]
fn remat_guard(
    pos: &mut FuncCursor,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    body: &FxHashSet<Block>,
    info: &LoopInfo,
    gp: &[Value],
    g: Block,
    v: Value,
) -> Value {
    fn rec(
        func: &Function,
        cfg: &ControlFlowGraph,
        dt: &DominatorTree,
        info: &LoopInfo,
        body: &FxHashSet<Block>,
        v: Value,
        seen: &mut FxHashSet<Value>,
        out: &mut Vec<Inst>,
        depth: usize,
    ) -> bool {
        let v = func.dfg.resolve_aliases(v);
        if iconst(func, v).is_some() {
            // An in-body iconst must be cloned into `g` like any other
            // inst — the old def does not dominate `g`. Outside-body
            // consts are left for the caller's rematerialization path.
            if def_block(func, v).is_some_and(|b| body.contains(&b)) {
                let Some(i) = func.dfg.value_def(v).inst() else {
                    return false;
                };
                if seen.insert(v) {
                    out.push(i);
                }
            }
            return true;
        }
        if !def_block(func, v).is_some_and(|b| body.contains(&b)) {
            // A real invariant leaf — but only usable at `g` when it
            // dominates `h` (outer-loop-body values in nested loops do
            // not). `invariant` now enforces the same dominance rule, so
            // a false here only fires for chains admission predates.
            return def_block(func, v)
                .is_none_or(|b| dt.try_dominates(b, info.h, &func.layout));
        }
        if depth == 0 || !seen.insert(v) {
            return false;
        }
        match func.dfg.value_def(v) {
            // Header params are rewritten by the caller's `vmap` seed,
            // not cloned — only a step-free (pass-through) param may be a
            // leaf: `invariant()` gives exactly that answer for a param,
            // and a stepped one must not reach the entry-value rewrite.
            cranelift_codegen::ir::ValueDef::Param(b, _) => {
                b == info.h && invariant(func, cfg, dt, info, body, v)
            }
            cranelift_codegen::ir::ValueDef::Result(i, n) => {
                if n != 0
                    || func.dfg.inst_results(i).len() != 1
                    || !crate::licm::speculatable(func, i)
                {
                    return false;
                }
                func.dfg
                    .inst_args(i)
                    .iter()
                    .all(|&a| rec(func, cfg, dt, info, body, a, seen, out, depth - 1))
                    && {
                        out.push(i);
                        true
                    }
            }
            _ => false,
        }
    }
    let v = pos.func.dfg.resolve_aliases(v);
    if let Some(k) = iconst(pos.func, v) {
        let ty = pos.func.dfg.value_type(v);
        return iconst_masked(pos, ty, k);
    }
    if !def_block(pos.func, v).is_some_and(|b| body.contains(&b)) {
        // Outside-body leaves must dominate `h` to be usable at `g`;
        // `invariant` enforces the same rule at admission.
        return v;
    }
    let func = &mut *pos.func;
    let mut chain = Vec::new();
    if !rec(func, cfg, dt, info, body, v, &mut FxHashSet::default(), &mut chain, 8) {
        return v;
    }
    let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
    // Seed pass-through header params the same way `gval` does.
    for &p in func.dfg.block_params(info.h) {
        if let cranelift_codegen::ir::ValueDef::Param(_, n) = func.dfg.value_def(p) {
            vmap.insert(
                p,
                info.eargs
                    .get(n)
                    .copied()
                    .flatten()
                    .unwrap_or(gp[n]),
            );
        }
    }
    let empty: FxHashMap<Block, Block> = FxHashMap::default();
    for i in chain {
        let data = func.dfg.insts[i];
        let nd = {
            let mut cm = CloneMap {
                func,
                vmap: &vmap,
                bmap: &empty,
            };
            data.map(&mut cm)
        };
        let ni = func.dfg.make_inst(nd);
        let ctv = func.dfg.ctrl_typevar(i);
        func.set_srcloc(ni, func.srcloc(i));
        func.dfg.make_inst_results(ni, ctv);
        func.layout.append_inst(ni, g);
        vmap.insert(
            func.dfg.first_result(i),
            func.dfg.first_result(ni),
        );
    }
    *vmap.get(&v).unwrap_or(&v)
}

/// Decompose `v` as `m*i + sum(b)` over the counting iv. Each `b` term is
/// `(lin, factor)` so `imul` by a constant scales through.
fn affine(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    info: &LoopInfo,
    body: &FxHashSet<Block>,
    depth: usize,
    v: Value,
) -> Option<Aff> {
    affine_r(func, cfg, dt, info, body, depth, v, None)
}

/// `affine`, and with `nw` the `PLIRON_BCHECK_NARROW` operations.
fn affine_r(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    info: &LoopInfo,
    body: &FxHashSet<Block>,
    depth: usize,
    v: Value,
    mut nw: Option<&mut Narrow>,
) -> Option<Aff> {
    if depth == 0 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    if v == info.iv {
        // The count test bounds the iv itself: `iv <= bound - adj` at every
        // iteration, whatever the step. Modeling it as `iv0 + i` evaluates at
        // t = bound - iv0 - adj to exactly `bound - adj` — the tightest
        // sound bound on every affine combination of the iv.
        return Some(Aff {
            m: Lin::K(1),
            b: [Term {
                v: Lin::P(info.iv0),
                k: 1,
            }]
            .into_iter()
            .collect(),
        });
    }
    if let Some(&(init, step)) = info.stepped.get(&v) {
        let m = match step {
            Step::K(k) => Lin::K(k),
            Step::V(s) => Lin::V(s),
        };
        return Some(Aff {
            m,
            b: [Term {
                v: Lin::P(init),
                k: 1,
            }]
            .into_iter()
            .collect(),
        });
    }
    let i = func.dfg.value_def(v).inst()?;
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            for (x, y) in [(a, b), (b, a)] {
                if let Some(mut af) = affine_r(func, cfg, dt, info, body, depth - 1, x, nw.as_deref_mut())
                    && invariant_v(func, cfg, dt, info, body, y, &mut FxHashSet::default(), 8)
                {
                    // Constants sign-extend into the wide domain; a `V` term
                    // would zext `-k` into `2^64-k` and sink every guard.
                    let v = match iconst(func, y) {
                        Some(k) => Lin::K(k),
                        None => Lin::V(y),
                    };
                    af.b.push(Term { v, k: 1 });
                    return Some(af);
                }
            }
            None
        }
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            // `affine - invariant`: subtract one b term.
            if let Some(mut af) = affine_r(func, cfg, dt, info, body, depth - 1, a, nw.as_deref_mut())
                && invariant_v(func, cfg, dt, info, body, b, &mut FxHashSet::default(), 8)
            {
                let (v, k) = match iconst(func, b) {
                    Some(k) => (Lin::K(k), -1),
                    None => (Lin::V(b), -1),
                };
                af.b.push(Term { v, k });
                return Some(af);
            }
            // `invariant - affine` (e.g. `n - 1 - i`): negate m and every
            // b term, then add the invariant. The index sequence decreases,
            // so the guard bounds the entry value instead of the last one.
            if invariant_v(func, cfg, dt, info, body, a, &mut FxHashSet::default(), 8)
                && let Some(mut af) = affine_r(func, cfg, dt, info, body, depth - 1, b, nw.as_deref_mut())
            {
                af.m = match af.m {
                    Lin::K(k) => Lin::K(k.checked_neg()?),
                    Lin::V(s) => Lin::N(s),
                    Lin::N(s) => Lin::V(s),
                    Lin::P(_) => return None,
                };
                for t in af.b.iter_mut() {
                    t.k = t.k.checked_neg()?;
                }
                let v = match iconst(func, a) {
                    Some(k) => Lin::K(k),
                    None => Lin::V(a),
                };
                af.b.push(Term { v, k: 1 });
                return Some(af);
            }
            None
        }
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [a, b],
        } => {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            for (x, y) in [(a, b), (b, a)] {
                // counter * invariant: idx = i*y + iv0*y; the iv0*y term is
                // a V*V product we can only express when iv0 is a constant.
                if x == info.iv && invariant_v(func, cfg, dt, info, body, y, &mut FxHashSet::default(), 8) {
                    let k = info.iv0k?;
                    return Some(Aff {
                        m: Lin::V(y),
                        b: [Term { v: Lin::V(y), k }].into_iter().collect(),
                    });
                }
                // affine * const: scale m and every b term.
                if let Some(k) = iconst(func, y)
                    && let Some(mut af) = affine_r(func, cfg, dt, info, body, depth - 1, x, nw.as_deref_mut())
                {
                    // A runtime m stays linear only when it scales a const.
                    if let Lin::K(c) = af.m {
                        af.m = Lin::K(c.wrapping_mul(k));
                        for t in af.b.iter_mut() {
                            t.k = t.k.wrapping_mul(k);
                        }
                        return Some(af);
                    }
                }
            }
            None
        }
        // `x << k`: `x * 2^k`, exact in true integers (overflow refuses).
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } if nw.is_some() => {
            let k = iconst(func, b)?;
            shl_aff(func, cfg, dt, info, body, depth, a, k, nw)
        }
        // Truncation is congruent: the check's range proof covers it.
        InstructionData::Unary {
            opcode: Opcode::Ireduce,
            arg,
        } if nw.is_some() => {
            let af = affine_r(func, cfg, dt, info, body, depth - 1, arg, nw.as_deref_mut())?;
            nw.as_deref_mut()?.used = true;
            Some(af)
        }
        // Zero extension is exact only on `[0, 2^n)`: a requirement.
        InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } if nw.is_some() => {
            let nb = func.dfg.value_type(func.dfg.resolve_aliases(arg)).bits();
            let af = affine_r(func, cfg, dt, info, body, depth - 1, arg, nw.as_deref_mut())?;
            let n = nw.as_deref_mut()?;
            n.used = true;
            n.reqs.push((af.clone(), nb, v));
            Some(af)
        }
        _ => None,
    }
}

/// `cu = uextend.W (iadd.N a, (ireduce.N q))`, `q` a `W`-typed parameter
/// of a block (the clone's header) and `a` defined outside the original
/// loop (or a constant): becomes `iadd.W (uextend.W a), q` in place. Only
/// where the guard proved the narrow add's true value inside `[0, 2^N)`.
fn widen_ext(func: &mut Function, h: Block, body: &FxHashSet<Block>, cu: Value) {
    let Some(ui) = func.dfg.value_def(cu).inst() else { return };
    let InstructionData::Unary { opcode: Opcode::Uextend, arg: x } = func.dfg.insts[ui] else { return };
    let wty = func.dfg.value_type(cu);
    let x = func.dfg.resolve_aliases(x);
    let Some(xi) = func.dfg.value_def(x).inst() else { return };
    let InstructionData::Binary { opcode: Opcode::Iadd, args: [p0, p1] } = func.dfg.insts[xi] else { return };
    let _ = h;
    let red = |func: &Function, v: Value| -> Option<Value> {
        let v = func.dfg.resolve_aliases(v);
        let i = func.dfg.value_def(v).inst()?;
        let InstructionData::Unary { opcode: Opcode::Ireduce, arg } = func.dfg.insts[i] else { return None };
        let q = func.dfg.resolve_aliases(arg);
        (func.dfg.value_type(q) == wty && matches!(func.dfg.value_def(q), cranelift_codegen::ir::ValueDef::Param(..)))
            .then_some(q)
    };
    let outside = |func: &Function, v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        iconst(func, v).is_some() || def_block(func, v).is_some_and(|b| !body.contains(&b) && !func.layout.is_cold(b))
    };
    let (a, q) = match (red(func, p0), red(func, p1)) {
        (Some(q), _) if outside(func, p1) => (func.dfg.resolve_aliases(p1), q),
        (_, Some(q)) if outside(func, p0) => (func.dfg.resolve_aliases(p0), q),
        _ => return,
    };
    // A constant must read the same as the range proof read it.
    let ka = iconst(func, a);
    if let Some(k) = ka {
        let nty = func.dfg.value_type(a);
        let m = if nty.bits() >= 64 { -1i64 } else { (1i64 << nty.bits()) - 1 };
        if k < 0 || k & m != k {
            return;
        }
    }
    let mut pos = FuncCursor::new(func).at_inst(ui);
    let ua = match ka {
        Some(k) => pos.ins().iconst(wty, k),
        None => pos.ins().uextend(wty, a),
    };
    pos.func.replace(ui).iadd(ua, q);
}

#[allow(clippy::too_many_arguments)]
fn shl_aff(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    info: &LoopInfo,
    body: &FxHashSet<Block>,
    depth: usize,
    x: Value,
    k: i64,
    mut nw: Option<&mut Narrow>,
) -> Option<Aff> {
    let bits = func.dfg.value_type(func.dfg.resolve_aliases(x)).bits() as i64;
    if !(0..bits.min(63)).contains(&k) {
        return None;
    }
    let f = 1i64 << k;
    let mut af = affine_r(func, cfg, dt, info, body, depth - 1, x, nw.as_deref_mut())?;
    let Lin::K(c) = af.m else { return None };
    af.m = Lin::K(c.checked_mul(f)?);
    for t in af.b.iter_mut() {
        t.k = t.k.checked_mul(f)?;
    }
    nw?.used = true;
    Some(af)
}

/// Same-function remapper for cloning the loop body. Blocks inside the loop
/// map to their clones; everything else is the identity.
struct CloneMap<'a> {
    func: &'a mut Function,
    vmap: &'a FxHashMap<Value, Value>,
    bmap: &'a FxHashMap<Block, Block>,
}

impl CloneMap<'_> {
    fn mv(&self, v: Value) -> Value {
        let v = self.func.dfg.resolve_aliases(v);
        self.vmap.get(&v).copied().unwrap_or(v)
    }
}

impl InstructionMapper for CloneMap<'_> {
    fn map_value(&mut self, value: Value) -> Value {
        self.mv(value)
    }
    fn map_value_list(&mut self, value_list: ValueList) -> ValueList {
        let mut out = ValueList::new();
        let vals: Vec<Value> = value_list.as_slice(&self.func.dfg.value_lists).to_vec();
        for v in vals {
            out.push(self.mv(v), &mut self.func.dfg.value_lists);
        }
        out
    }
    fn map_global_value(&mut self, gv: GlobalValue) -> GlobalValue {
        gv
    }
    fn map_jump_table(&mut self, jt: JumpTable) -> JumpTable {
        let def = self.map_block_call(self.func.dfg.jump_tables[jt].default_block());
        let calls: Vec<BlockCall> = self.func.dfg.jump_tables[jt].as_slice().to_vec();
        let table: SmallVec<[BlockCall; 8]> =
            calls.iter().map(|bc| self.map_block_call(*bc)).collect();
        self.func
            .dfg
            .jump_tables
            .push(JumpTableData::new(def, &table))
    }
    fn map_exception_table(&mut self, et: ExceptionTable) -> ExceptionTable {
        let (sig, nrv, orig): (_, _, SmallVec<[ExceptionTableItem; 4]>) = {
            let e = &self.func.dfg.exception_tables[et];
            (e.signature(), *e.normal_return(), e.items().collect())
        };
        let nr = self.map_block_call(nrv);
        let items: SmallVec<[ExceptionTableItem; 4]> = orig
            .iter()
            .map(|item| match *item {
                ExceptionTableItem::Tag(t, bc) => {
                    ExceptionTableItem::Tag(t, self.map_block_call(bc))
                }
                ExceptionTableItem::Default(bc) => {
                    ExceptionTableItem::Default(self.map_block_call(bc))
                }
                ExceptionTableItem::Context(v) => ExceptionTableItem::Context(self.mv(v)),
            })
            .collect();
        self.func
            .dfg
            .exception_tables
            .push(cranelift_codegen::ir::ExceptionTableData::new(
                sig, nr, items,
            ))
    }
    fn map_block_call(&mut self, bc: BlockCall) -> BlockCall {
        let blk = bc.block(&self.func.dfg.value_lists);
        let nb = self.bmap.get(&blk).copied().unwrap_or(blk);
        let args: Vec<BlockArg> = bc
            .args(&self.func.dfg.value_lists)
            .map(|a| match a {
                BlockArg::Value(v) => BlockArg::Value(self.mv(v)),
                a => a,
            })
            .collect();
        BlockCall::new(nb, args.iter().copied(), &mut self.func.dfg.value_lists)
    }
    fn map_block(&mut self, block: Block) -> Block {
        self.bmap.get(&block).copied().unwrap_or(block)
    }
    fn map_func_ref(&mut self, r: FuncRef) -> FuncRef {
        r
    }
    fn map_sig_ref(&mut self, r: SigRef) -> SigRef {
        r
    }
    fn map_stack_slot(&mut self, s: StackSlot) -> StackSlot {
        s
    }
    fn map_dynamic_stack_slot(&mut self, s: DynamicStackSlot) -> DynamicStackSlot {
        s
    }
    fn map_constant(&mut self, c: Constant) -> Constant {
        c
    }
    fn map_immediate(&mut self, i: Immediate) -> Immediate {
        i
    }
}

/// `bad` must die for the fold to be sound: the clone replaces the check's
/// unsafe edge with an unconditional jump to the safe successor, so every
/// path out of `bad` must stay in cold code and never reach a `return`.
/// A panic/trap chain qualifies; a cold *normal* exit does not — e.g. the
/// not-found edge of a `position`/`contains` scan under a cold caller is
/// cold yet live, and folding it drops the loop's exit, turning the scan
/// into an out-of-bounds read (stage2 rustc `parse_cfg`: `s.contains('=')`
/// spuriously true for every `s`).
/// `throw_ret`: under emulated EH (COFF panic=unwind) a "throw" unwinds by
/// early-return, so a panic cold-path ends `call panic_*; load tls_flag;
/// return` instead of trapping. Admit a `return` only when a call and a load
/// off the `tls_value` flag address precede it — a live cold exit like
/// `contains`' `call missing; return` never reads the EH slot, so it still
/// counts as a live edge.
fn dead_end(func: &Function, bad: Block, throw_ret: bool) -> bool {
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![bad];
    // Emulated-EH rethrow paths run drop glue (dozens of cold blocks) between
    // the flag check and the dummy `return` that propagates the exception to
    // the caller. Admit `return`s when a block itself does `call panic_*;
    // load flag` — every reachable return is then past the flag check (the
    // unset arm traps), i.e. a rethrow. The TLS-flag load only exists under
    // emulated EH, so the `call && flag` shape is self-identifying and needs
    // no `throw_ret` gate: leaf throwers (panic_bounds_check callers with no
    // landing pad of their own) end every OOB edge in exactly this shape.
    let mut rethrow = false;
    let dbg = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::bcheck", tracing::Level::DEBUG);
    while let Some(b) = stack.pop() {
        if !seen.insert(b) {
            continue;
        }
        if seen.len() > 64 {
            if dbg {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::bcheck", "dead_end blk{}: bail seen={} cold={}",
                        b.as_u32(),
                        seen.len(),
                        func.layout.is_cold(b)
                    )
                };
            }
            return false;
        }
        let (mut call, mut flag) = (false, false);
        let mut flag_brif = false;
        for i in func.layout.block_insts(b) {
            let d = &func.dfg.insts[i];
            match d.opcode() {
                Opcode::Call | Opcode::CallIndirect => call = true,
                Opcode::Load => {
                    if let InstructionData::Load { arg, .. } = *d
                        && let Some(ai) = func.dfg.resolved_value_def(arg).inst()
                        && func.dfg.insts[ai].opcode() == Opcode::TlsValue
                    {
                        flag = true;
                    }
                }
                Opcode::Brif => {
                    if let InstructionData::Brif { arg, .. } = *d {
                        if let Some(li) = func.dfg.resolved_value_def(arg).inst()
                            && let InstructionData::Load { arg: la, .. } = func.dfg.insts[li]
                            && let Some(ai) = func.dfg.resolved_value_def(la).inst()
                            && func.dfg.insts[ai].opcode() == Opcode::TlsValue
                        {
                            flag_brif = true;
                        }
                    }
                }
                Opcode::Return if !(call && flag || (throw_ret && rethrow)) => {
                    if dbg {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::bcheck", "dead_end blk{}: live return throw_ret={throw_ret} call={call} flag={flag} rethrow={rethrow}",
                                b.as_u32()
                            )
                        };
                    }
                    return false;
                }
                _ => {}
            }
            if b == bad {
                // `call; load flag` identifies a throw only when nothing
                // branches on the flag: a known-throwing callee (panic_*)
                // leaves the load dead, while a normal call's flag check
                // keeps a live flag-clear continuation — exactly the
                // `call f; load flag; brif flag` every emulated-EH call
                // site emits. `rethrow` admitting downstream returns is
                // sound only in the first case.
                rethrow = call && flag && !flag_brif;
            }
            let dests = d.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            // `try_call` lists its exception-handler edges first and the
            // normal-return continuation last. An unwinding callee leaves
            // the frame — the exception path runs cleanup and resignals,
            // it can't resume this loop — so only the normal edge can
            // reach back (loopidiom::deadend makes the same assumption).
            let dests: &[cranelift_codegen::ir::BlockCall] = match d.opcode() {
                Opcode::TryCall | Opcode::TryCallIndirect => {
                    dests.last().map_or(&[], |bc| std::slice::from_ref(bc))
                }
                _ => dests,
            };
            for bc in dests {
                stack.push(bc.block(&func.dfg.value_lists));
            }
        }
    }
    true
}

/// The clone set for loop versioning: `body` plus every block fully
/// enclosed by it (all CFG preds inside). Cold trap blocks and private
/// exits can freely use body values, so sharing them between versions
/// would break dominance. Blocks with a pred outside the region stay
/// shared — but only when nothing past them uses a region value: a
/// region edge into a shared block is cloned too, and the clone path
/// bypasses the value's def, breaking dominance of uses reachable
/// through the shared block. Any boundary target whose non-region cone
/// uses a region value is absorbed as well. `None` when the region
/// outgrows `body` by more than MAX_REGION_EXTRA.
fn closed_region(
    func: &Function,
    cfg: &ControlFlowGraph,
    body: &FxHashSet<Block>,
) -> Option<FxHashSet<Block>> {
    closed_region_opt(
        func,
        cfg,
        body,
        pliron_cfg::env_is("PLIRON_BCHECK_TIGHT_REGION", "1"),
    )
}

fn closed_region_opt(
    func: &Function,
    cfg: &ControlFlowGraph,
    body: &FxHashSet<Block>,
    tight: bool,
) -> Option<FxHashSet<Block>> {
    let mut region: FxHashSet<Block> = body.clone();
    // "All preds in region" as a decremental count + worklist rather
    // than rescanning every block per growth round: `pending[b]` is the
    // number of b's preds still outside the region and each edge is
    // decremented once for the whole call — O(edges) total, not
    // O(rounds * blocks). Zero-pred blocks are never absorbed.
    //
    // Under `tight` (`PLIRON_BCHECK_TIGHT_REGION=1`), skip the eager
    // all-preds-in-region seeding: only absorb boundary targets that
    // actually leak a region value (or re-enter an absorbed non-body
    // block). This prevents cloning a whole downstream sibling loop
    // (like `serde_json::error::make_error`'s `block372 -> block377`),
    // which otherwise gets duplicated and re-versioned independently.
    let mut pending: FxHashMap<Block, usize> = FxHashMap::default();
    let mut ready: Vec<Block> = Vec::new();
    if !tight {
        for b in func.layout.blocks() {
            if region.contains(&b) || cfg.pred_iter(b).next().is_none() {
                continue;
            }
            let n = cfg
                .pred_iter(b)
                .filter(|p| !region.contains(&p.block))
                .count();
            if n == 0 {
                ready.push(b);
            }
            pending.insert(b, n);
        }
    }
    loop {
        while let Some(x) = ready.pop() {
            if !region.insert(x) {
                continue;
            }
            if !tight {
                for s in cfg.succ_iter(x) {
                    if region.contains(&s) {
                        continue;
                    }
                    if let Some(c) = pending.get_mut(&s) {
                        *c = c.saturating_sub(1);
                        if *c == 0 {
                            ready.push(s);
                        }
                    }
                }
            }
        }
        if region.len() - body.len() > MAX_REGION_EXTRA {
            return None;
        }
        let mut rvals: FxHashSet<Value> = FxHashSet::default();
        for &r in &region {
            rvals.extend(func.dfg.block_params(r).iter().copied());
            for i in func.layout.block_insts(r) {
                rvals.extend(func.dfg.inst_results(i).iter().copied());
            }
        }
        let uses_region = |func: &Function, x: Block| {
            for i in func.layout.block_insts(x) {
                if func
                    .dfg
                    .inst_args(i)
                    .iter()
                    .any(|&v| rvals.contains(&func.dfg.resolve_aliases(v)))
                {
                    return true;
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    if bc.args(&func.dfg.value_lists).any(|a| {
                        matches!(a, BlockArg::Value(v) if {
                            rvals.contains(&func.dfg.resolve_aliases(v))
                        })
                    }) {
                        return true;
                    }
                }
                if let InstructionData::TryCall { exception, .. }
                | InstructionData::TryCallIndirect { exception, .. } = func.dfg.insts[i]
                    && func.dfg.exception_tables[exception].items().any(|it| {
                        matches!(it, ExceptionTableItem::Context(v) if {
                            rvals.contains(&func.dfg.resolve_aliases(v))
                        })
                    })
                {
                    return true;
                }
            }
            false
        };
        // Leak check, batched: the original walked each boundary
        // target's forward cone separately and the cones overlap, so
        // the round cost O(targets * blocks). One backward walk from
        // every non-region block that uses a region value marks exactly
        // the blocks that can reach such a use — a target leaks iff it
        // is marked. This absorbs every leaking target in one pass
        // (the original absorbed one at a time and could prune a later
        // target's cone through an earlier absorb), so the result is a
        // superset of the old fixpoint — conservative, and may hit the
        // region cap one round sooner.
        // A shared block with an edge back into an absorbed (non-body)
        // block leaks too: the clone reaches it, then re-enters the
        // *original* absorbed block, whose uses of region values the clone
        // path never defined (zopfli `encode_tree_no_output`: an exit
        // path's inner loop jumped back into a block reading an exit-block
        // def). Edges into `body` are the header's entries — the guard
        // re-chooses the version there.
        let reenters = |x: Block| {
            cfg.succ_iter(x)
                .any(|s| region.contains(&s) && !body.contains(&s))
        };
        let mut reached: FxHashSet<Block> = FxHashSet::default();
        let mut stack: Vec<Block> = Vec::new();
        for b in func.layout.blocks() {
            if !region.contains(&b)
                && (uses_region(func, b) || reenters(b))
                && reached.insert(b)
            {
                stack.push(b);
            }
        }
        let mut targets: FxHashSet<Block> = FxHashSet::default();
        for &r in &region {
            let Some(t) = func.layout.last_inst(r) else {
                continue;
            };
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                let d = bc.block(&func.dfg.value_lists);
                if !region.contains(&d) {
                    targets.insert(d);
                }
            }
        }
        while let Some(x) = stack.pop() {
            for p in cfg.pred_iter(x) {
                if !region.contains(&p.block) && reached.insert(p.block) {
                    stack.push(p.block);
                }
            }
        }
        let mut grew = false;
        for t in targets {
            if reached.contains(&t) {
                ready.push(t);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    Some(region)
}

/// Clone `region` (the loop body plus enclosed blocks) in RPO so in-loop
/// defs precede their uses. Insts in `fold` (mapped to a branch-dest
/// slot) become an unconditional `jump` to that destination in the
/// clone. Returns the block map; `bmap[h]` is the clone's header.
pub(crate) fn clone_region(
    func: &mut Function,
    h: Block,
    region: &FxHashSet<Block>,
    fold: &FxHashMap<Inst, usize>,
) -> FxHashMap<Block, Block> {
    clone_region_vm(func, h, region, fold).0
}

/// `clone_region`, also returning the value map (original -> clone).
pub(crate) fn clone_region_vm(
    func: &mut Function,
    h: Block,
    region: &FxHashSet<Block>,
    fold: &FxHashMap<Inst, usize>,
) -> (FxHashMap<Block, Block>, FxHashMap<Value, Value>) {
    let rpo = {
        let mut seen = FxHashSet::default();
        let mut post = Vec::new();
        let mut stack = vec![(h, false)];
        while let Some((b, done)) = stack.pop() {
            if done {
                post.push(b);
                continue;
            }
            if !seen.insert(b) {
                continue;
            }
            stack.push((b, true));
            if let Some(t) = func.layout.last_inst(b) {
                for bc in func.dfg.insts[t]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    let d = bc.block(&func.dfg.value_lists);
                    if region.contains(&d) {
                        stack.push((d, false));
                    }
                }
            }
        }
        post.reverse();
        post
    };
    let mut bmap: FxHashMap<Block, Block> = FxHashMap::default();
    let mut vmap: FxHashMap<Value, Value> = FxHashMap::default();
    for &b in &rpo {
        let nb = func.dfg.make_block();
        func.layout.append_block(nb);
        if func.layout.is_cold(b) {
            func.layout.set_cold(nb);
        }
        let bparams: Vec<Value> = func.dfg.block_params(b).to_vec();
        for &p in &bparams {
            let ty = func.dfg.value_type(p);
            let np = func.dfg.append_block_param(nb, ty);
            vmap.insert(p, np);
        }
        bmap.insert(b, nb);
    }
    for &b in &rpo {
        let nb = bmap[&b];
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for i in insts {
            if let Some(&slot) = fold.get(&i) {
                let bc = func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[slot];
                let nbc = {
                    let mut cm = CloneMap {
                        func,
                        vmap: &vmap,
                        bmap: &bmap,
                    };
                    cm.map_block_call(bc)
                };
                let args: Vec<BlockArg> = nbc.args(&func.dfg.value_lists).collect();
                let nblk = nbc.block(&func.dfg.value_lists);
                let mut pos = FuncCursor::new(func).at_bottom(nb);
                pos.ins().jump(nblk, &args);
                continue;
            }
            let src_data = func.dfg.insts[i];
            let data = {
                let mut cm = CloneMap {
                    func,
                    vmap: &vmap,
                    bmap: &bmap,
                };
                src_data.map(&mut cm)
            };
            let ni = func.dfg.make_inst(data);
            let ctv = func.dfg.ctrl_typevar(i);
            func.set_srcloc(ni, func.srcloc(i));
            func.dfg.make_inst_results(ni, ctv);
            func.layout.append_inst(ni, nb);
            for (&o, &n) in func
                .dfg
                .inst_results(i)
                .iter()
                .zip(func.dfg.inst_results(ni).iter())
            {
                vmap.insert(func.dfg.resolve_aliases(o), n);
            }
        }
    }
    (bmap, vmap)
}

/// Redirect every entry edge in `entries` to `g`, keeping its args.
fn retarget_entries(func: &mut Function, entries: &[Edge], g: Block) {
    for e in entries {
        let args: Vec<BlockArg> = func.dfg.insts[e.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[e.slot]
            .args(&func.dfg.value_lists)
            .collect();
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[e.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[e.slot];
        *bc = BlockCall::new(g, args.iter().copied(), &mut dfg.value_lists);
    }
}

fn run_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    name: &str,
    throw_ret: bool,
    seen: &mut FxHashSet<Block>,
    use_scev: bool,
    skip_revsub: bool,
    fold_revsub: bool,
) -> usize {
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::bcheck", tracing::Level::DEBUG);
    let h = la.loop_header(lp);
    if !seen.insert(h) {
        return 0;
    }
    // Revsub tautologies proven below (`PLIRON_BCHECK_FOLD_REVSUB`): folded
    // on every way out of this function, versioned or not.
    let mut revsub_folds: Vec<(Inst, usize)> = Vec::new();
    macro_rules! bail {
        ($why:expr) => {{
            if debug {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::bcheck", "bcheck {name} block{}: {}", h.as_u32(), $why) };
            }
            return apply_revsub_folds(func, &revsub_folds);
        }};
    }
    if !dt.is_reachable(h) {
        bail!("unreachable");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    let n_insts: usize = body
        .iter()
        .map(|&b| func.layout.block_insts(b).count())
        .sum();
    let max_body = pliron_cfg::env_get("PLIRON_BCHECK_MAX_BODY")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(MAX_BODY);
    if n_insts > max_body {
        bail!("too big");
    }
    let Some(region) = closed_region(func, cfg, &body) else {
        bail!("region too big");
    };
    let edges = edges_to(func, cfg, h);
    let mut entries: Vec<Edge> = Vec::new();
    let mut backs: Vec<Edge> = Vec::new();
    for e in edges {
        let pb = func.layout.inst_block(e.inst).unwrap();
        if body.contains(&pb) {
            backs.push(e);
        } else {
            entries.push(e);
        }
    }
    if backs.is_empty() || entries.is_empty() {
        bail!("no entry/back edge");
    }
    // With a single backedge a bound test at the latch constrains the
    // next iteration's iv; with several backedges each latch test only
    // constrains its own edge, so the iv's in-body bound must come from
    // the header's own test (re-checked on every trip).
    let single = backs.len() == 1;
    let latch = func.layout.inst_block(backs[0].inst).unwrap();
    let sites: &[Block] = if single { &[latch, h] } else { &[h] };
    let params = func.dfg.block_params(h).to_vec();
    // The value fed for each param — only kept when every backedge
    // passes the same resolved value, so a step read on `ba` constrains
    // all of them.
    let bargs: Vec<Option<Value>> = params
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let mut it = backs
                .iter()
                .map(|e| edge_arg(func, e, i).map(|v| func.dfg.resolve_aliases(v)));
            let first = it.next().flatten();
            first.filter(|f| it.all(|v| v == Some(*f)))
        })
        .collect();
    let eargs: Vec<Option<Value>> = params
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let mut it = entries
                .iter()
                .map(|e| edge_arg(func, e, i).map(|v| func.dfg.resolve_aliases(v)));
            let first = it.next().flatten();
            first.filter(|f| it.all(|v| v == Some(*f)))
        })
        .collect();

    // Bound test `brif (icmp cc a, bound)` at `site` whose continue edge is
    // `cs`: for the latch that's the edge back to h; for the header it's the
    // edge staying in the body. Returns (bound, adj, inst) where the last
    // counter value entering the body is `bound - adj`.
    let bound_test = |site: Block, p: Value, ba: Value| -> Option<(Value, i64, Inst)> {
        let i = func.layout.last_inst(site)?;
        if func.dfg.insts[i].opcode() != Opcode::Brif {
            return None;
        }
        let dests =
            func.dfg.insts[i].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        let in_latch = site == latch;
        let cs = if in_latch {
            dests
                .iter()
                .position(|bc| bc.block(&func.dfg.value_lists) == h)?
        } else {
            let mut cs = None;
            for (s, bc) in dests.iter().enumerate() {
                if body.contains(&bc.block(&func.dfg.value_lists)) {
                    if cs.replace(s).is_some() {
                        return None;
                    }
                }
            }
            cs?
        };
        if body.contains(&dests[1 - cs].block(&func.dfg.value_lists)) {
            return None;
        }
        if (use_scev || pliron_cfg::env_is("PLIRON_BCHECK_COLDEXIT", "1"))
            && func.layout.is_cold(dests[1 - cs].block(&func.dfg.value_lists))
        {
            return None;
        }
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[i] else {
            return None;
        };
        let ci = func.dfg.resolved_value_def(c).inst()?;
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } = func.dfg.insts[ci]
        else {
            return None;
        };
        // Normalize to the continue-condition.
        let cond = if cs == 0 { cond } else { cond.complement() };
        for (a, b, cc) in [(x, y, cond), (y, x, cond.swap_args())] {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            // At the latch, testing `next` (ba = iv+1) bounds the next trip:
            // `next < bound` -> last iv is bound-1. Testing `p` bounds the
            // *following* iteration, so the body can still see iv = bound.
            // At the header the test gates the body directly.
            let adj = match (cc, in_latch, a == ba, a == p) {
                (IntCC::UnsignedLessThan, true, true, _) => 1,
                (IntCC::UnsignedLessThanOrEqual, true, true, _) => 0,
                (IntCC::UnsignedLessThan, true, false, true) => 0,
                (IntCC::UnsignedLessThanOrEqual, true, false, true) => -1,
                (IntCC::UnsignedLessThan, false, _, true) => 1,
                (IntCC::UnsignedLessThanOrEqual, false, _, true) => 0,
                // `brif (iv == limit), exit, body` with `iv` starting at 0
                // and stepping by 1. The values that enter the body are
                // `0, 1, ..., limit-1`: the same set as `iv < limit`. A
                // nonzero entry can sit above `limit` and wrap all the way
                // around, which `<` would not, so that stays uncounted.
                (IntCC::NotEqual, false, _, true)
                    if matches!(step_of(func, p, ba), Some(Step::K(1)))
                        && zero_entry(func, &params, &eargs, p) =>
                {
                    1
                }
                _ => continue,
            };
            return Some((b, adj, i));
        }
        None
    };

    // Find the counting param: stepped `+1`, with a bound test at the latch
    // or the header.
    let mut info: Option<LoopInfo> = None;
    'iv: for (idx, &p) in params.iter().enumerate() {
        let ty = func.dfg.value_type(p);
        if !ty.is_int() || ty.bits() > 64 {
            continue;
        }
        let Some(ba) = bargs[idx] else { continue };
        let Some(istep) = step_of(func, p, ba) else {
            continue;
        };
        // iv's entry value is a constant only when all entry edges agree.
        let mut iv0k = None;
        let mut same = true;
        for e in &entries {
            match edge_arg(func, e, idx).and_then(|v| iconst(func, v)) {
                Some(c) if iv0k.is_none_or(|k| k == c) => iv0k = Some(c),
                _ => {
                    same = false;
                    break;
                }
            }
        }
        if !same {
            iv0k = None;
        }
        for &site in sites {
            let Some((bound, adj, _)) = bound_test(site, p, ba) else {
                continue;
            };
            let mut lo = LoopInfo {
                iv: p,
                iv0: idx,
                iv0k,
                bound,
                adj,
                stepped: FxHashMap::default(),
                g: None,
                h,
                bargs: bargs.clone(),
                eargs: eargs.clone(),
                span: None,
            };
            if !invariant_v(func, cfg, dt, &lo, &body, bound, &mut FxHashSet::default(), 8)
                || matches!(istep, Step::V(sv) if !invariant_v(func, cfg, dt, &lo, &body, sv, &mut FxHashSet::default(), 8))
            {
                continue;
            }
            for (j, &q) in params.iter().enumerate() {
                if j == idx {
                    continue;
                }
                let Some(qa) = bargs[j] else { continue };
                let Some(s) = step_of(func, q, qa) else {
                    continue;
                };
                let inv = match s {
                    Step::K(_) => true,
                    Step::V(sv) => invariant_v(func, cfg, dt, &lo, &body, sv, &mut FxHashSet::default(), 8),
                };
                if inv {
                    lo.stepped.insert(q, (j, s));
                }
            }
            info = Some(lo);
            break 'iv;
        }
    }
    // No `+1` counting iv? The header's own `p < B` test still bounds `p`
    // on every in-body iteration, so an interior `(p + k) < len` check is
    // implied whenever `B - adj + k < len` — provable once in the guard
    // block with no trip count. `bsub_iv` marks the fallback: checks
    // matching `p`/`p + k` take the bound guard instead of affine `hi`.
    let mut scev_trip_inst: Option<Inst> = None;
    let (mut info, bsub_iv) = match info {
        Some(i) => (i, None),
        None => {
            if use_scev
                && let Some((lo, ti)) = scev_counted(
                    func, cfg, dt, la, lp, &body, &params, &entries, &bargs, &eargs,
                )
            {
                scev_trip_inst = Some(ti);
                (lo, None)
            } else {
            let mut found = None;
            for (ix, &p) in params.iter().enumerate() {
                let ty = func.dfg.value_type(p);
                if !ty.is_int() || ty.bits() > 64 {
                    continue;
                }
                let Some((bound, adj, _)) = bound_test(h, p, bargs[ix].unwrap_or(p)) else {
                    continue;
                };
                let lo = LoopInfo {
                    iv: p,
                    iv0: ix,
                    iv0k: None,
                    bound,
                    adj,
                    stepped: FxHashMap::default(),
                    g: None,
                    h,
                    bargs: bargs.clone(),
                    eargs: eargs.clone(),
                    span: None,
                };
                if invariant_v(func, cfg, dt, &lo, &body, bound, &mut FxHashSet::default(), 8) {
                    found = Some(lo);
                    break;
                }
            }
            if let Some(lo) = found {
                let iv = lo.iv;
                (lo, Some(iv))
            } else if let Some(lo) = ptr_counted(func, cfg, dt, h, &body, &params, &eargs, &bargs) {
                (lo, None)
            } else {
                bail!("no counting iv")
            }
            }
        }
    };

    // The loop's own bound tests are never foldable: their "bad" edge is
    // the exit path, not a redundant panic — folding the test removes the
    // exit and turns the loop infinite even when the edge is dead.
    let mut trip_tests: FxHashSet<Inst> = FxHashSet::default();
    let mut header_strict_lt: Option<(Value, Block)> = None;
    if let Some(ti) = scev_trip_inst {
        trip_tests.insert(ti);
    } else {
        let iv = info.iv;
        let ba = bargs[info.iv0].unwrap_or(iv);
        for &site in sites {
            if let Some((bval, adj, ti)) = bound_test(site, iv, ba) {
                trip_tests.insert(ti);
                if skip_revsub
                    && site == h
                    && adj == 1
                    && info.span.is_none()
                    && bsub_iv.is_none()
                    && header_strict_lt.is_none()
                {
                    let dests = func.dfg.insts[ti]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                    let mut cont = None;
                    let mut unique = true;
                    for bc in dests {
                        let d = bc.block(&func.dfg.value_lists);
                        if body.contains(&d) {
                            if cont.replace(d).is_some() {
                                unique = false;
                                break;
                            }
                        }
                    }
                    if unique
                        && let Some(cs_blk) = cont
                        && cfg.pred_iter(cs_blk).count() == 1
                    {
                        header_strict_lt = Some((func.dfg.resolve_aliases(bval), cs_blk));
                    }
                }
            }
        }
    }

    // Foldable checks: `brif (icmp cc idx, len)` where idx is affine in the
    // counter, len invariant, and the unsafe edge is a cold (panic) block.
    let mut checks: Vec<Chk> = Vec::new();
    let mut total_checks = 0usize;
    let narrow = narrow_on() && bsub_iv.is_none();
    let mut groups = 0u32;
    'blk: for &b in &body {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        if func.dfg.insts[t].opcode() != Opcode::Brif || trip_tests.contains(&t) {
            continue;
        }
        let to_cold = func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .any(|bc| func.layout.is_cold(bc.block(&func.dfg.value_lists)));
        let InstructionData::Brif { arg: c, .. } = func.dfg.insts[t] else {
            if to_cold {
                total_checks += 1;
            }
            continue;
        };
        // A `brif iconst` to cold is already folded (e.g. by celim after the
        // count test proves the check); it costs nothing in the clone, so it
        // doesn't count as a residual check for partial versioning.
        if to_cold && iconst(func, c).is_none() {
            total_checks += 1;
        }
        let Some(ci) = func.dfg.resolved_value_def(c).inst() else {
            continue;
        };
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } = func.dfg.insts[ci]
        else {
            continue;
        };
        for (a, bb, cc) in [(x, y, cond), (y, x, cond.swap_args())] {
            let (a, bb) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(bb));
            let (safe_true, le) = match cc {
                IntCC::UnsignedLessThan => (true, false),
                IntCC::UnsignedLessThanOrEqual => (true, true),
                IntCC::UnsignedGreaterThanOrEqual => (false, false),
                IntCC::UnsignedGreaterThan => (false, true),
                _ => continue,
            };
            // `x u> x + K` (K > 0): the add wraps. Safe exactly when `x`
            // stays at most `2^n - 1 - K`, a constant limit.
            let mut lenk: Option<u64> = None;
            let mut kbits = 0u32;
            if narrow
                && let Some(ai) = func.dfg.value_def(bb).inst()
                && let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [p0, p1],
                } = func.dfg.insts[ai]
                && let Some(k) = (func.dfg.resolve_aliases(p0) == a)
                    .then(|| iconst(func, p1))
                    .or_else(|| (func.dfg.resolve_aliases(p1) == a).then(|| iconst(func, p0)))
                    .flatten()
            {
                let bits = func.dfg.value_type(a).bits();
                let umax = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                let k = k as u64 & umax;
                if k != 0 {
                    lenk = Some(umax - k);
                    kbits = bits;
                }
            }
            let le = if lenk.is_some() { true } else { le };
            if lenk.is_none()
                && !invariant_v(func, cfg, dt, &info, &body, bb, &mut FxHashSet::default(), 8)
            {
                if debug {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::bcheck", "bcheck {name} block{}: blk{} len {bb:?} not invariant (icmp {x:?} {cc:?} {y:?})",
                            h.as_u32(),
                            b.as_u32()
                        )
                    };
                }
                continue;
            }
            // Bound-subsumption: `a` is `iv` or `iv + k` (k >= 0) — the
            // header's bound test caps it without a trip count.
            let mut nw = Narrow::default();
            let mut bsub = None;
            if let Some(p) = bsub_iv {
                if a == p {
                    bsub = Some(0);
                } else if let Some(i) = func.dfg.value_def(a).inst()
                    && let InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [x, y],
                    } = func.dfg.insts[i]
                    && let Some(k) = (func.dfg.resolve_aliases(x) == p)
                        .then(|| iconst(func, y))
                        .or_else(|| (func.dfg.resolve_aliases(y) == p).then(|| iconst(func, x)))
                        .flatten()
                    && k >= 0
                {
                    bsub = Some(k);
                }
            }
            let aff = if bsub.is_some() {
                Aff {
                    m: Lin::K(0),
                    b: SmallVec::new(),
                }
            } else if bsub_iv.is_some() {
                // Fallback mode: `affine` assumes a unit-step iv, which `p`
                // is not — only `p + k` (handled above) and constant
                // `ubound` caps are sound here.
                match ubound(func, a).filter(|_| ubound_on()) {
                    Some(k) => Aff {
                        m: Lin::K(0),
                        b: [Term {
                            v: Lin::K(k as i64),
                            k: 1,
                        }]
                        .into_iter()
                        .collect(),
                    },
                    None => continue,
                }
            } else if narrow {
                match affine_r(func, cfg, dt, &info, &body, MAX_AFFINE_DEPTH + 4, a, Some(&mut nw)) {
                    Some(af) => af,
                    None => {
                        if debug && pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::bcheck", "bcheck {name} block{}: blk{} idx {a:?} not affine", h.as_u32(), b.as_u32());
                        }
                        continue;
                    }
                }
            } else {
                match affine(func, cfg, dt, &info, &body, MAX_AFFINE_DEPTH, a) {
                    Some(af) => af,
                    // (x64 wt note) data-dependent but range-limited index:
                    // `cnt[a[i]]` with a u8 `a` is `hi = 255`, not affine. A
                    // `ubound` cap synthesizes a constant Aff so the guard is
                    // `tymax < len` — hist's exact version.
                    None if ubound_on() => match ubound(func, a) {
                        Some(k) => Aff {
                            m: Lin::K(0),
                            b: [Term {
                                v: Lin::K(k as i64),
                                k: 1,
                            }]
                            .into_iter()
                            .collect(),
                        },
                        None => continue,
                    },
                    None => continue,
                }
            };
            let dests = func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            let safe_slot = if safe_true { 0 } else { 1 };
            let bad = dests[1 - safe_slot].block(&func.dfg.value_lists);
            if !dead_end(func, bad, throw_ret) {
                // PLIRON: "diamond" checks — the bad edge rejoins the loop
                // body instead of reaching a cold panic dead-end (e.g.
                // `if base < window { store }` in cubecl's memory_write:
                // every element pays a predictable branch a versioned
                // clone removes entirely). The `hi < len` proof makes the
                // fold exact regardless of where `bad` goes; the guards
                // are (a) `bad` is a body block — folding can't drop a
                // non-loop exit — and (b) the loop has an identified
                // counting exit (`trip_tests`), so the folded clone can't
                // go infinite on the contains-scan shape that motivated
                // `dead_end` for exits. `PLIRON_BCHECK_DIAMOND=0` off.
                if !(diamond_on()
                    && body.contains(&bad)
                    && !trip_tests.is_empty())
                {
                    if debug {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::bcheck", "bcheck {name} block{}: blk{} bad edge not dead (bsub={:?})",
                                h.as_u32(),
                                b.as_u32(),
                                bsub
                            )
                        };
                    }
                    continue;
                }
            }
            if let Some((bound, cs_blk)) = header_strict_lt
                && dt.block_dominates(cs_blk, b)
                && is_revsub_tautology(func, a, bb, le, info.iv, bound)
            {
                if debug && pliron_cfg::tracing_on() {
                    tracing::debug!(
                        target: "pliron::bcheck",
                        "bcheck {name} block{}: blk{} skipped revsub tautology",
                        h.as_u32(),
                        b.as_u32()
                    );
                }
                if to_cold && iconst(func, c).is_none() {
                    total_checks = total_checks.saturating_sub(1);
                }
                if fold_revsub {
                    revsub_folds.push((t, safe_slot));
                }
                continue 'blk;
            }
            // A narrow-read index or limit is proven in the wide domain
            // only: its compare type must be narrower than the guard's.
            let wbits = if func.dfg.value_type(info.iv) == types::I32 { 64 } else { 128 };
            if (nw.used || lenk.is_some())
                && func.dfg.value_type(a).bits() >= wbits
            {
                continue;
            }
            if nw.reqs.iter().any(|&(_, nb, _)| nb >= wbits) {
                continue;
            }
            groups += 1;
            if debug && pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::bcheck", "bcheck {name} block{}: blk{} check {a:?} lenk={lenk:?} reqs={}", h.as_u32(), b.as_u32(), nw.reqs.len());
            }
            for (r, nb, ext) in nw.reqs.drain(..) {
                checks.push(Chk {
                    inst: t,
                    safe_slot,
                    aff: r,
                    le: true,
                    len: bb,
                    bsub: None,
                    lenk: Some(if nb >= 64 { u64::MAX } else { (1u64 << nb) - 1 }),
                    kbits: nb,
                    synth: true,
                    group: groups,
                    ext: Some(ext),
                });
            }
            checks.push(Chk {
                inst: t,
                safe_slot,
                aff,
                le,
                len: bb,
                bsub,
                lenk,
                kbits,
                synth: false,
                group: groups,
                ext: None,
            });
            continue 'blk;
        }
        if checks.len() >= MAX_CHECKS {
            break;
        }
    }
    if checks.is_empty() {
        bail!("no foldable checks");
    }
    // Profitability guard for `PLIRON_BCHECK_SCEV`: in `appbench-w11`, all 9
    // `miniz_oxide` loops that caused `flate2_deflate` `+4.65M` (`+0.347%`,
    // `rsp` spills 30 -> 79) had `checks.len() == 1` and `total_checks == 0`
    // (no cold panic/trap bounds check). Requiring at least one cold bounds
    // check removes 100% of that regression while keeping `tiny_skia_2d`'s
    // `-2.25M` win.
    if scev_trip_inst.is_some()
        && total_checks == 0
        && !pliron_cfg::env_is("PLIRON_BCHECK_SCEV_NONCOLD", "1")
    {
        bail!("scev loop has no cold bounds checks");
    }
    // A single foldable check that leaves other checks behind isn't always
    // worth a loop clone: the fast copy still pays a cold branch per
    // iteration, and the tighter loop can actually be slower — in an RMW
    // loop the removed branch's issue slots keep same-address store->load
    // forwarding from replaying (hist same-key: ~0.9ms unversioned vs
    // ~1.3ms with the check removed, though random-key hist improves
    // ~28%). The hazard needs a load that can re-read a slot a store
    // wrote, so it's only a risk when the body has BOTH a non-affine store
    // AND a non-affine load (hist's `cnt[idx]` on both sides). A scatter
    // (`out[idx[i]] = val[i]`) has a non-affine store but only affine
    // loads — in safe-Rust aliasing terms no iteration can read back a
    // scattered slot — so versioning it is safe. This is a perf heuristic,
    // not a correctness gate: PLIRON_BCHECK_PARTIAL overrides entirely.
    // (x64 wt note: widened the original all-stores-affine rule to this
    // store+load test — merge-flag for native's bcheck.rs.)
    let nreal = checks.iter().filter(|c| !c.synth).count();
    // `PLIRON_BCHECK_NESTONE`: in a loop nested in another the guard runs
    // on every outer trip (its operands are usually the outer counter:
    // `ret[i + j]`), with an overflow test per term, about a dozen
    // instructions, to save one compare and branch per inner trip, and
    // the inner trip count is not known. core's bignum `mul_digits`
    // (`for (j, &b) in bb.iter().enumerate()`, 4 to 10 trips), counted
    // once `PLIRON_NFOLD_EARLY` folds its `Enumerate` niche: +1.8%
    // instructions, +12% cycles versioned.
    if nreal < 2 && nestone_on() && la.loop_parent(lp).is_some() {
        bail!("one check in a nested loop");
    }
    if nreal < total_checks && nreal < 2 && !crate::env_set("PLIRON_BCHECK_PARTIAL") {
        let mut dyn_store = false;
        let mut dyn_load = false;
        for &b in &body {
            for i in func.layout.block_insts(b) {
                match func.dfg.insts[i] {
                    InstructionData::Store { args, .. } => {
                        let ok = affine(func, cfg, dt, &info, &body, MAX_AFFINE_DEPTH, args[1])
                            .is_some_and(|af| !matches!(af.m, Lin::K(0)));
                        if !ok {
                            dyn_store = true;
                        }
                    }
                    InstructionData::Load { arg, .. } => {
                        let ok = affine(func, cfg, dt, &info, &body, MAX_AFFINE_DEPTH, arg)
                            .is_some_and(|af| !matches!(af.m, Lin::K(0)));
                        if !ok {
                            dyn_load = true;
                        }
                    }
                    _ => {
                        let op = func.dfg.insts[i].opcode();
                        // Atomics/memcpy/etc.: treat any exotic memory op as
                        // both sides of a potential forwarding chain.
                        if op.can_store() {
                            dyn_store = true;
                        }
                        if op.can_load() {
                            dyn_load = true;
                        }
                    }
                }
            }
        }
        if dyn_store && dyn_load {
            bail!("single partial check with possible same-addr store->load chain");
        }
    }

    // Guard/preheader block g takes h's params verbatim; every entry edge
    // is retargeted to it, so its params are the canonical entry values.
    let ity = func.dfg.value_type(info.iv);
    let wty = if ity == types::I32 {
        types::I64
    } else {
        types::I128
    };
    let gtys: Vec<Type> = func
        .dfg
        .block_params(h)
        .iter()
        .map(|&p| func.dfg.value_type(p))
        .collect();
    // When every contribution to `hi` is a non-negative unsigned quantity,
    // the wrap-catching semantics of the wide guard fall out of native
    // add/sub/mul carry flags: emit it in `ity` and AND in `!carry` — a
    // fraction of the i128 dependency chain.
    let umax: u64 = if ity.bits() < 64 {
        (1u64 << ity.bits()) - 1
    } else {
        u64::MAX
    };
    let kfits = |k: i64| k >= 0 && (k as u64) <= umax;
    // `gval` rematerializes constants at the emit type but passes other
    // loop-invariant operands through at their own type — which can be
    // wider than the iv's when the check (or a stepped param) works in a
    // wider index type. The narrow emission types every runtime operand
    // `ity`; the wide one extends each to `wty`. A check whose operands
    // fit neither can't be emitted — drop it before the guard exists (it
    // stays counted in `total_checks`, so the partial-versioning
    // accounting still treats it as residual).
    let vty = |func: &Function, v: Value| func.dfg.value_type(func.dfg.resolve_aliases(v));
    let narrowable = |func: &Function, c: &Chk| -> bool {
        if ity == types::I128 || c.lenk.is_some() {
            return false;
        }
        let l_ok = |l: &Lin| match l {
            Lin::K(_) => true,
            // A constant term is rematerialized masked to `ity`; require
            // it to fit so the emitted value equals the modeled one.
            Lin::V(v) | Lin::N(v) => match iconst(func, *v) {
                Some(k) => kfits(k),
                None => vty(func, *v) == ity,
            },
            Lin::P(i) => gtys[*i] == ity,
        };
        // `len` is masked-const or compared at `ity` verbatim.
        if iconst(func, c.len).is_none() && vty(func, c.len) != ity {
            return false;
        }
        if c.bsub.is_some() {
            return true;
        }
        let m_ok = match c.aff.m {
            Lin::K(k) => kfits(k),
            Lin::V(_) | Lin::P(_) => l_ok(&c.aff.m),
            Lin::N(_) => false,
        };
        m_ok && c.aff.b.iter().all(|t| {
            l_ok(&t.v)
                && match t.v {
                    Lin::K(kv) => kv
                        .checked_mul(t.k)
                        .is_some_and(|p| p >= 0 && (p as u64) <= umax),
                    Lin::V(_) | Lin::P(_) => kfits(t.k),
                    Lin::N(_) => false,
                }
        })
    };
    let fits_wide = |func: &Function, c: &Chk| -> bool {
        let fits = |v: Value| {
            iconst(func, v).is_some() || {
                let t = vty(func, v);
                t.is_int() && !t.is_vector() && t.bits() <= wty.bits()
            }
        };
        let l_fits = |l: &Lin| match l {
            Lin::K(_) => true,
            Lin::V(v) | Lin::N(v) => fits(*v),
            Lin::P(i) => gtys[*i].is_int() && gtys[*i].bits() <= wty.bits(),
        };
        (if c.lenk.is_some() { c.kbits < wty.bits() } else { fits(c.len) })
            && l_fits(&c.aff.m)
            && c.aff.b.iter().all(|t| l_fits(&t.v))
    };
    // A group stands or falls whole: a real check whose range requirement
    // cannot be emitted cannot fold.
    let dropped: FxHashSet<u32> = checks
        .iter()
        .filter(|c| !(narrowable(func, c) || fits_wide(func, c)))
        .map(|c| c.group)
        .collect();
    checks.retain(|c| !dropped.contains(&c.group));
    if checks.is_empty() {
        bail!("no emit-compatible checks");
    }
    let g = func.dfg.make_block();
    let pb = func.layout.inst_block(entries[0].inst).unwrap();
    func.layout.insert_block_after(g, pb);
    let gp: Vec<Value> = gtys
        .iter()
        .map(|&t| func.dfg.append_block_param(g, t))
        .collect();
    info.g = Some(g);

    // A loop-invariant value usable at g: constants are rematerialized, an
    // unchanged header param becomes its entry value (the uniform entry
    // arg when known — it dominates g — else g's opaque param), and an
    // in-body value `invariant_v` admitted is re-emitted by `remat_guard`.
    let gval = |info: &LoopInfo,
                gp: &[Value],
                body: &FxHashSet<Block>,
                pos: &mut FuncCursor,
                v: Value|
     -> Value {
        let v = pos.func.dfg.resolve_aliases(v);
        let v = if let Some(b) = def_block(pos.func, v)
            && b == info.h
            && let cranelift_codegen::ir::ValueDef::Param(_, n) = pos.func.dfg.value_def(v)
        {
            info.eargs.get(n).copied().flatten().unwrap_or(gp[n])
        } else {
            v
        };
        match iconst(pos.func, v) {
            Some(k) => iconst_masked(pos, ity, k),
            None => {
                let g = info.g.unwrap();
                remat_guard(pos, cfg, dt, body, info, gp, g, v)
            }
        }
    };
    let mut pos = FuncCursor::new(func).at_bottom(g);
    let zext = |pos: &mut FuncCursor, v: Value| -> Value {
        // `fits_wide` already capped operands at `wty`; a value already
        // there passes through (`uextend` needs a strictly narrower src).
        if pos.func.dfg.value_type(v) == wty {
            v
        } else {
            pos.ins().uextend(wty, v)
        }
    };
    let mut flags: Vec<Value> = Vec::new();
    let boundv = if let Some(span) = info.span {
        // Last index is `entry + n - 1`. A wrapping `entry + n` or
        // `n * stride` takes the original loop.
        let n = match span.n {
            TripN::K(k) => iconst_masked(&mut pos, ity, k),
            TripN::V(v) => gval(&info, &gp, &body, &mut pos, v),
        };
        let ev = gval(&info, &gp, &body, &mut pos, info.iv);
        let (sum, of) = pos.ins().uadd_overflow(ev, n);
        flags.push(of);
        let base = gval(&info, &gp, &body, &mut pos, span.base);
        let bty = pos.func.dfg.value_type(base);
        let pn = match span.n {
            TripN::K(k) => iconst_masked(&mut pos, bty, k),
            TripN::V(_) => n,
        };
        let prod = if span.stride == 1 {
            pn
        } else {
            let s = iconst_masked(&mut pos, bty, span.stride);
            let (p, pof) = pos.ins().umul_overflow(pn, s);
            flags.push(pof);
            p
        };
        let (_end, eof) = pos.ins().uadd_overflow(base, prod);
        flags.push(eof);
        sum
    } else {
        gval(&info, &gp, &body, &mut pos, info.bound)
    };
    // Trip-count terms are only needed by affine checks. `t` is the last
    // counter value, in the index type; the wide path zextends it. `t_k`
    // is `t` when `bound`/`iv0` are entry constants — an `m*t` extremal
    // then folds to a literal and the `hi + s` combine needs no runtime
    // overflow flag (`s + C < len` ⇔ `s < len.saturating_sub(C)`).
    let need_affine = checks.iter().any(|c| c.bsub.is_none());
    let (t, t_k) = if need_affine {
        let iv0v = gval(&info, &gp, &body, &mut pos, info.iv);
        let d = pos.ins().isub(boundv, iv0v);
        let t = match info.adj.cmp(&0) {
            core::cmp::Ordering::Equal => d,
            core::cmp::Ordering::Greater => {
                let k = pos.ins().iconst(ity, info.adj);
                pos.ins().isub(d, k)
            }
            core::cmp::Ordering::Less => {
                let k = pos.ins().iconst(ity, -info.adj);
                pos.ins().iadd(d, k)
            }
        };
        let tk = match (iconst(pos.func, boundv), iconst(pos.func, iv0v)) {
            (Some(b), Some(i)) => Some((b.wrapping_sub(i).wrapping_sub(info.adj)) as u64 & umax),
            _ => None,
        };
        (Some(t), tk)
    } else {
        (None, None)
    };

    // `x < len.saturating_sub(k)` for each `x + k < len` check: `len > k`
    // makes it `len - k`, `len <= k` makes the check fail unconditionally
    // just like `!of && x + k < len` (the sum can then only be < len by
    // wrapping). Emitted once at the outermost enclosing loop's preheader
    // when `len` dominates it — the alternative is a fresh usub+select in
    // the guard per inner-loop entry (matmul's k-loop head).
    let lim_pre = {
        let mut outer = None;
        let mut cur = la.loop_parent(lp);
        while let Some(p) = cur {
            outer = Some(p);
            cur = la.loop_parent(p);
        }
        outer.and_then(|o| {
            let oh = la.loop_header(o);
            edges_to(pos.func, cfg, oh)
                .iter()
                .map(|e| pos.func.layout.inst_block(e.inst).unwrap())
                .find(|&b| !la.is_in_loop(b, o))
        })
    };
    let mut lims: FxHashMap<(Value, u64), Value> = FxHashMap::default();
    let mut lim_of = |func: &mut Function, lenv: Value, k: u64| -> Value {
        *lims.entry((lenv, k)).or_insert_with(|| {
            let term = lim_pre
                .filter(|&pre| {
                    def_block(func, lenv).is_some_and(|lb| dt.try_dominates(lb, pre, &func.layout))
                })
                .and_then(|pre| func.layout.last_inst(pre));
            let mut at = match term {
                Some(t) => FuncCursor::new(func).at_inst(t),
                None => FuncCursor::new(func).at_bottom(g),
            };
            // `umax(len, k) - k` — saturating-sub without the select's
            // flag result to keep live across the inner loop.
            let kk = iconst_masked(&mut at, ity, k as i64);
            let hi = at.ins().umax(lenv, kk);
            at.ins().isub(hi, kk)
        })
    };

    // Wide values are only needed when some check can't go narrow.
    let any_wide = checks.iter().any(|c| !narrowable(pos.func, c));
    let (bw, tw, zero) = if any_wide {
        (
            Some(zext(&mut pos, boundv)),
            t.map(|t| zext(&mut pos, t)),
            Some(iconst_masked(&mut pos, wty, 0)),
        )
    } else {
        (None, None, None)
    };
    let mut ok: Option<Value> = None;
    for c in &checks {
        let lenv = if c.lenk.is_some() {
            iconst_masked(&mut pos, ity, 0)
        } else {
            gval(&info, &gp, &body, &mut pos, c.len)
        };
        let cc = if c.le {
            IntCC::UnsignedLessThanOrEqual
        } else {
            IntCC::UnsignedLessThan
        };
        if let Some(k) = c.bsub {
            // `iv + k < len` is implied by `B - adj + k < len`; `wty`
            // keeps the bound arithmetic wrap-free.
            let d = info.adj.wrapping_sub(k);
            let g = if narrowable(pos.func, c) {
                if let Some(bk) = iconst(pos.func, boundv) {
                    // Constant bound: the adjust is a fold — the compare
                    // alone remains (no overflow machinery to emit).
                    let kb = bk as u64 & umax;
                    let dd = d.unsigned_abs() & umax;
                    let (bhv, ovf) = if d >= 0 {
                        (kb.wrapping_sub(dd) & umax, kb < dd)
                    } else {
                        (kb.wrapping_add(dd) & umax, dd > umax - kb)
                    };
                    if ovf {
                        flags.push(pos.ins().iconst(types::I8, 1));
                    }
                    let bh = iconst_masked(&mut pos, ity, bhv as i64);
                    pos.ins().icmp(cc, bh, lenv)
                } else {
                    let (bh, of) = if d >= 0 {
                        let ka = iconst_masked(&mut pos, ity, d);
                        pos.ins().usub_overflow(boundv, ka)
                    } else {
                        let ka = iconst_masked(&mut pos, ity, d.wrapping_neg());
                        pos.ins().uadd_overflow(boundv, ka)
                    };
                    flags.push(of);
                    pos.ins().icmp(cc, bh, lenv)
                }
            } else {
                let ka = iconst_masked(&mut pos, wty, d);
                let bh = pos.ins().isub(bw.unwrap(), ka);
                let lenw = zext(&mut pos, lenv);
                pos.ins().icmp(cc, bh, lenw)
            };
            ok = Some(match ok {
                None => g,
                Some(o) => pos.ins().band(o, g),
            });
            continue;
        }
        if narrowable(pos.func, c) {
            let t = t.unwrap();
            // `m*t` as a machine constant: `s + C < len` then needs no
            // overflow flag — it's `s < len.saturating_sub(C)` — and the
            // multiply drops out entirely.
            let hi_k = t_k.and_then(|tk| match c.aff.m {
                Lin::K(m) => (m as u64).checked_mul(tk),
                _ => None,
            });
            let mut hi = match c.aff.m {
                Lin::K(0) => iconst_masked(&mut pos, ity, 0),
                Lin::K(_) if hi_k.is_some() => iconst_masked(&mut pos, ity, hi_k.unwrap() as i64),
                Lin::K(1) => t,
                Lin::K(k) => {
                    let kv = iconst_masked(&mut pos, ity, k);
                    let (r, of) = pos.ins().umul_overflow(t, kv);
                    flags.push(of);
                    r
                }
                Lin::V(v) => {
                    let v = gval(&info, &gp, &body, &mut pos, v);
                    let (r, of) = pos.ins().umul_overflow(v, t);
                    flags.push(of);
                    r
                }
                Lin::P(i) => {
                    let (r, of) = pos.ins().umul_overflow(gp[i], t);
                    flags.push(of);
                    r
                }
                Lin::N(_) => unreachable!("narrowable excludes N terms"),
            };
            let mut sum_b: Option<Value> = None;
            for tm in &c.aff.b {
                let term = match tm.v {
                    Lin::K(kv) => {
                        let p = kv.checked_mul(tm.k).unwrap_or(0);
                        if p == 0 {
                            continue;
                        }
                        iconst_masked(&mut pos, ity, p)
                    }
                    Lin::V(v) => {
                        let v = gval(&info, &gp, &body, &mut pos, v);
                        if tm.k == 0 {
                            continue;
                        }
                        if tm.k == 1 {
                            v
                        } else {
                            let k = iconst_masked(&mut pos, ity, tm.k);
                            let (r, of) = pos.ins().umul_overflow(v, k);
                            flags.push(of);
                            r
                        }
                    }
                    Lin::P(i) => {
                        if tm.k == 0 {
                            continue;
                        }
                        if tm.k == 1 {
                            gp[i]
                        } else {
                            let k = iconst_masked(&mut pos, ity, tm.k);
                            let (r, of) = pos.ins().umul_overflow(gp[i], k);
                            flags.push(of);
                            r
                        }
                    }
                    Lin::N(_) => unreachable!("narrowable excludes N terms"),
                };
                sum_b = Some(match sum_b {
                    None => term,
                    Some(s) => {
                        let (r, of) = pos.ins().uadd_overflow(s, term);
                        flags.push(of);
                        r
                    }
                });
            }
            let g = match (sum_b, hi_k) {
                // `s + 0 <cmp> len` — the add is identity, no flag.
                (Some(s), Some(0)) => pos.ins().icmp(cc, s, lenv),
                // `s + C < len` ⇔ `s < len.saturating_sub(C)`; `ule` folds
                // into the limit: `s + C <= len` ⇔ `s < len - (C - 1)`.
                (Some(s), Some(ck)) => {
                    let lim = lim_of(&mut pos.func, lenv, ck - u64::from(c.le));
                    pos.ins().icmp(IntCC::UnsignedLessThan, s, lim)
                }
                _ => {
                    if let Some(s) = sum_b {
                        let (r, of) = pos.ins().uadd_overflow(hi, s);
                        flags.push(of);
                        hi = r;
                    }
                    pos.ins().icmp(cc, hi, lenv)
                }
            };
            ok = Some(match ok {
                None => g,
                Some(o) => pos.ins().band(o, g),
            });
            continue;
        }
        let tw = tw.unwrap();
        let zero = zero.unwrap();
        let dec = match c.aff.m {
            // idx(i) = m*i + sum_b over true ints. m < 0 (K<0 or N) makes the
            // sequence decrease: the max is the entry value sum_b and the min
            // is the last-iteration hi. Otherwise the max is hi and the min
            // is sum_b.
            Lin::K(k) => k < 0,
            Lin::N(_) => true,
            Lin::V(_) | Lin::P(_) => false,
        };
        let m = match c.aff.m {
            Lin::K(k) => iconst_masked(&mut pos, wty, k),
            Lin::V(v) | Lin::N(v) => {
                let v = gval(&info, &gp, &body, &mut pos, v);
                let v = zext(&mut pos, v);
                if let Lin::N(_) = c.aff.m {
                    pos.ins().ineg(v)
                } else {
                    v
                }
            }
            Lin::P(i) => zext(&mut pos, gp[i]),
        };
        let mut hi = pos.ins().imul(m, tw);
        let mut sum_b = zero;
        for tm in &c.aff.b {
            let v = match tm.v {
                Lin::K(k) => iconst_masked(&mut pos, wty, k),
                Lin::V(v) | Lin::N(v) => {
                    let v = gval(&info, &gp, &body, &mut pos, v);
                    let v = zext(&mut pos, v);
                    if let Lin::N(_) = tm.v {
                        pos.ins().ineg(v)
                    } else {
                        v
                    }
                }
                Lin::P(i) => zext(&mut pos, gp[i]),
            };
            let term = if tm.k == 1 {
                v
            } else {
                let k = iconst_masked(&mut pos, wty, tm.k);
                pos.ins().imul(v, k)
            };
            sum_b = pos.ins().iadd(sum_b, term);
        }
        hi = pos.ins().iadd(hi, sum_b);
        let lenw = match c.lenk {
            Some(k) if k <= i64::MAX as u64 => iconst_masked(&mut pos, wty, k as i64),
            Some(k) => {
                let lo = pos.ins().iconst(types::I64, k as i64);
                pos.ins().uextend(wty, lo)
            }
            None => zext(&mut pos, lenv),
        };
        let (minv, maxv) = if dec { (hi, sum_b) } else { (sum_b, hi) };
        // The max over the trip range must be < len; the min must be >= 0
        // (a dip below 0 wraps to a huge machine value that would panic).
        // Skip the min test when no term can go negative — the common
        // `i < len` guard stays a single compare.
        let may_neg = dec
            || c.aff.b.iter().any(|t| match t.v {
                Lin::V(_) | Lin::P(_) => t.k < 0,
                Lin::N(_) => t.k > 0,
                Lin::K(kv) => kv.checked_mul(t.k).is_none_or(|p| p < 0),
            });
        let g1 = pos.ins().icmp(cc, maxv, lenw);
        let g = if may_neg {
            let g2 = pos.ins().icmp(IntCC::SignedGreaterThanOrEqual, minv, zero);
            pos.ins().band(g1, g2)
        } else {
            g1
        };
        ok = Some(match ok {
            None => g,
            Some(o) => pos.ins().band(o, g),
        });
    }
    let mut ok = ok.unwrap();
    if !flags.is_empty() {
        let mut b = flags[0];
        for &f in &flags[1..] {
            b = pos.ins().bor(b, f);
        }
        let z8 = pos.ins().iconst(types::I8, 0);
        let nb = pos.ins().icmp(IntCC::Equal, b, z8);
        ok = pos.ins().band(ok, nb);
    }

    // Clone the region blocks in RPO so in-loop defs precede their uses;
    // each check's brif folds to its safe slot in the clone.
    let fold: FxHashMap<Inst, usize> = checks
        .iter()
        .filter(|c| !c.synth)
        .map(|c| (c.inst, c.safe_slot))
        .chain(revsub_folds.iter().copied())
        .collect();
    let (bmap, cvm) = clone_region_vm(func, h, &region, &fold);
    // The fast clone runs only where the guard proved each `uextend`'s
    // operand in range: `uextend(a + ireduce(q))` there is `uextend(a) + q`
    // (the add could not wrap), so the index stays affine in `q` for the
    // later strength reduction instead of being rebuilt every trip.
    for c in checks.iter().filter(|c| c.synth) {
        if let Some(u) = c.ext
            && let Some(&cu) = cvm.get(&u)
        {
            widen_ext(func, h, &body, cu);
        }
    }
    // Redirect every entry edge through the guard, keeping its args.
    retarget_entries(func, &entries, g);
    let gpargs: Vec<BlockArg> = gp.iter().map(|&v| BlockArg::from(v)).collect();
    let mut pos = FuncCursor::new(func).at_bottom(g);
    let hc = bmap[&h];
    pos.ins().brif(ok, hc, &gpargs, h, &gpargs);

    // The folded edges can orphan whole clone subtrees: only the subtree
    // root is predecessor-less at first glance, so a one-shot pred sweep
    // detaches defs its siblings still use (rustc_apfloat's
    // `from_decimal_string` verifier-failed this way —
    // `v is defined by inst which has no block`). Mark what is reachable
    // from the entry; a clone block outside that set dies only when no
    // surviving block still references its defs — the same keep-alive
    // criterion `unswitch_loop`'s sweep uses.
    let cfg2 = ControlFlowGraph::with_function(func);
    let mut live: FxHashSet<Block> = FxHashSet::default();
    if let Some(e) = func.layout.entry_block() {
        let mut stack = vec![e];
        while let Some(b) = stack.pop() {
            if !live.insert(b) {
                continue;
            }
            for s in cfg2.succ_iter(b) {
                stack.push(s);
            }
        }
    }
    let mut dead: FxHashSet<Block> = bmap
        .values()
        .copied()
        .filter(|b| !live.contains(b))
        .collect();
    let uses = crate::uses::Uses::new(func);
    loop {
        let keep: Vec<Block> = dead
            .iter()
            .copied()
            .filter(|d| {
                func.dfg
                    .block_params(*d)
                    .iter()
                    .chain(
                        func.layout
                            .block_insts(*d)
                            .flat_map(|i| func.dfg.inst_results(i)),
                    )
                    .any(|&v| {
                        uses.sites(func.dfg.resolve_aliases(v))
                            .iter()
                            .any(|(b, _)| !dead.contains(b))
                    })
            })
            .collect();
        if keep.is_empty() {
            break;
        }
        for d in keep {
            dead.remove(&d);
        }
    }
    for b in dead {
        func.layout.remove_block_and_insts(b);
    }
    seen.insert(hc);
    1 + apply_revsub_folds(func, &revsub_folds)
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    throw_ret: bool,
) -> usize {
    run_with_opts(
        func,
        an,
        name,
        throw_ret,
        pliron_cfg::env_is("PLIRON_BCHECK_SCEV", "1"),
        skip_revsub_on(),
    )
}

pub fn run_with_scev(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    throw_ret: bool,
    use_scev: bool,
) -> usize {
    run_with_opts(func, an, name, throw_ret, use_scev, skip_revsub_on())
}

fn run_with_opts(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    throw_ret: bool,
    use_scev: bool,
    skip_revsub: bool,
) -> usize {
    let fold_revsub = skip_revsub && fold_revsub_on();
    run_with_opts_fold(func, an, name, throw_ret, use_scev, skip_revsub, fold_revsub)
}

fn run_with_opts_fold(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    name: &str,
    throw_ret: bool,
    use_scev: bool,
    skip_revsub: bool,
    fold_revsub: bool,
) -> usize {
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::bcheck", tracing::Level::DEBUG);
    let mut n = 0;
    // Analyses go stale after each versioning, so recompute per iteration:
    // find the first loop that versions, then rescan.
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    for _ in 0..MAX_VERSIONS {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        let mut did = 0;
        let lps = deepest_first(la);
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::bcheck", "bcheck {name}: {} loops: {:?}",
                    lps.len(),
                    lps.iter().map(|&lp| la.loop_header(lp)).collect::<Vec<_>>()
                )
            };
        }
        for lp in lps.into_iter().take(MAX_LOOPS) {
            let k = run_loop(
                func,
                cfg,
                dt,
                la,
                lp,
                name,
                throw_ret,
                &mut seen,
                use_scev,
                skip_revsub,
                fold_revsub,
            );
            did += k;
            if k > 0 {
                an.invalidate(func);
                break; // cfg/dt/la now stale; rescan
            }
        }
        n += did;
        if did == 0 {
            break;
        }
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::bcheck", "bcheck {name}: versioned")
            };
        }
    }
    n
}

/// Loop unswitching on an invariant `brif`.
///
/// A `brif` inside a loop whose condition is loop-invariant (defined
/// outside the body, or a header param the backedges pass through
/// unchanged) runs the same test every iteration — rustc's inlined
/// `HashMap::get` carries `capacity == 0` like this. Clone the loop so
/// each version sees a constant outcome: the clone's copy of the brif
/// folds to its taken edge, the original's to the fallthrough, and one
/// `brif` in a new guard block picks between them. Only a brif that
/// dominates every backedge is worth a whole-loop clone — anything
/// shallower may not run each iteration.
const MAX_UNSWITCH_BODY: usize = 320;

fn unswitch_loop(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    name: &str,
    seen: &mut FxHashSet<Block>,
) -> usize {
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::unswitch", tracing::Level::DEBUG);
    let h = la.loop_header(lp);
    if !seen.insert(h) {
        return 0;
    }
    macro_rules! bail {
        ($why:expr) => {{
            if debug {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::unswitch", "unswitch {name} block{}: {}", h.as_u32(), $why) };
            }
            return 0;
        }};
    }
    if !dt.is_reachable(h) {
        bail!("unreachable");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    let n_insts: usize = body
        .iter()
        .map(|&b| func.layout.block_insts(b).count())
        .sum();
    if n_insts > MAX_UNSWITCH_BODY {
        bail!("too big");
    }
    let edges = edges_to(func, cfg, h);
    let mut entries: Vec<Edge> = Vec::new();
    let mut backs: Vec<Edge> = Vec::new();
    for e in edges {
        let pb = func.layout.inst_block(e.inst).unwrap();
        if body.contains(&pb) {
            backs.push(e);
        } else {
            entries.push(e);
        }
    }
    if backs.is_empty() || entries.is_empty() {
        bail!("no entry/back edge");
    }
    let params = func.dfg.block_params(h).to_vec();
    // Keep `unswitch_loop` on the legacy region builder: `tight=1` changed
    // 14 extra functions in `appbench-ext` via `unswitch_loop`, though even
    // scoped to `run_loop` alone `tight=1` causes +45 `stur` / +29 `ldur`
    // spills in `lz4_flex::block::decompress_safe::decompress` (+496 B,
    // +2.2% instructions on `lz4_roundtrip`). Keep default-off.
    let Some(region) = closed_region_opt(func, cfg, &body, false) else {
        if pliron_cfg::env_is("PLIRON_UNSWITCH_LOOP", "1") {
            let k = unswitch_loop_only(func, cfg, dt, h, &body, &entries, &backs, name, debug, seen);
            if k > 0 {
                return k;
            }
        }
        bail!("region too big");
    };
    // A `brif c` at a body-block end with loop-invariant `c`, dominating
    // every backedge source (guaranteed per-iteration). `c` must also be
    // evaluable in the guard: defined outside the whole clone region (a
    // def in an enclosed non-body block is still inside the loop's
    // reach) or a header param the backedges pass through unchanged.
    let invc = |func: &Function, v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        if iconst(func, v).is_some() {
            return false; // an iconst brif is jumpthread's fold, not ours
        }
        match def_block(func, v) {
            Some(b) if b == h => {
                if let cranelift_codegen::ir::ValueDef::Param(_, n) = func.dfg.value_def(v) {
                    backs
                        .iter()
                        .all(|e| edge_arg(func, e, n).is_some_and(|a| a == v))
                } else {
                    false
                }
            }
            Some(b) => !region.contains(&b),
            None => true,
        }
    };
    let mut cond: Option<Value> = None;
    'blk: for b in func.layout.blocks().filter(|b| body.contains(b)) {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        if !backs
            .iter()
            .all(|e| dt.block_dominates(b, func.layout.inst_block(e.inst).unwrap()))
        {
            continue;
        }
        let InstructionData::Brif { arg, .. } = func.dfg.insts[t] else {
            continue;
        };
        if invc(func, arg) {
            cond = Some(func.dfg.resolve_aliases(arg));
            break 'blk;
        }
    }
    let Some(cond) = cond else {
        bail!("no invariant brif");
    };
    // Fold every brif on the same condition in the region, not just the
    // candidate — duplicated checks are common after inlining.
    let mut fold: FxHashMap<Inst, usize> = FxHashMap::default();
    for &b in &region {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        if let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
            && func.dfg.resolve_aliases(arg) == cond
        {
            fold.insert(t, 0);
        }
    }
    // `cond` usable in the guard block: a header param becomes its entry
    // value (g's param at the same index).
    let g = func.dfg.make_block();
    let pb = func.layout.inst_block(entries[0].inst).unwrap();
    func.layout.insert_block_after(g, pb);
    let gtys: Vec<Type> = params.iter().map(|&p| func.dfg.value_type(p)).collect();
    let gp: Vec<Value> = gtys
        .iter()
        .map(|&t| func.dfg.append_block_param(g, t))
        .collect();
    let gcond = match def_block(func, cond) {
        Some(b) if b == h => {
            if let cranelift_codegen::ir::ValueDef::Param(_, n) = func.dfg.value_def(cond) {
                gp[n]
            } else {
                cond
            }
        }
        _ => cond,
    };
    // Clone with every matched brif folded to slot 0 (cond true); the
    // original folds them to slot 1.
    let bmap = clone_region(func, h, &region, &fold);
    for &b in &region {
        let Some(t) = func.layout.last_inst(b) else {
            continue;
        };
        if !fold.contains_key(&t) {
            continue;
        }
        let bc = func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[1];
        let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let d = bc.block(&func.dfg.value_lists);
        func.layout.remove_inst(t);
        let mut pos = FuncCursor::new(func).at_bottom(b);
        pos.ins().jump(d, &args);
    }
    retarget_entries(func, &entries, g);
    let gpargs: Vec<BlockArg> = gp.iter().map(|&v| BlockArg::from(v)).collect();
    let mut pos = FuncCursor::new(func).at_bottom(g);
    let hc = bmap[&h];
    pos.ins().brif(gcond, hc, &gpargs, h, &gpargs);
    // Drop region blocks (either side) the folds made unreachable. A
    // no-preds sweep isn't enough: a dead fragment can be a self-
    // referencing cycle (each member keeping a pred from a sibling)
    // while sharing defs with live blocks — mark what's still reachable
    // from the entry and remove the rest.
    let cfg2 = ControlFlowGraph::with_function(func);
    let mut live: FxHashSet<Block> = FxHashSet::default();
    if let Some(e) = func.layout.entry_block() {
        let mut stack = vec![e];
        while let Some(b) = stack.pop() {
            if !live.insert(b) {
                continue;
            }
            for s in cfg2.succ_iter(b) {
                stack.push(s);
            }
        }
    }
    let mut dead: FxHashSet<Block> = func.layout.blocks().filter(|b| !live.contains(b)).collect();
    // Sweep everything unreachable from the entry, not just region
    // blocks and clones: a pre-existing unreachable block (e.g. a cold
    // try_call landing pad) can branch to or use values defined in a
    // fold-orphaned region block, so removing only the region leaves a
    // dangling BlockCall (`rustc_borrowck` `kill_all`: `invalid block
    // reference`). Keep anything a surviving block still references —
    // belt-and-braces in case cfg misses an edge type.
    let uses = crate::uses::Uses::new(func);
    if debug {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unswitch", "unswitch {name}: dead candidates: {dead:?}")
        };
    }
    loop {
        let keep: Vec<Block> = dead
            .iter()
            .copied()
            .filter(|d| {
                cfg2.pred_iter(*d).any(|p| !dead.contains(&p.block))
                    || func
                        .dfg
                        .block_params(*d)
                        .iter()
                        .chain(
                            func.layout
                                .block_insts(*d)
                                .flat_map(|i| func.dfg.inst_results(i)),
                        )
                        .any(|&v| {
                            uses.sites(func.dfg.resolve_aliases(v))
                                .iter()
                                .any(|(b, _)| !dead.contains(b))
                        })
            })
            .collect();
        if keep.is_empty() {
            break;
        }
        for d in keep {
            dead.remove(&d);
        }
    }
    if debug {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unswitch", "unswitch {name}: dead after fold: {dead:?}")
        };
    }
    for b in dead {
        func.layout.remove_block_and_insts(b);
    }
    seen.insert(hc);
    if debug {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unswitch", "unswitch {name}: block{} unswitched", h.as_u32())
        };
    }
    1
}

/// Remove blocks unreachable from the entry, keeping any a surviving
/// block still references (see `unswitch_loop`'s sweep).
pub(crate) fn sweep_unreachable(func: &mut Function) {
    let cfg2 = ControlFlowGraph::with_function(func);
    let mut live: FxHashSet<Block> = FxHashSet::default();
    if let Some(e) = func.layout.entry_block() {
        let mut stack = vec![e];
        while let Some(b) = stack.pop() {
            if !live.insert(b) {
                continue;
            }
            for s in cfg2.succ_iter(b) {
                stack.push(s);
            }
        }
    }
    let mut dead: FxHashSet<Block> = func.layout.blocks().filter(|b| !live.contains(b)).collect();
    let uses = crate::uses::Uses::new(func);
    loop {
        let keep: Vec<Block> = dead
            .iter()
            .copied()
            .filter(|d| {
                cfg2.pred_iter(*d).any(|p| !dead.contains(&p.block))
                    || func
                        .dfg
                        .block_params(*d)
                        .iter()
                        .chain(func.layout.block_insts(*d).flat_map(|i| func.dfg.inst_results(i)))
                        .any(|&v| {
                            uses.sites(func.dfg.resolve_aliases(v))
                                .iter()
                                .any(|(b, _)| !dead.contains(b))
                        })
            })
            .collect();
        if keep.is_empty() {
            break;
        }
        for d in keep {
            dead.remove(&d);
        }
    }
    for b in dead {
        func.layout.remove_block_and_insts(b);
    }
}

/// `PLIRON_UNSWITCH_LOOP=1`: unswitch by cloning only the loop body when
/// its closed region is too big, repairing SSA for values the loop
/// defines and later code uses (docs/loop-unswitch-pressure.md section 3).
/// regex's `exec_byte` re-tests the invariant `b == EOF` per `Bytes`
/// state in a loop followed by the rest of `next_state`.
// r[impl clif.unswitch.loop]
#[allow(clippy::too_many_arguments)]
fn unswitch_loop_only(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    body: &FxHashSet<Block>,
    entries: &[Edge],
    backs: &[Edge],
    name: &str,
    debug: bool,
    seen: &mut FxHashSet<Block>,
) -> usize {
    const MAX_ESCAPING: usize = 16;
    const MAX_OUT_USES: usize = 64;
    macro_rules! bail {
        ($why:expr) => {{
            if debug {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::unswitch", "unswitch-loop {name} block{}: {}", h.as_u32(), $why)
                };
            }
            return 0;
        }};
    }
    let invc = |func: &Function, v: Value| -> bool {
        let v = func.dfg.resolve_aliases(v);
        if iconst(func, v).is_some() {
            return false;
        }
        match def_block(func, v) {
            Some(b) if b == h => {
                if let cranelift_codegen::ir::ValueDef::Param(_, n) = func.dfg.value_def(v) {
                    backs.iter().all(|e| edge_arg(func, e, n).is_some_and(|a| a == v))
                } else {
                    false
                }
            }
            Some(b) => !body.contains(&b),
            None => true,
        }
    };
    // Candidate: per-iteration first, else any invariant brif in the body.
    let mut cond: Option<Value> = None;
    for pass in 0..2 {
        for b in func.layout.blocks().filter(|b| body.contains(b)) {
            let Some(t) = func.layout.last_inst(b) else { continue };
            if pass == 0
                && !backs
                    .iter()
                    .all(|e| dt.block_dominates(b, func.layout.inst_block(e.inst).unwrap()))
            {
                continue;
            }
            if let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
                && invc(func, arg)
            {
                cond = Some(func.dfg.resolve_aliases(arg));
                break;
            }
        }
        if cond.is_some() {
            break;
        }
    }
    let Some(cond) = cond else {
        bail!("no invariant brif");
    };
    // Exits must be plain branches (their targets may gain params).
    for &b in body {
        let Some(t) = func.layout.last_inst(b) else { continue };
        let leaves = func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .any(|bc| !body.contains(&bc.block(&func.dfg.value_lists)));
        // Jump-table entries are BlockCalls like any other (the clone gets
        // its own tables); exception edges can't take extra args.
        if leaves
            && !matches!(
                func.dfg.insts[t],
                InstructionData::Jump { .. } | InstructionData::Brif { .. } | InstructionData::BranchTable { .. }
            )
        {
            bail!("exit through an exception table");
        }
    }
    // Values defined in the body and used outside it.
    let uses = crate::uses::Uses::new(func);
    let mut escaping: Vec<(Value, Vec<(Block, Inst)>)> = Vec::new();
    let mut nuses = 0usize;
    for &b in body {
        let defs: Vec<Value> = func
            .dfg
            .block_params(b)
            .iter()
            .copied()
            .chain(func.layout.block_insts(b).flat_map(|i| func.dfg.inst_results(i).to_vec()))
            .collect();
        for v in defs {
            let out: Vec<(Block, Inst)> =
                uses.sites(v).iter().copied().filter(|(u, _)| !body.contains(u)).collect();
            if !out.is_empty() {
                nuses += out.len();
                escaping.push((v, out));
            }
        }
    }
    if escaping.len() > MAX_ESCAPING || nuses > MAX_OUT_USES {
        bail!("too many escaping values");
    }
    // Blocks between the exits and the uses: backward from each use block,
    // stopping at body predecessors. Every one must be entered by plain
    // branches (it may gain a param).
    // Per escaping value: its def block, and the blocks between the exits
    // and its uses -- backward from each use block, inside the region the
    // def dominates (a use is dominated by its def, so no path from outside
    // that region reaches it), stopping at body predecessors. Every such
    // block, and every pred of one, must be a plain branch (it may gain a
    // param), and only integer values are repaired (an irrelevant edge
    // carries a zero constant).
    let mut regions: Vec<(Block, FxHashSet<Block>)> = Vec::new();
    for (v, sites) in &escaping {
        let ty = func.dfg.value_type(*v);
        if !ty.is_int() || ty.bits() > 64 {
            bail!("non-integer escaping value");
        }
        let Some(dv) = def_block(func, *v) else {
            bail!("escaping value without a block");
        };
        let mut between: FxHashSet<Block> = FxHashSet::default();
        let mut stack: Vec<Block> = sites.iter().map(|&(u, _)| u).collect();
        while let Some(b) = stack.pop() {
            if body.contains(&b) || !between.insert(b) {
                continue;
            }
            if between.len() > 512 {
                bail!("repair region too big");
            }
            for p in cfg.pred_iter(b) {
                if !matches!(
                    func.dfg.insts[p.inst],
                    InstructionData::Jump { .. } | InstructionData::Brif { .. } | InstructionData::BranchTable { .. }
                ) {
                    bail!("repair block entered by an exception edge");
                }
                if !body.contains(&p.block) && dt.block_dominates(dv, p.block) {
                    stack.push(p.block);
                }
            }
        }
        regions.push((dv, between));
    }
    // Clone; fold the candidate (and every brif on it) to true in the
    // clone, false in the original.
    let mut fold: FxHashMap<Inst, usize> = FxHashMap::default();
    for &b in body {
        let Some(t) = func.layout.last_inst(b) else { continue };
        if let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
            && func.dfg.resolve_aliases(arg) == cond
        {
            fold.insert(t, 0);
        }
    }
    let params = func.dfg.block_params(h).to_vec();
    let g = func.dfg.make_block();
    let pb = func.layout.inst_block(entries[0].inst).unwrap();
    func.layout.insert_block_after(g, pb);
    let gp: Vec<Value> = params
        .iter()
        .map(|&p| {
            let t = func.dfg.value_type(p);
            func.dfg.append_block_param(g, t)
        })
        .collect();
    let gcond = match func.dfg.value_def(cond) {
        cranelift_codegen::ir::ValueDef::Param(b, n) if b == h => gp[n],
        _ => cond,
    };
    let (bmap, vmap) = clone_region_vm(func, h, body, &fold);
    let cbody: FxHashSet<Block> = bmap.values().copied().collect();
    for &b in body {
        let Some(t) = func.layout.last_inst(b) else { continue };
        if !fold.contains_key(&t) {
            continue;
        }
        let bc = func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)[1];
        let args: Vec<BlockArg> = bc.args(&func.dfg.value_lists).collect();
        let d = bc.block(&func.dfg.value_lists);
        func.layout.remove_inst(t);
        let mut pos = FuncCursor::new(func).at_bottom(b);
        pos.ins().jump(d, &args);
    }
    retarget_entries(func, entries, g);
    let gpargs: Vec<BlockArg> = gp.iter().map(|&v| BlockArg::from(v)).collect();
    let hc = bmap[&h];
    seen.insert(hc);
    let mut pos = FuncCursor::new(func).at_bottom(g);
    pos.ins().brif(gcond, hc, &gpargs, h, &gpargs);
    // SSA repair (Braun et al. over the complete CFG): a `between` block
    // with one predecessor reads through it; with several it gets a param,
    // fed `v` from the original body, `v'` from the clone, else the
    // predecessor's value.
    let cfg2 = ControlFlowGraph::with_function(func);
    let orig_of: FxHashMap<Block, Block> = bmap.iter().map(|(&o, &c)| (c, o)).collect();
    let entry = func.layout.entry_block().unwrap();
    let mut zeros: FxHashMap<Type, Value> = FxHashMap::default();
    for ((v, sites), (dv, between)) in escaping.iter().zip(&regions) {
        let (v, dv) = (*v, *dv);
        let vc = vmap.get(&v).copied().unwrap_or(v);
        let ty = func.dfg.value_type(v);
        let zero = *zeros.entry(ty).or_insert_with(|| {
            let mut pos = FuncCursor::new(func).at_first_insertion_point(entry);
            pos.ins().iconst(ty, 0)
        });
        let mut val: FxHashMap<Block, Value> = FxHashMap::default();
        // Params first, so cycles resolve.
        let multi: Vec<Block> = between
            .iter()
            .copied()
            .filter(|&b| cfg2.pred_iter(b).count() > 1)
            .collect();
        for &b in &multi {
            let p = func.dfg.append_block_param(b, ty);
            val.insert(b, p);
        }
        // What an edge from `p` carries: `v` from an original body block the
        // def dominates, `v'` from its clone, the value of a `between` block,
        // and otherwise a zero no use can observe (the edge starts outside
        // the def's dominance region, so no path from it reaches a use).
        let end = |val: &FxHashMap<Block, Value>, p: Block| -> Option<Value> {
            if body.contains(&p) {
                Some(if dt.block_dominates(dv, p) { v } else { zero })
            } else if let Some(&o) = orig_of.get(&p) {
                Some(if dt.block_dominates(dv, o) { vc } else { zero })
            } else if between.contains(&p) {
                val.get(&p).copied()
            } else {
                Some(zero)
            }
        };
        for _ in 0..between.len() + 1 {
            let mut progress = false;
            for &b in between {
                if val.contains_key(&b) {
                    continue;
                }
                if let Some(p) = cfg2.pred_iter(b).next()
                    && let Some(x) = end(&val, p.block)
                {
                    val.insert(b, x);
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        for &b in &multi {
            for p in cfg2.pred_iter(b) {
                let a = end(&val, p.block).unwrap_or(zero);
                let dfg = &mut func.dfg;
                for bc in dfg.insts[p.inst].branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables) {
                    if bc.block(&dfg.value_lists) == b {
                        bc.append_argument(a, &mut dfg.value_lists);
                    }
                }
            }
        }
        for &(u, i) in sites {
            let Some(&nv) = val.get(&u) else { continue };
            let names: Vec<Value> =
                func.dfg.inst_values(i).filter(|&x| func.dfg.resolve_aliases(x) == v).collect();
            func.dfg.map_inst_values(i, |x| if names.contains(&x) { nv } else { x });
        }
    }
    sweep_unreachable(func);
    if debug {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::unswitch", "unswitch-loop {name}: block{} unswitched ({} escaping)", h.as_u32(), escaping.len())
        };
    }
    1
}

/// `PLIRON_UNSWITCH=0` disables invariant-brif loop unswitching.
pub fn unswitch(func: &mut Function, an: &mut crate::pipeline::Analysis, name: &str) -> usize {
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::unswitch", tracing::Level::DEBUG);
    let mut n = 0;
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    for _ in 0..MAX_VERSIONS {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        let mut did = 0;
        for lp in la.loops().take(MAX_LOOPS) {
            let k = unswitch_loop(func, cfg, dt, la, lp, name, &mut seen);
            did += k;
            if k > 0 {
                an.invalidate(func);
                break; // cfg/dt/la now stale; rescan
            }
        }
        n += did;
        if did == 0 {
            break;
        }
        if debug {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::unswitch", "unswitch {name}: versioned")
            };
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName};
    use cranelift_codegen::isa::CallConv;

    fn verify_ok(func: &Function) {
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(func, &flags) {
            panic!("verify failed: {e}\n{func}");
        }
    }

    /// Smoke test: unswitch a loop with an unreachable chain referencing
    /// the fold-orphaned fragment. The real regression lives in
    /// `filetests/unswitch_unreachable_refs.clif` — reproducing the
    /// exact `kill_all` shape needs nested-loop `is_in_loop` tagging the
    /// referencer escapes, which a small synthetic can't produce.
    #[test]
    fn unswitch_keeps_dead_target_of_unreachable_edge() {
        let mut sig = Signature::new(CallConv::Fast);
        sig.returns.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

        let entry = func.dfg.make_block();
        let u1 = func.dfg.make_block();
        let u2 = func.dfg.make_block();
        let h = func.dfg.make_block();
        let m = func.dfg.make_block();
        let t = func.dfg.make_block();
        let latch = func.dfg.make_block();
        let leak = func.dfg.make_block();
        for b in [entry, u1, u2, h, m, t, latch, leak] {
            func.layout.append_block(b);
        }

        let (cond, v0);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(entry);
            let c1 = pos.ins().iconst(types::I64, 1);
            let c2 = pos.ins().iconst(types::I64, 2);
            cond = pos.ins().icmp(IntCC::NotEqual, c1, c2);
            v0 = pos.ins().iconst(types::I64, 7);
            pos.ins().jump(h, &[BlockArg::from(v0)]);
        }
        let p = func.dfg.append_block_param(h, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(h);
            pos.ins().jump(m, &[BlockArg::from(p)]);
        }
        let pm = func.dfg.append_block_param(m, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(m);
            pos.ins().brif(cond, t, &[], latch, &[BlockArg::from(pm)]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(t);
            pos.ins().jump(leak, &[]);
        }
        let p2 = func.dfg.append_block_param(latch, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(latch);
            pos.ins().jump(h, &[BlockArg::from(p2)]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(leak);
            pos.ins().return_(&[v0]);
        }
        // Unreachable chain into `t`: u1 keeps u2's preds outside the
        // region, and the fold orphans `t` — u2's BlockCall to it must
        // not dangle.
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(u1);
            pos.ins().jump(u2, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(u2);
            pos.ins().jump(t, &[]);
        }

        let mut an = crate::pipeline::Analysis::default();
        let n = unswitch(&mut func, &mut an, "t");
        eprintln!("after unswitch:\n{func}");
        assert!(n >= 1, "unswitch did not fire");
        verify_ok(&func);
    }

    /// Build a `slice::reverse`-style loop checking `idx < n` where `idx` is
    /// constructed according to `shape`:
    /// - `0`: `(n - 1) - i` (`< n`), header `i < n`
    /// - `1`: `(n - i) - 1` (`< n`, `isub`), header `i < n`
    /// - `2`: `(n - i) + (-1)` (`< n`, `iadd`), header `i < n`
    /// - `3`: `n - i` (`<= n`), header `i < n`
    /// - `4`: `(n - 2) - i` (`< n`, NOT a tautology when `n == 1, i == 0`)
    /// - `5`: `(n - 1) - i` (`< n`), latch-only `i + 1 < n` (NOT a tautology when `n == 0`)
    fn make_revsub_fn(shape: u8) -> Function {
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

        let entry = func.dfg.make_block();
        let h = func.dfg.make_block();
        let body = func.dfg.make_block();
        let cont = func.dfg.make_block();
        let panic_blk = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h, body, cont, panic_blk, exit] {
            func.layout.append_block(b);
        }
        func.layout.set_cold(panic_blk);

        let n = func.dfg.append_block_param(entry, types::I64);
        let (zero, one, two, n_minus_1, n_minus_2);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(entry);
            zero = pos.ins().iconst(types::I64, 0);
            one = pos.ins().iconst(types::I64, 1);
            two = pos.ins().iconst(types::I64, 2);
            n_minus_1 = pos.ins().isub(n, one);
            n_minus_2 = pos.ins().isub(n, two);
            pos.ins().jump(h, &[BlockArg::from(zero)]);
        }
        let i = func.dfg.append_block_param(h, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(h);
            if shape == 5 {
                pos.ins().jump(body, &[]);
            } else {
                let cond = pos.ins().icmp(IntCC::UnsignedLessThan, i, n);
                pos.ins().brif(cond, body, &[], exit, &[]);
            }
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(body);
            let (idx, cc) = match shape {
                0 | 5 => (pos.ins().isub(n_minus_1, i), IntCC::UnsignedLessThan),
                1 => {
                    let d = pos.ins().isub(n, i);
                    (pos.ins().isub(d, one), IntCC::UnsignedLessThan)
                }
                2 => {
                    let d = pos.ins().isub(n, i);
                    let neg1 = pos.ins().iconst(types::I64, -1);
                    (pos.ins().iadd(d, neg1), IntCC::UnsignedLessThan)
                }
                3 => (pos.ins().isub(n, i), IntCC::UnsignedLessThanOrEqual),
                4 => (pos.ins().isub(n_minus_2, i), IntCC::UnsignedLessThan),
                _ => unreachable!(),
            };
            let chk = pos.ins().icmp(cc, idx, n);
            pos.ins().brif(chk, cont, &[], panic_blk, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(cont);
            let next = pos.ins().iadd(i, one);
            if shape == 5 {
                let cond = pos.ins().icmp(IntCC::UnsignedLessThan, next, n);
                pos.ins().brif(cond, h, &[BlockArg::from(next)], exit, &[]);
            } else {
                pos.ins().jump(h, &[BlockArg::from(next)]);
            }
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(panic_blk);
            pos.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(exit);
            pos.ins().return_(&[]);
        }
        func
    }

    #[test]
    fn bcheck_skips_revsub_tautology() {
        for shape in [0u8, 1, 2, 3] {
            let mut f_off = make_revsub_fn(shape);
            let mut an_off = crate::pipeline::Analysis::default();
            let k_off = run_with_opts(&mut f_off, &mut an_off, "revsub", false, false, false);
            verify_ok(&f_off);
            assert!(k_off >= 1, "shape {shape}: expected versioning without skip_revsub");

            let mut f_on = make_revsub_fn(shape);
            let mut an_on = crate::pipeline::Analysis::default();
            let k_on = run_with_opts_fold(&mut f_on, &mut an_on, "revsub", false, false, true, false);
            verify_ok(&f_on);
            assert_eq!(k_on, 0, "shape {shape}: revsub tautology should be skipped");
        }
        for shape in [4u8, 5] {
            let mut f_on = make_revsub_fn(shape);
            let mut an_on = crate::pipeline::Analysis::default();
            let k_on = run_with_opts_fold(&mut f_on, &mut an_on, "revsub", false, false, true, false);
            verify_ok(&f_on);
            assert!(k_on >= 1, "shape {shape}: non-tautology must NOT be skipped");
        }
    }

    /// Whether any `brif` still targets a cold block (the panic edge).
    fn has_cold_brif(f: &Function) -> bool {
        f.layout.blocks().any(|b| {
            f.layout.last_inst(b).is_some_and(|t| {
                f.dfg.insts[t].opcode() == Opcode::Brif
                    && f.dfg.insts[t]
                        .branch_destination(&f.dfg.jump_tables, &f.dfg.exception_tables)
                        .iter()
                        .any(|bc| f.layout.is_cold(bc.block(&f.dfg.value_lists)))
            })
        })
    }

    /// `PLIRON_BCHECK_FOLD_REVSUB`: the proven tautologies lose their panic
    /// edge right in `bcheck`; the non-tautologies (shape 4: `n - 2 - i`,
    /// shape 5: a latch-only test) keep it.
    #[test]
    fn bcheck_folds_revsub_tautology() {
        for shape in [0u8, 1, 2, 3] {
            let mut f = make_revsub_fn(shape);
            assert!(has_cold_brif(&f));
            let mut an = crate::pipeline::Analysis::default();
            let k = run_with_opts_fold(&mut f, &mut an, "revsub", false, false, true, true);
            verify_ok(&f);
            assert_eq!(k, 1, "shape {shape}: expected one fold\n{}", f.display());
            assert!(!has_cold_brif(&f), "shape {shape}: check left\n{}", f.display());
        }
        for shape in [4u8, 5] {
            let mut f = make_revsub_fn(shape);
            let mut an = crate::pipeline::Analysis::default();
            run_with_opts_fold(&mut f, &mut an, "revsub", false, false, true, true);
            verify_ok(&f);
            assert!(has_cold_brif(&f), "shape {shape}: non-tautology folded\n{}", f.display());
        }
    }

    #[test]
    fn tight_region_skips_independent_exit_loop() {
        // Sequential loops: h1 -> mid -> h2, where neither mid nor h2 uses
        // any value defined in h1, while h1's trap block does use h1's IV.
        let mut sig = Signature::new(CallConv::Fast);
        sig.params.push(AbiParam::new(types::I64));
        let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
        let entry = func.dfg.make_block();
        let h1 = func.dfg.make_block();
        let b1 = func.dfg.make_block();
        let t1 = func.dfg.make_block();
        let c1 = func.dfg.make_block();
        let mid = func.dfg.make_block();
        let h2 = func.dfg.make_block();
        let b2 = func.dfg.make_block();
        let t2 = func.dfg.make_block();
        let c2 = func.dfg.make_block();
        let exit = func.dfg.make_block();
        for b in [entry, h1, b1, t1, c1, mid, h2, b2, t2, c2, exit] {
            func.layout.append_block(b);
        }
        func.layout.set_cold(t1);
        func.layout.set_cold(t2);
        let n = func.dfg.append_block_param(entry, types::I64);
        let (zero, one, lim);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(entry);
            zero = pos.ins().iconst(types::I64, 0);
            one = pos.ins().iconst(types::I64, 1);
            lim = pos.ins().iconst(types::I64, 16);
            pos.ins().jump(h1, &[BlockArg::from(zero)]);
        }
        let i1 = func.dfg.append_block_param(h1, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(h1);
            let cond = pos.ins().icmp(IntCC::UnsignedLessThan, i1, n);
            pos.ins().brif(cond, b1, &[], mid, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(b1);
            let ok = pos.ins().icmp(IntCC::UnsignedLessThan, i1, lim);
            pos.ins().brif(ok, c1, &[], t1, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(t1);
            // Reference i1 so t1 genuinely uses a region value.
            let _ = pos.ins().iadd(i1, one);
            pos.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(c1);
            let nx = pos.ins().iadd(i1, one);
            pos.ins().jump(h1, &[BlockArg::from(nx)]);
        }
        let off;
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(mid);
            // Mirror `serde_json::error::make_error`'s `block932`: `mid`
            // computes a value from outer-scope vars and passes it into `h2`.
            // Legacy `closed_region` absorbs `mid` (only pred is `h1`), which
            // makes `off` a region value and drags all of `h2` into the clone.
            off = pos.ins().isub(n, one);
            pos.ins().jump(h2, &[BlockArg::from(zero)]);
        }
        let i2 = func.dfg.append_block_param(h2, types::I64);
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(h2);
            let cond = pos.ins().icmp(IntCC::UnsignedLessThan, i2, n);
            pos.ins().brif(cond, b2, &[], exit, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(b2);
            let idx = pos.ins().iadd(i2, off);
            let ok = pos.ins().icmp(IntCC::UnsignedLessThan, idx, lim);
            pos.ins().brif(ok, c2, &[], t2, &[]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(t2);
            let _ = pos.ins().iadd(i2, one);
            pos.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(2));
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(c2);
            let nx = pos.ins().iadd(i2, one);
            pos.ins().jump(h2, &[BlockArg::from(nx)]);
        }
        {
            let mut pos = FuncCursor::new(&mut func).at_bottom(exit);
            pos.ins().return_(&[]);
        }
        let cfg = ControlFlowGraph::with_function(&func);
        let body: FxHashSet<Block> = [h1, b1, c1].into_iter().collect();
        let old = closed_region_opt(&func, &cfg, &body, false).unwrap();
        assert!(old.contains(&h2), "legacy closed_region absorbs sibling loop");
        assert!(old.contains(&t1));
        let tight = closed_region_opt(&func, &cfg, &body, true).unwrap();
        assert!(tight.contains(&t1), "trap block using loop IV must stay in region");
        assert!(!tight.contains(&mid), "independent exit block should stay shared");
        assert!(!tight.contains(&h2), "independent sibling loop must not be cloned");
        verify_ok(&func);
    }
}
