//! Loop idiom recognition on CLIF (LLVM loop-idiom): a counted loop whose
//! only side effect is a store of an invariant value at an address advancing
//! by one element per iteration becomes a `memset`; a loop copying
//! `src[i] -> dst[i]` over provably disjoint roots becomes `memcpy`.
//!
//! `!=`-style exits (`p != end`, `i != n`) only terminate if the induction
//! reaches the bound exactly, so the rewrite is emitted under a runtime
//! guard (order and divisibility); the original loop stays as the fallback.
//! `PLIRON_IDIOM=0` disables it; `PLIRON_IDIOM_DEBUG` logs conversions.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Block, BlockArg, BlockCall, ExtFuncData, ExternalName, FuncRef, Function, Inst,
    InstBuilder, InstructionData, LibCall, MemFlagsData, Opcode, Signature, StackSlot, Type, Value,
    ValueDef, types,
};
use cranelift_codegen::loop_analysis::{Loop, LoopAnalysis};
use crate::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::loadfwd::{self, Root};

const MAX_LOOPS: usize = 16;
const MAX_CONV: usize = 8;

/// Debug macro: return None, logging `why` under PLIRON_IDIOM_DEBUG.
macro_rules! why {
    ($($t:tt)*) => {{
        if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::loopidiom", tracing::Level::DEBUG) {
            if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::loopidiom", "idiom bail: {}", format_args!($($t)*)) };
        }
        return None;
    }};
}

pub fn iconst(func: &Function, v: Value) -> Option<i64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        },
        _ => None,
    }
}

pub fn def_block(func: &Function, v: Value) -> Option<Block> {
    match func.dfg.resolved_value_def(v) {
        ValueDef::Result(i, _) => func.layout.inst_block(i),
        ValueDef::Param(b, _) => Some(b),
        _ => None,
    }
}

/// One destination of `inst`: its index in the destination list and target.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub(crate) inst: Inst,
    pub(crate) slot: usize,
}

pub fn edge_dest(func: &Function, e: Edge) -> Block {
    func.dfg.insts[e.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        [e.slot]
        .block(&func.dfg.value_lists)
}

pub fn edge_args(func: &Function, e: Edge) -> Vec<Value> {
    func.dfg.insts[e.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        [e.slot]
        .args(&func.dfg.value_lists)
        .map(|a| match a {
            BlockArg::Value(v) => Some(func.dfg.resolve_aliases(v)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// `v` as `base + lin` where `lin` is `iv*K`, `iv<<log2K`, or `iv` (K = 1):
/// (base, K). `None` for the bare-param form handled by the caller.
pub fn scaled_addr(func: &Function, iv: Value, addr: Value) -> Option<(Value, i64)> {
    let mut v = func.dfg.resolve_aliases(addr);
    // Tolerate a pointer-width uextend around the sum.
    for _ in 0..2 {
        let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
            break;
        };
        match func.dfg.insts[i] {
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => v = func.dfg.resolve_aliases(arg),
            _ => break,
        }
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args: [a, b],
    } = func.dfg.insts[i]
    else {
        return None;
    };
    for (x, y) in [(a, b), (b, a)] {
        if let Some(k) = scaled(func, iv, y) {
            return Some((func.dfg.resolve_aliases(x), k));
        }
    }
    None
}

/// `v` as `iv*K`: `imul(iv, K)`, `ishl(iv, log2K)`, or bare `iv` (K = 1).
pub fn scaled(func: &Function, iv: Value, v: Value) -> Option<i64> {
    let mut v = func.dfg.resolve_aliases(v);
    for _ in 0..2 {
        let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
            break;
        };
        match func.dfg.insts[i] {
            InstructionData::Unary {
                opcode: Opcode::Uextend,
                arg,
            } => v = func.dfg.resolve_aliases(arg),
            _ => break,
        }
    }
    if v == iv {
        return Some(1);
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Imul,
            args: [a, b],
        } => {
            if func.dfg.resolve_aliases(a) == iv {
                iconst(func, b)
            } else if func.dfg.resolve_aliases(b) == iv {
                iconst(func, a)
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Ishl,
            args: [a, b],
        } if func.dfg.resolve_aliases(a) == iv => {
            iconst(func, b).and_then(|s| (0..64).contains(&s).then(|| 1i64 << s))
        }
        _ => None,
    }
}

pub struct Info {
    pub(crate) h: Block,
    pub(crate) body: FxHashSet<Block>,
    /// The one edge into `h` from outside and its arguments.
    pub(crate) entry: Edge,
    pub(crate) entry_args: Vec<Value>,
    /// All edges out of the loop; `plan` picks the real exit and proves the
    /// rest are dead guards (e.g. rustc's bounds-check panic blocks).
    pub(crate) exits: Vec<Edge>,
    /// In-loop edges back to `h` (latches).
    pub(crate) latches: Vec<Edge>,
}

pub fn gather(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
) -> Option<Info> {
    macro_rules! gwhy {
        ($($t:tt)*) => {{
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::loopidiom", tracing::Level::DEBUG) {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::loopidiom", "gather bail {:?}: {}", lp, format_args!($($t)*)) };
            }
            return None;
        }};
    }
    let h = la.loop_header(lp);
    if !dt.is_reachable(h) {
        gwhy!("unreachable");
    }
    let body: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| la.is_in_loop(b, lp))
        .collect();
    // Innermost only: nested loops confuse the count analysis.
    if body.iter().any(|&b| la.innermost_loop(b) != Some(lp)) {
        gwhy!("not innermost");
    }
    let mut entries: Vec<Edge> = Vec::new();
    let mut latches = Vec::new();
    for p in cfg.pred_iter(h) {
        for (slot, bc) in func.dfg.insts[p.inst]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            if bc.block(&func.dfg.value_lists) != h {
                continue;
            }
            let e = Edge { inst: p.inst, slot };
            if la.is_in_loop(p.block, lp) {
                latches.push(e);
            } else {
                entries.push(e);
            }
        }
    }
    if entries.len() != 1 {
        gwhy!("{} entry edges", entries.len());
    }
    let entry = entries[0];
    if latches.is_empty() {
        gwhy!("no latches");
    }
    let mut exits = Vec::new();
    for &b in &body {
        let t = func.layout.last_inst(b).expect("loop block");
        for (slot, bc) in func.dfg.insts[t]
            .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            .iter()
            .enumerate()
        {
            if !body.contains(&bc.block(&func.dfg.value_lists)) {
                exits.push(Edge { inst: t, slot });
            }
        }
    }
    if exits.is_empty() {
        gwhy!("no exits");
    }
    let entry_args = edge_args(func, entry);
    if entry_args.len() != func.dfg.block_params(h).len() {
        gwhy!("entry args len");
    }
    Some(Info {
        h,
        body,
        entry,
        entry_args,
        exits,
        latches,
    })
}

/// All loops ordered deepest-first (stable within a level). Passes whose
/// `take(MAX_LOOPS)` budget would otherwise be spent on outer loops — which
/// they can't transform — should iterate this so inner loops win the budget.
pub fn deepest_first(la: &LoopAnalysis) -> Vec<Loop> {
    let mut v: Vec<Loop> = la.loops().collect();
    v.sort_by_cached_key(|&lp| {
        let mut d = 0;
        let mut p = la.loop_parent(lp);
        while let Some(l) = p {
            d += 1;
            p = la.loop_parent(l);
        }
        std::cmp::Reverse(d)
    });
    v
}

/// `store`/`istore8`/`istore16`/`istore32` details: (value, addr, size).
pub fn store_parts(func: &Function, i: Inst) -> Option<(Value, Value, i64)> {
    match func.dfg.insts[i] {
        InstructionData::Store {
            opcode,
            args,
            offset,
            ..
        } => {
            if !loadfwd::notrap(func, i) || i32::from(offset) != 0 {
                return None;
            }
            let v = func.dfg.resolve_aliases(args[0]);
            let n = match opcode {
                Opcode::Store => i64::from(func.dfg.value_type(v).bytes()),
                Opcode::Istore8 => 1,
                Opcode::Istore16 => 2,
                Opcode::Istore32 => 4,
                _ => return None,
            };
            Some((v, args[1], n))
        }
        _ => None,
    }
}

/// `v` all bytes equal -> the byte, or an `i8` store value itself.
fn fill_byte(func: &Function, v: Value) -> Option<Option<Value>> {
    let v = func.dfg.resolve_aliases(v);
    let ty = func.dfg.value_type(v);
    if let Some(c) = iconst(func, v) {
        let b = c as u8;
        let mut pat = 0u64;
        for _ in 0..ty.bytes() {
            pat = pat << 8 | b as u64;
        }
        let mask = if ty.bits() >= 64 {
            u64::MAX
        } else {
            (1u64 << ty.bits()) - 1
        };
        return ((c as u64 & mask) == pat).then_some(None);
    }
    if ty.bytes() == 1 && ty.is_int() {
        return Some(Some(v));
    }
    None
}

/// Which libc call and the expressions for its arguments.
pub struct Plan {
    /// The entry edge to redirect through the check block.
    entry: Edge,
    h: Block,
    entry_args: Vec<Value>,
    exit_dest: Block,
    exit_args: Vec<Value>,
    /// Predicates that must all hold for the fast path (empty = always).
    preds: Vec<Pred>,
    dst: Ins,
    len: Ins,
    src: Option<Ins>,
    fill: Option<Fill>,
    /// `PLIRON_IDIOM_PASSTHRU`: instructions outside the loop that read an
    /// invariant header param, and each such param's entry value. The fast
    /// path skips the header, so they read the entry value instead (the
    /// entry edge's argument dominates the header and so every block the
    /// header dominated).
    inv_fix: Vec<Inst>,
    inv_map: Vec<(Value, Value)>,
}

#[derive(Clone, Copy)]
pub enum Fill {
    C(i64),
    V(Value),
}

/// A guard predicate, emitted as an `i8` condition in the check block.
pub enum Pred {
    Cmp(IntCC, Ins, Ins),
    /// `x & (size-1) == 0` — divisibility of a byte distance.
    Aligned(Ins, i64),
    /// `[dst, dst+len)` and `[src, src+len)` don't overlap and don't wrap.
    Disjoint,
}

/// A tiny expression DSL emitted into the check/call blocks.
#[derive(Clone, PartialEq)]
pub enum Ins {
    Val(Value),
    K(i64),
    Add(Box<Ins>, Box<Ins>),
    Sub(Box<Ins>, Box<Ins>),
    SatSub(Box<Ins>, Box<Ins>),
    Mul(Box<Ins>, Box<Ins>),
    And(Box<Ins>, Box<Ins>),
    Div(Box<Ins>, Box<Ins>),
    /// Re-execute one load on the fast path — `ld ty (addr+off)`. Produced
    /// only for in-loop loads whose last-iteration read the post-store
    /// emission position reproduces (`plan_dead`'s `loadable` set); never
    /// inside `preds`/`iters` or an rmw `fin`, which emit on the other
    /// side of the folded stores.
    Load(Value, i32, Type, MemFlagsData),
}

/// `e` evaluates to a known constant (constants and `iconst` values folded
/// through the tree). `None` on any non-constant input or `Div` by zero —
/// the ops here all wrap like the emitted code does.
pub fn ins_eval(func: &Function, e: &Ins) -> Option<i64> {
    Some(match e {
        Ins::K(k) => *k,
        Ins::Val(v) => iconst(func, *v)?,
        Ins::Add(a, b) => ins_eval(func, a)?.wrapping_add(ins_eval(func, b)?),
        Ins::Sub(a, b) => ins_eval(func, a)?.wrapping_sub(ins_eval(func, b)?),
        Ins::SatSub(a, b) => ins_eval(func, a)?.saturating_sub(ins_eval(func, b)?),
        Ins::Mul(a, b) => ins_eval(func, a)?.wrapping_mul(ins_eval(func, b)?),
        Ins::And(a, b) => ins_eval(func, a)? & ins_eval(func, b)?,
        Ins::Div(a, b) => {
            (ins_eval(func, a)? as u64).checked_div(ins_eval(func, b)? as u64)? as i64
        }
        Ins::Load(..) => return None,
    })
}

/// `e` as `base + k` with `base` one SSA value (or none): constants fold,
/// `iadd v, K` / `isub v, K` peel into the offset, so `(p + 32) - p` is
/// the constant 32 that [`ins_eval`] cannot see. Wrapping arithmetic.
fn ins_lin_cfg(
    func: &Function,
    cfg: Option<&ControlFlowGraph>,
    e: &Ins,
    depth: u32,
) -> Option<(Option<Value>, i64)> {
    if depth == 0 {
        return None;
    }
    let resolve = |v: Value| match cfg {
        Some(c) => fwd_param(func, c, v),
        None => func.dfg.resolve_aliases(v),
    };
    Some(match e {
        Ins::K(k) => (None, *k),
        Ins::Val(v) => {
            let mut v = resolve(*v);
            let mut k = 0i64;
            for _ in 0..8 {
                if let Some(c) = iconst(func, v) {
                    return Some((None, k.wrapping_add(c)));
                }
                let Some(i) = func.dfg.value_def(v).inst() else { break };
                match func.dfg.insts[i] {
                    InstructionData::Binary { opcode: Opcode::Iadd, args } => {
                        let (a, b) = (resolve(args[0]), resolve(args[1]));
                        if let Some(c) = iconst(func, b) {
                            k = k.wrapping_add(c);
                            v = a;
                        } else if let Some(c) = iconst(func, a) {
                            k = k.wrapping_add(c);
                            v = b;
                        } else {
                            break;
                        }
                    }
                    InstructionData::Binary { opcode: Opcode::Isub, args } => {
                        let Some(c) = iconst(func, resolve(args[1])) else { break };
                        k = k.wrapping_sub(c);
                        v = resolve(args[0]);
                    }
                    _ => break,
                }
            }
            (Some(v), k)
        }
        Ins::Add(a, b) => {
            let (x, i) = ins_lin_cfg(func, cfg, a, depth - 1)?;
            let (y, j) = ins_lin_cfg(func, cfg, b, depth - 1)?;
            match (x, y) {
                (Some(_), Some(_)) => return None,
                (x, None) | (None, x) => (x, i.wrapping_add(j)),
            }
        }
        Ins::Sub(a, b) => {
            let (x, i) = ins_lin_cfg(func, cfg, a, depth - 1)?;
            let (y, j) = ins_lin_cfg(func, cfg, b, depth - 1)?;
            match (x, y) {
                (x, None) => (x, i.wrapping_sub(j)),
                (Some(x), Some(y)) if x == y => (None, i.wrapping_sub(j)),
                _ => return None,
            }
        }
        Ins::SatSub(a, b) | Ins::Mul(a, b) | Ins::And(a, b) | Ins::Div(a, b) => {
            let (None, x) = ins_lin_cfg(func, cfg, a, depth - 1)? else { return None };
            let (None, y) = ins_lin_cfg(func, cfg, b, depth - 1)? else { return None };
            (
                None,
                match e {
                    Ins::SatSub(..) => x.saturating_sub(y),
                    Ins::Mul(..) => x.wrapping_mul(y),
                    Ins::And(..) => x & y,
                    _ => (x as u64).checked_div(y as u64)? as i64,
                },
            )
        }
        Ins::Load(..) => return None,
    })
}

/// [`ins_eval`], also folding a difference of two offsets of one value
/// (see [`ins_lin_cfg`]).
pub fn ins_eval_lin(func: &Function, e: &Ins) -> Option<i64> {
    ins_eval(func, e).or_else(|| match ins_lin_cfg(func, None, e, 8)? {
        (None, k) => Some(k),
        _ => None,
    })
}

/// [`ins_eval_lin`], also forwarding single-predecessor block params via
/// [`fwd_param`] (e.g. `bcheck`-split loop preheaders hiding `iv0 = 0`).
pub fn ins_eval_lin_cfg(func: &Function, cfg: &ControlFlowGraph, e: &Ins) -> Option<i64> {
    ins_eval(func, e).or_else(|| match ins_lin_cfg(func, Some(cfg), e, 8)? {
        (None, k) => Some(k),
        _ => None,
    })
}

/// Unsigned upper bounds on values that a block's dominating guards prove:
/// each dominator ending in `brif (icmp cc x, K)` whose successor on the
/// way to `b` has that dominator as its only predecessor bounds `x` on that
/// edge (`x <u K`, `x <=u K`, `x == K`, and their complements on the false
/// edge). Feeds [`count_trip_max`]; callers use the bound as a cost input.
pub fn dom_guards(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    b: Block,
) -> FxHashMap<Value, u64> {
    let mut g: FxHashMap<Value, u64> = FxHashMap::default();
    let mut cur = b;
    for _ in 0..64 {
        let Some(d) = dt.idom(cur) else { break };
        if let Some(t) = func.layout.last_inst(d)
            && let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[t]
        {
            let (tb, eb) = (blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists));
            let only_d = |s: Block| cfg.pred_iter(s).all(|p| p.block == d);
            let taken = if tb != eb && only_d(tb) && dt.block_dominates(tb, b) {
                Some(true)
            } else if tb != eb && only_d(eb) && dt.block_dominates(eb, b) {
                Some(false)
            } else {
                None
            };
            if let Some(taken) = taken
                && let Some((x, m)) = guard_bound(func, arg, taken)
            {
                let e = g.entry(x).or_insert(u64::MAX);
                *e = (*e).min(m);
            }
        }
        cur = d;
    }
    g
}

/// The `(x, max)` an edge of `brif c` proves: `c` is `icmp cc x, K` (either
/// operand order) and the edge is taken when `c == taken`.
fn guard_bound(func: &Function, c: Value, taken: bool) -> Option<(Value, u64)> {
    let ci = func.dfg.resolved_value_def(c).inst()?;
    let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
        return None;
    };
    let (x, k, cc) = match (iconst(func, args[0]), iconst(func, args[1])) {
        (None, Some(k)) => (args[0], k, cond),
        (Some(k), None) => (args[1], k, cond.swap_args()),
        _ => return None,
    };
    let cc = if taken { cc } else { cc.complement() };
    let bits = func.dfg.value_type(x).bits().min(64);
    let k = (k as u64) & (u64::MAX >> (64 - bits));
    let m = match cc {
        IntCC::UnsignedLessThan => k.checked_sub(1)?,
        IntCC::UnsignedLessThanOrEqual | IntCC::Equal => k,
        _ => return None,
    };
    Some((func.dfg.resolve_aliases(x), m))
}

/// Unsigned upper bound on `v`: its type's range, tightened by `g` and
/// through `uextend`/`iadd`/`imul`/`ishl`/`ushr`/`band`/`udiv` and
/// `isub (a + X), a`. A block param is the max over its incoming edges,
/// each with the guard its `brif` edge proves (loop rotation duplicates a
/// `len <u 9` check onto every entry of the guarded block). Depth-bounded.
pub fn val_umax(
    func: &Function,
    cfg: &ControlFlowGraph,
    v: Value,
    g: &FxHashMap<Value, u64>,
    depth: u32,
    budget: &std::cell::Cell<u32>,
) -> u64 {
    let v = func.dfg.resolve_aliases(v);
    let bits = func.dfg.value_type(v).bits().clamp(1, 64);
    let mut m = u64::MAX >> (64 - bits);
    if let Some(&gm) = g.get(&v) {
        m = m.min(gm);
    }
    if let Some(k) = iconst(func, v) {
        return m.min(k as u64 & (u64::MAX >> (64 - bits)));
    }
    // `budget` bounds total work: param recursion fans out over every
    // incoming edge, so depth alone is exponential on wide joins.
    if depth == 0 || budget.get() == 0 {
        return m;
    }
    budget.set(budget.get() - 1);
    let um = |x: Value| val_umax(func, cfg, x, g, depth - 1, budget);
    let kv = |x: Value| iconst(func, x).filter(|&k| k >= 0).map(|k| k as u64);
    let d = match func.dfg.value_def(v) {
        ValueDef::Param(b, idx) => param_umax(func, cfg, b, idx, g, depth - 1, budget),
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::Unary { opcode, arg }
                if matches!(opcode, Opcode::Uextend | Opcode::Ireduce) =>
            {
                // A reduction never raises the unsigned ceiling: when the
                // source fits the narrow type the value is unchanged, and
                // when it does not the narrow type's own ceiling applies.
                Some(um(arg))
            }
            InstructionData::Binary { opcode, args: [a, b] } => match opcode {
                Opcode::Iadd => um(a).checked_add(um(b)),
                Opcode::Imul => um(a).checked_mul(um(b)),
                Opcode::Ishl => kv(b)
                    .filter(|&s| s < 64)
                    .and_then(|s| um(a).checked_mul(1u64 << s)),
                Opcode::Ushr => kv(b).filter(|&s| s < 64).map(|s| um(a) >> s),
                Opcode::Band => Some(um(a).min(um(b))),
                Opcode::Udiv => kv(b).filter(|&k| k > 0).map(|k| um(a) / k),
                Opcode::Urem => kv(b)
                    .filter(|&k| k > 0)
                    .map(|k| (k - 1).min(um(a))),
                Opcode::Isub => sub_cancel(func, cfg, a, b)
                    .map(um)
                    .or_else(|| magic_urem_umax(func, a, b)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    d.map_or(m, |d| m.min(d))
}

/// `x - (x / d) * d` after divconst/egraph expanded unsigned division to
/// full-width Granlund--Montgomery magic: recognize the exact no-add shape
/// and recover the remainder's `0..d` ceiling. The constants are recomputed
/// rather than trusted pattern-wise; a lookalike sequence that is not the
/// correct full-width quotient gets no fact. (`is_add` fixups are left
/// unrecognized: they need the wider quotient shape.)
fn magic_urem_umax(func: &Function, x: Value, qd: Value) -> Option<u64> {
    let x = func.dfg.resolve_aliases(x);
    let qd = func.dfg.resolve_aliases(qd);
    let ty = func.dfg.value_type(x);
    if !ty.is_int() || ty.is_vector() || func.dfg.value_type(qd) != ty {
        return None;
    }
    let w = ty.bits();
    if !matches!(w, 8 | 16 | 32 | 64) {
        return None;
    }
    let wmask = if w >= 64 { u64::MAX } else { (1u64 << w) - 1 };
    let ubits = |v: Value| iconst(func, v).map(|k| (k as u64) & wmask);

    let qi = func.dfg.value_def(qd).inst()?;
    let InstructionData::Binary { opcode: Opcode::Imul, args: qargs } = func.dfg.insts[qi] else {
        return None;
    };
    let (q, d) = if let Some(d) = ubits(qargs[1]) {
        (func.dfg.resolve_aliases(qargs[0]), d)
    } else if let Some(d) = ubits(qargs[0]) {
        (func.dfg.resolve_aliases(qargs[1]), d)
    } else {
        return None;
    };
    if d < 2 || d.is_power_of_two() {
        return None;
    }

    // Peel the quotient's final shift. A zero shift is often folded away
    // entirely; otherwise it must be the magic sequence's shift.
    let mut q0 = q;
    let mut shift = 0u32;
    if let Some(si) = func.dfg.value_def(q).inst()
        && let InstructionData::Binary { opcode: Opcode::Ushr, args: sargs } = func.dfg.insts[si]
    {
        q0 = func.dfg.resolve_aliases(sargs[0]);
        shift = u32::try_from(ubits(sargs[1])?).ok()?;
    }

    let hi = func.dfg.value_def(q0).inst()?;
    let InstructionData::Binary { opcode: Opcode::Umulhi, args: hargs } = func.dfg.insts[hi] else {
        return None;
    };
    let magic = if func.dfg.resolve_aliases(hargs[0]) == x {
        ubits(hargs[1])?
    } else if func.dfg.resolve_aliases(hargs[1]) == x {
        ubits(hargs[0])?
    } else {
        return None;
    };
    let (want_magic, is_add, want_shift) = crate::divconst::magic_unsigned_lz(d, w, 0);
    (magic == want_magic && !is_add && shift == want_shift).then_some(d - 1)
}

/// Max over `b`'s incoming edges of the bound on param `idx`'s argument,
/// adding the bound the edge's own `brif` proves. `None` if any edge isn't
/// a plain `jump`/`brif` value argument.
fn param_umax(
    func: &Function,
    cfg: &ControlFlowGraph,
    b: Block,
    idx: usize,
    g: &FxHashMap<Value, u64>,
    depth: u32,
    budget: &std::cell::Cell<u32>,
) -> Option<u64> {
    let mut best = 0u64;
    let mut any = false;
    for p in cfg.pred_iter(b) {
        let t = p.inst;
        let (args, edge) = match func.dfg.insts[t] {
            InstructionData::Jump { destination, .. } => (destination, None),
            InstructionData::Brif { arg, blocks, .. } => {
                let (tb, eb) = (blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists));
                if tb == eb {
                    return None;
                }
                if tb == b {
                    (blocks[0], Some((arg, true)))
                } else {
                    (blocks[1], Some((arg, false)))
                }
            }
            _ => return None,
        };
        let BlockArg::Value(a) = args.args(&func.dfg.value_lists).nth(idx)? else {
            return None;
        };
        let mut ge;
        let gr = match edge.and_then(|(c, tk)| guard_bound(func, c, tk)) {
            Some((x, mx)) => {
                ge = g.clone();
                let e = ge.entry(x).or_insert(u64::MAX);
                *e = (*e).min(mx);
                &ge
            }
            None => g,
        };
        best = best.max(val_umax(func, cfg, a, gr, depth, budget));
        any = true;
    }
    any.then_some(best)
}

/// `X` when `a` is `iadd b, X` (either order): `a - b` is exactly `X`.
/// Params of single-predecessor blocks are followed to their argument on
/// both sides (rotation passes a loop's start through a guard block), and
/// non-negative constant offsets are stripped from `b` — `(y + X) - (y + c)
/// <= X` keeps `X` an upper bound (a rotated loop starts one step in).
fn sub_cancel(func: &Function, cfg: &ControlFlowGraph, a: Value, b: Value) -> Option<Value> {
    sub_cancel_k(func, cfg, a, b).map(|(x, _)| x)
}

/// [`sub_cancel`] with the constant stripped from `b`: `a - b` is
/// exactly `X - c` (mod the width).
fn sub_cancel_k(func: &Function, cfg: &ControlFlowGraph, a: Value, b: Value) -> Option<(Value, i64)> {
    let a = fwd_param(func, cfg, a);
    let mut b = fwd_param(func, cfg, b);
    let mut c = 0i64;
    for _ in 0..4 {
        let Some(bi) = func.dfg.value_def(b).inst() else { break };
        let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[bi] else {
            break;
        };
        let (nxt, k) = match (iconst(func, args[0]), iconst(func, args[1])) {
            (_, Some(k)) if k >= 0 => (args[0], k),
            (Some(k), _) if k >= 0 => (args[1], k),
            _ => break,
        };
        c = c.checked_add(k)?;
        b = fwd_param(func, cfg, nxt);
    }
    // `b` down to a constant zero: `a - b` is `a - c`. cparm substitutes
    // `0` through an `isub` it leaves behind (`len - 0` under a
    // `len != 0` entry check); a peeled loop's bound is that `isub` and
    // its start the same value `+ 1`, so the cancel lands here with
    // `a` the bound and `c` the peeled step — `x - c` with `x`'s own
    // nonzero edge fact proving `x >= c`.
    if iconst(func, b) == Some(0) {
        return Some((a, c));
    }
    let ai = func.dfg.value_def(a).inst()?;
    let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[ai] else {
        return None;
    };
    let args = args.map(|x| fwd_param(func, cfg, x));
    (args[0] == b)
        .then_some(args[1])
        .or((args[1] == b).then_some(args[0]))
        .map(|x| (x, c))
}

/// `v`'s low `lg` bits are zero by construction (modulo the type width):
/// a constant with those bits clear, a left shift far enough, a multiply
/// by a factor with those bits clear, or arithmetic over operands with the
/// same property. This is a divisibility fact in the wrapping ring — what a
/// power-of-two-step `!=` count needs to land on its bound — and deliberately
/// not a no-wrap claim about the arithmetic.
fn aligned_pow2(func: &Function, cfg: &ControlFlowGraph, v: Value, lg: u32, depth: u32) -> bool {
    if lg == 0 {
        return true;
    }
    let v = fwd_param(func, cfg, v);
    let ty = func.dfg.value_type(v);
    if !ty.is_int() || ty.is_vector() || ty.bits() > 64 || lg >= ty.bits() {
        return false;
    }
    let bits = ty.bits();
    let wmask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let aligned_const = |k: i64| ((k as u64) & wmask).trailing_zeros() >= lg;
    if let Some(k) = iconst(func, v) {
        return aligned_const(k);
    }
    if depth == 0 {
        return false;
    }
    let Some(i) = func.dfg.value_def(v).inst() else {
        return false;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode, args } => {
            let (a, b) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
            match opcode {
                Opcode::Iadd | Opcode::Isub => {
                    aligned_pow2(func, cfg, a, lg, depth - 1)
                        && aligned_pow2(func, cfg, b, lg, depth - 1)
                }
                Opcode::Imul => {
                    iconst(func, a).is_some_and(aligned_const)
                        || iconst(func, b).is_some_and(aligned_const)
                        || aligned_pow2(func, cfg, a, lg, depth - 1)
                        || aligned_pow2(func, cfg, b, lg, depth - 1)
                }
                Opcode::Ishl => {
                    if let Some(sh) = iconst(func, b) {
                        // Cranelift shift counts are modulo the lane width.
                        let sh = (sh as u64) % u64::from(bits);
                        if sh >= u64::from(lg) {
                            return true;
                        }
                    }
                    aligned_pow2(func, cfg, a, lg, depth - 1)
                }
                _ => false,
            }
        }
        InstructionData::Unary { opcode: Opcode::Uextend | Opcode::Sextend | Opcode::Ireduce, arg } => {
            aligned_pow2(func, cfg, arg, lg, depth - 1)
        }
        _ => false,
    }
}

/// `v`, or — while it is a param of a block with exactly one incoming edge
/// that is a plain `jump`/`brif` — the value that edge passes (bounded).
pub(crate) fn fwd_param(func: &Function, cfg: &ControlFlowGraph, v: Value) -> Value {
    let mut v = func.dfg.resolve_aliases(v);
    for _ in 0..8 {
        let ValueDef::Param(b, idx) = func.dfg.value_def(v) else { break };
        let mut preds = cfg.pred_iter(b);
        let (Some(p), None) = (preds.next(), preds.next()) else { break };
        let bc = match func.dfg.insts[p.inst] {
            InstructionData::Jump { destination, .. } => destination,
            InstructionData::Brif { blocks, .. } => {
                let (tb, eb) = (blocks[0].block(&func.dfg.value_lists), blocks[1].block(&func.dfg.value_lists));
                if tb == eb {
                    break;
                }
                if tb == b { blocks[0] } else { blocks[1] }
            }
            _ => break,
        };
        let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(idx) else { break };
        v = func.dfg.resolve_aliases(a);
    }
    v
}

/// Upper bound on a counted loop's trip count from the guards dominating
/// its header: `(bound - iv0) / step` with `bound = iv0 + X` cancelled
/// (slice loops: `end = start + len * size` behind `len <u CAP`).
/// `PLIRON_TRIPMAX=0` disables it. A cost input only: a loose or wrong
/// bound changes what gets vectorized/unrolled, never semantics.
pub fn count_trip_max(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    cnt: &Count,
) -> Option<u64> {
    if cnt.base.is_some() {
        return None;
    }
    let le = matches!(
        cnt.stay,
        IntCC::UnsignedLessThanOrEqual | IntCC::SignedLessThanOrEqual
    );
    trip_max(func, cfg, dt, h, cnt.iv0, cnt.bound, cnt.step, le)
}

/// [`count_trip_max`] on raw parts: an iv entering at `iv0`, stepping by
/// `step`, tested against `bound` (`le`: a `<=`-style test, one more trip).
/// Rounds up by one trip so it stays an upper bound for every test shape.
#[allow(clippy::too_many_arguments)]
pub fn trip_max(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    iv0: Value,
    bound: Value,
    step: i64,
    le: bool,
) -> Option<u64> {
    if !crate::pass_enabled("PLIRON_TRIPMAX") || step <= 0 {
        return None;
    }
    // Constant start and bound (`for i in 1..MAX_UTF8_BYTES`): punroll
    // otherwise unrolled regex-syntax's 3-trip `Utf8Sequences::next` loop
    // x8, a copy that can never run but doubled the function's spills.
    if let (Some(a), Some(b)) = (iconst(func, iv0), iconst(func, bound))
        && 0 <= a
        && a <= b
    {
        return ((b - a) as u64 / step as u64).checked_add(u64::from(le) + 1);
    }
    let g = dom_guards(func, cfg, dt, h);
    let budget = std::cell::Cell::new(256);
    let span = match sub_cancel(func, cfg, bound, iv0) {
        Some(x) => val_umax(func, cfg, x, &g, 8, &budget),
        // `iv0 == 0`, or a non-const entry after looprot peeled the first
        // trip (`iadd i, 1` into the residual): over-approx by treating
        // start as 0. Still an upper bound — peel uses it to cap copies
        // and to drop a dead residual (`full_unroll`).
        None if iconst(func, iv0).unwrap_or(0) >= 0 => {
            val_umax(func, cfg, bound, &g, 8, &budget)
        }
        None => return None,
    };
    (span / step as u64).checked_add(u64::from(le) + 1)
}

/// `v` as a constant: an `iconst`, or `iadd`s of constants (a rotated
/// loop enters its residual at `0 + 1`), through single-edge params.
fn const_sum(func: &Function, cfg: &ControlFlowGraph, v: Value, depth: u32) -> Option<i64> {
    let v = fwd_param(func, cfg, v);
    if let Some(k) = iconst(func, v) {
        return Some(k);
    }
    if depth == 0 {
        return None;
    }
    let i = func.dfg.value_def(v).inst()?;
    let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[i] else {
        return None;
    };
    const_sum(func, cfg, args[0], depth - 1)?.checked_add(const_sum(func, cfg, args[1], depth - 1)?)
}

/// [`trip_max`] as a fact the caller may delete code on, where
/// `trip_max` itself is a cost input (it treats an unknown start as 0
/// and ignores a counter that wraps past an `!=` bound: `while i != 0
/// { i += 2 }` from an odd `i` never ends, and got a bound of one trip).
/// Same rounding (one above the trips). `None` unless the count is
/// forced:
///
/// - constant start and bound, `0 <= a <= b`, the step divides `b - a`
///   (an `!=` test lands on the bound) and `b + step` does not leave the
///   counter's signed range (a `<` test sees the counter pass it);
/// - or a step of one from `y + c` to `y + X`: the counter meets every
///   value on the way, so it runs `X - c` trips whatever the test, given
///   `c <= X` (ranges at the header) and `X`'s guard bound;
/// - or a step of one under a `<` test (`eq` false) against a bound the
///   guards keep at most `B`, below the signed maximum: from a constant
///   `a >= 0` that is `B - a` trips; from an unknown start, unsigned
///   only, at most `B + 1` (a start at the type's maximum wraps to 0
///   after its one trip and then counts up to the bound).
///
/// `<=` tests are left out (a bound at the type's maximum never exits).
#[allow(clippy::too_many_arguments)]
pub fn trip_max_exact(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    h: Block,
    iv0: Value,
    bound: Value,
    step: i64,
    le: bool,
    eq: bool,
    signed: bool,
) -> Option<u64> {
    if !crate::pass_enabled("PLIRON_TRIPMAX") || step <= 0 || le {
        return None;
    }
    let w = func.dfg.value_type(func.dfg.resolve_aliases(iv0)).bits();
    if !(8..=64).contains(&w) {
        return None;
    }
    let smax = if w >= 64 { i64::MAX } else { (1i64 << (w - 1)) - 1 };
    if let (Some(a), Some(b)) = (iconst(func, iv0), iconst(func, bound)) {
        if 0 <= a && a <= b && (b - a) % step == 0 && b.checked_add(step).is_some_and(|e| e <= smax) {
            return ((b - a) as u64 / step as u64).checked_add(1);
        }
        return None;
    }
    let stride_lg = if step == 1 {
        0
    } else if step & (step - 1) == 0 {
        step.trailing_zeros()
    } else {
        return None;
    };
    let g = dom_guards(func, cfg, dt, h);
    let budget = std::cell::Cell::new(256);
    let Some((x, c)) = sub_cancel_k(func, cfg, bound, iv0) else {
        if step != 1 || eq {
            return None;
        }
        let b = val_umax(func, cfg, bound, &g, 8, &budget);
        if b >= smax as u64 {
            return None;
        }
        return match const_sum(func, cfg, iv0, 4) {
            Some(a) if a >= 0 => b.saturating_sub(a as u64).checked_add(1),
            Some(_) => None,
            None if !signed => b.checked_add(2),
            None => None,
        };
    };
    if step != 1 {
        // A byte-stepped pointer IV over `len << lg` (or `len * 2^lg`)
        // hits its `!=` end after exactly the element count. The modular
        // low-bit fact is enough: even if the product wrapped, the wrapped
        // byte span is still a multiple of the power-of-two step. Without
        // it peeling leaves a residual that dominating length bounds have
        // already proved dead (`arrayvec`'s `len <= 8` scans).
        if c % step != 0 || !aligned_pow2(func, cfg, x, stride_lg, 4) {
            return None;
        }
    }
    let span = val_umax(func, cfg, x, &g, 8, &budget);
    if c > 0 {
        let mut rs = crate::ranges::Ranges::new(func, cfg);
        let r = rs.at(func, dt, func.dfg.resolve_aliases(x), h);
        if r.ulo < c as u64 {
            return None;
        }
    }
    (span / step as u64).checked_add(1)
}

/// The value header param `idx` of `h` takes on every edge from outside the
/// loop (predecessors `h` doesn't dominate); `None` if they disagree.
pub fn entry_arg(func: &Function, cfg: &ControlFlowGraph, dt: &DominatorTree, h: Block, idx: usize) -> Option<Value> {
    let mut val = None;
    for p in cfg.pred_iter(h) {
        if dt.block_dominates(h, p.block) {
            continue;
        }
        for bc in func.dfg.insts[p.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
            if bc.block(&func.dfg.value_lists) != h {
                continue;
            }
            let BlockArg::Value(v) = bc.args(&func.dfg.value_lists).nth(idx)? else {
                return None;
            };
            let v = func.dfg.resolve_aliases(v);
            if *val.get_or_insert(v) != v {
                return None;
            }
        }
    }
    val
}

/// `icmp cc x, y` on evaluated operands.
fn cmp_cc(cc: IntCC, x: i64, y: i64) -> bool {
    match cc {
        IntCC::Equal => x == y,
        IntCC::NotEqual => x != y,
        IntCC::SignedLessThan => x < y,
        IntCC::SignedLessThanOrEqual => x <= y,
        IntCC::SignedGreaterThan => x > y,
        IntCC::SignedGreaterThanOrEqual => x >= y,
        IntCC::UnsignedLessThan => (x as u64) < (y as u64),
        IntCC::UnsignedLessThanOrEqual => (x as u64) <= (y as u64),
        IntCC::UnsignedGreaterThan => (x as u64) > (y as u64),
        IntCC::UnsignedGreaterThanOrEqual => (x as u64) >= (y as u64),
    }
}

pub fn emit(pos: &mut FuncCursor, ty: Type, e: &Ins) -> Value {
    // Cheap folds for shapes stream/address exprs produce (e.g. `iv0=0`
    // turns `base + iv0*K` into `base + 0*K`).
    match e {
        Ins::Add(a, b) if ins_eval(pos.func, a) == Some(0) => return emit(pos, ty, b),
        Ins::Add(a, b) | Ins::Sub(a, b) if ins_eval(pos.func, b) == Some(0) => {
            return emit(pos, ty, a);
        }
        Ins::Mul(a, b) | Ins::And(a, b)
            if ins_eval(pos.func, a) == Some(0) || ins_eval(pos.func, b) == Some(0) =>
        {
            return emit(pos, ty, &Ins::K(0));
        }
        Ins::Mul(a, b) if ins_eval(pos.func, a) == Some(1) => return emit(pos, ty, b),
        Ins::Mul(a, b) | Ins::Div(a, b) if ins_eval(pos.func, b) == Some(1) => {
            return emit(pos, ty, a);
        }
        _ => {}
    }
    match e {
        Ins::Val(v) => {
            let v = pos.func.dfg.resolve_aliases(*v);
            // Rematable const-like insts (const dedup / splink / egraph
            // remat may have moved the def into a loop block that does not
            // dominate this emission point) — clone them at the cursor.
            let v = if let ValueDef::Result(i, _) = pos.func.dfg.value_def(v)
                && (matches!(
                    pos.func.dfg.insts[i].opcode(),
                    Opcode::Iconst
                        | Opcode::F32const
                        | Opcode::F64const
                        | Opcode::Vconst
                        | Opcode::SymbolValue
                        | Opcode::FuncAddr
                ) || (pos.func.dfg.insts[i].opcode() == Opcode::StackAddr
                    && crate::loopvec::narrowld_on()))
            {
                let ni = pos.func.dfg.clone_inst(i);
                // `-g`: the copy is the same source operation.
                pos.func.set_srcloc(ni, pos.func.srcloc(i));
                pos.insert_inst(ni);
                pos.func.dfg.inst_results(ni)[0]
            } else {
                v
            };
            let vt = pos.func.dfg.value_type(v);
            if vt == ty {
                v
            } else if vt.bits() < ty.bits() {
                pos.ins().uextend(ty, v)
            } else {
                pos.ins().ireduce(ty, v)
            }
        }
        Ins::K(k) => {
            // `iconst` tops out at i64 (`NarrowInt`); wider types are built
            // by sign-extending an i64 constant.
            let v = pos.ins().iconst(types::I64, *k);
            if ty == types::I64 {
                v
            } else if ty.bits() > 64 {
                pos.ins().sextend(ty, v)
            } else {
                pos.ins().ireduce(ty, v)
            }
        }
        Ins::Add(a, b) => {
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            pos.ins().iadd(a, b)
        }
        Ins::Sub(a, b) => {
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            pos.ins().isub(a, b)
        }
        Ins::SatSub(a, b) => {
            // `usub_sat` is vector/narrow-int only in this version; emit
            // `a >= b ? a - b : 0` instead (same semantics, no trap).
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            let d = pos.ins().isub(a, b);
            let c = pos.ins().icmp(IntCC::UnsignedLessThan, a, b);
            let z = pos.ins().iconst(ty, 0);
            pos.ins().select(c, z, d)
        }
        Ins::Mul(a, b) => {
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            pos.ins().imul(a, b)
        }
        Ins::And(a, b) => {
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            pos.ins().band(a, b)
        }
        Ins::Div(a, b) => {
            let (a, b) = (emit(pos, ty, a), emit(pos, ty, b));
            pos.ins().udiv(a, b)
        }
        Ins::Load(v, off, lty, flags) => {
            let r = pos.ins().load(*lty, *flags, *v, *off);
            if *lty == ty {
                r
            } else if lty.bits() < ty.bits() {
                pos.ins().uextend(ty, r)
            } else {
                pos.ins().ireduce(ty, r)
            }
        }
    }
}

/// Does `e`'s emission include a fast-path load (must run after the
/// folded stores, on the memory-work branch)?
fn ins_has_load(e: &Ins) -> bool {
    match e {
        Ins::Load(..) => true,
        Ins::Add(a, b)
        | Ins::Sub(a, b)
        | Ins::SatSub(a, b)
        | Ins::Mul(a, b)
        | Ins::And(a, b)
        | Ins::Div(a, b) => ins_has_load(a) || ins_has_load(b),
        _ => false,
    }
}

/// The analysis result for one loop: how the store address advances (`iv`,
/// its positive `step`, the entry value, the per-element multiplier `k`),
/// the exit comparison, and which side of the `brif` stays in the loop.
pub struct Count {
    /// Header param index of the induction variable.
    pub(crate) iv: Value,
    pub(crate) iv0: Value,
    /// Optional loop-invariant base added to `iv` in the exit test
    /// (`icmp cc (base + iv), bound`, `PLIRON_COUNT_BASEINV=1`), as produced
    /// when `cparm` drops a stepped pointer param in favor of a 0-based
    /// byte-offset IV.
    pub(crate) base: Option<Value>,
    pub(crate) step: i64,
    /// Bound the exit test compares against (invariant value).
    pub(crate) bound: Value,
    /// Exit comparison normalized to "keep looping while `cc` holds".
    pub(crate) stay: IntCC,
    /// The store executes before the test (do-while): trip count can't be 0.
    pub(crate) post_tested: bool,
    /// The iv in the test is the latch value (`iv + step`), not the param.
    pub(crate) on_next: bool,
    /// Raw exit `icmp` (cc, resolved args) and whether the loop continues on
    /// `cond == true` — used to prove in-loop guards dead.
    pub(crate) cc: IntCC,
    pub(crate) x: Value,
    pub(crate) y: Value,
    pub(crate) stay_true: bool,
}

/// Per-param: constant step per back edge (`Some`) or effectively invariant
/// (`Inv`, re-passed unchanged on every latch).
#[derive(Clone, Copy)]
pub enum Param {
    Step(i64),
    Inv,
    Other,
}

/// PLIRON (`PLIRON_IDIOM_PASSTHRU=1`, opt-in, 2026-12-25): `v` is a copy of
/// header param `p` through in-loop block params: a param of a body block
/// (not the header) whose every incoming edge passes the same value, which is
/// `p` or such a copy again. Lowering passes values the loop never changes
/// through each arm's own params (`brif c, body(a, b), exit(a, b)`), and
/// `cparm` drops them only after `loopidiom`: the header param was `Other`, the
/// exit edge's argument not invariant, and zstd's `v[len..len + n].fill(0)`
/// (once `Vec::extend_with` is inlined) stayed a loop. At most four blocks
/// deep, in loops of at most 64 blocks (each step scans the body's
/// terminators).
fn passthru_on() -> bool {
    static PASSTHRU: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_IDIOM_PASSTHRU", "1"));
    *PASSTHRU
}

fn passthru_copy(func: &Function, info: &Info, mut v: Value, p: Value) -> bool {
    if info.body.len() > 64 {
        return false;
    }
    for _ in 0..4 {
        v = func.dfg.resolve_aliases(v);
        if v == p {
            return true;
        }
        let ValueDef::Param(b, j) = func.dfg.value_def(v) else {
            return false;
        };
        if b == info.h || !info.body.contains(&b) {
            return false;
        }
        let mut src: Option<Value> = None;
        for &pb in &info.body {
            let Some(t) = func.layout.last_inst(pb) else {
                continue;
            };
            for bc in func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) != b {
                    continue;
                }
                let Some(BlockArg::Value(a)) = bc.args(&func.dfg.value_lists).nth(j) else {
                    return false;
                };
                let a = func.dfg.resolve_aliases(a);
                if src.is_some_and(|s| s != a) {
                    return false;
                }
                src = Some(a);
            }
        }
        let Some(a) = src else {
            return false;
        };
        v = a;
    }
    false
}

pub fn param_kinds(func: &Function, info: &Info) -> Vec<Param> {
    param_kinds_pt(func, info, false)
}

/// [`param_kinds`]; with `passthru_on`, a latch argument that is a copy of
/// the param through in-loop block params ([`passthru_copy`]) counts as the
/// param. Only `loopidiom`'s own plan reads it that way: loopvec and revnorm
/// keep the plain classification.
fn param_kinds_pt(func: &Function, info: &Info, passthru_on: bool) -> Vec<Param> {
    let h = info.h;
    let params = func.dfg.block_params(h).to_vec();
    params
        .iter()
        .enumerate()
        .map(|(idx, &p)| {
            let mut same = true;
            let mut step: Option<i64> = Some(0);
            // Latches that feed `p` back unchanged. Mixed with a stepping
            // latch that's a conditional update (`if c { acc += 1 }`), not
            // a counting iv — it must classify `Other` so the conditional-
            // update reduction analysis sees it.
            let mut passthru = 0usize;
            for e in &info.latches {
                let v = *edge_args(func, *e).get(idx).unwrap_or(&p);
                let v = func.dfg.resolve_aliases(v);
                if v == p || (passthru_on && passthru_copy(func, info, v, p)) {
                    passthru += 1;
                    continue;
                }
                same = false;
                let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
                    step = None;
                    continue;
                };
                let s = match func.dfg.insts[i] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [a, b],
                    } => {
                        if func.dfg.resolve_aliases(a) == p {
                            iconst(func, b)
                        } else if func.dfg.resolve_aliases(b) == p {
                            iconst(func, a)
                        } else {
                            None
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [a, b],
                    } if func.dfg.resolve_aliases(a) == p => {
                        iconst(func, b).and_then(|c| c.checked_neg())
                    }
                    _ => None,
                };
                step = match (step, s) {
                    (Some(0), Some(s)) => Some(s),
                    (Some(s0), Some(s)) if s0 == s => Some(s0),
                    _ => None,
                };
            }
            if same {
                Param::Inv
            } else if passthru > 0 {
                Param::Other
            } else {
                match step {
                    Some(s) if s != 0 => Param::Step(s),
                    _ => Param::Other,
                }
            }
        })
        .collect()
}

/// `v` resolves to header param `idx` or to `idx`'s back-edge value `param+step`.
pub fn iv_side(func: &Function, info: &Info, kinds: &[Param], v: Value) -> Option<(usize, bool)> {
    let v = func.dfg.resolve_aliases(v);
    let params = func.dfg.block_params(info.h).to_vec();
    for (i, &p) in params.iter().enumerate() {
        if !matches!(kinds[i], Param::Step(_)) {
            continue;
        }
        if v == p {
            return Some((i, false));
        }
        // `on_next` means the test reads the value a latch feeds back —
        // `p + s` — so the offset must equal the param's step. Accepting
        // any `p + K` miscounts post-tested loops (`p + K < n` with
        // K != s yields a trip count off by ~(K - s)/s).
        let Param::Step(s) = kinds[i] else {
            continue;
        };
        if let ValueDef::Result(inst, _) = func.dfg.value_def(v) {
            let k = match func.dfg.insts[inst] {
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [a, b],
                } => {
                    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
                    if a == p {
                        iconst(func, b)
                    } else if b == p {
                        iconst(func, a)
                    } else {
                        None
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args: [a, b],
                } if func.dfg.resolve_aliases(a) == p => {
                    iconst(func, b).and_then(|c| c.checked_neg())
                }
                _ => None,
            };
            if k == Some(s) {
                return Some((i, true));
            }
        }
    }
    None
}

/// Outside-the-loop view of `v`: invariant defs pass through; an effectively
/// invariant header param reads as its entry value.
pub fn outv(func: &Function, info: &Info, kinds: &[Param], v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    if let ValueDef::Param(b, i) = func.dfg.value_def(v)
        && b == info.h
    {
        return match kinds.get(i) {
            Some(Param::Inv) => info.entry_args.get(i).copied(),
            _ => None,
        };
    }
    if def_block(func, v).is_some_and(|b| info.body.contains(&b)) {
        return None;
    }
    Some(v)
}

fn count_baseinv_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_COUNT_BASEINV", "1"));
    *ON
}

/// Like [`iv_side`], and when `baseinv` is true also matches `iadd(base, iv)`
/// (or `iadd(base, iv + step)`) where `base` is loop-invariant (`outv`).
fn iv_side_base(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    v: Value,
    baseinv: bool,
) -> Option<(usize, bool, Option<Value>)> {
    if let Some((idx, on_next)) = iv_side(func, info, kinds, v) {
        return Some((idx, on_next, None));
    }
    if !baseinv {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Iadd,
        args: [a, b],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    if let Some(base) = outv(func, info, kinds, a)
        && let Some((idx, on_next)) = iv_side(func, info, kinds, b)
    {
        return Some((idx, on_next, Some(base)));
    }
    if let Some(base) = outv(func, info, kinds, b)
        && let Some((idx, on_next)) = iv_side(func, info, kinds, a)
    {
        return Some((idx, on_next, Some(base)));
    }
    None
}

/// Match the exit test: a `brif` on `icmp cc x y` where one side tracks an
/// iv param and the other is loop-invariant. Returns the count model.
pub fn count(
    func: &Function,
    dt: &DominatorTree,
    info: &Info,
    kinds: &[Param],
    exit: Edge,
    store: Inst,
    relax: bool,
) -> Option<Count> {
    count_with(func, dt, info, kinds, exit, store, relax, count_baseinv_on())
}

pub fn count_with(
    func: &Function,
    dt: &DominatorTree,
    info: &Info,
    kinds: &[Param],
    exit: Edge,
    store: Inst,
    relax: bool,
    baseinv: bool,
) -> Option<Count> {
    let InstructionData::Brif { arg, .. } = func.dfg.insts[exit.inst] else {
        return None;
    };
    let c = func.dfg.resolve_aliases(arg);
    let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
        return None;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [x, y],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    // Which destination stays in the loop?
    let dests: Vec<Block> = func.dfg.insts[exit.inst]
        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
        .iter()
        .map(|bc| bc.block(&func.dfg.value_lists))
        .collect();
    if dests.len() != 2 {
        return None;
    }
    let stay_in = |i: usize| info.body.contains(&dests[i]);
    let stay = match (stay_in(0), stay_in(1), exit.slot) {
        (true, false, 1) => cond,
        (false, true, 0) => cond.complement(),
        _ => return None,
    };
    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
    let bound_of = |v: Value| {
        outv(func, info, kinds, v).or_else(|| {
            // `relax` also accepts an in-body `iconst`: `emit` remats
            // constant defs at the cursor, so `Ins::Val` still resolves
            // at the pre-loop emission point.
            (relax && iconst(func, v).is_some()).then_some(v)
        })
    };
    let ((idx, on_next, base), bound, stay) =
        if let Some(t) = iv_side_base(func, info, kinds, x, baseinv) {
            (t, bound_of(y)?, stay)
        } else {
            // `stay` reads `x cc y`; with the iv on the right it holds for
            // `iv swap(cc) bound` (`n > i` is `i < n`). Without
            // `PLIRON_COUNT_SWAP=1` it stays unswapped, which every consumer
            // then reads as a test it does not model (`slice::reverse`'s
            // `while i < n` is `icmp ugt n, i`: loopvec bailed on `ugt`).
            // `PLIRON_COUNT_SWAP_ONEEXIT=1`: only for a loop with no other
            // live exit (the edges left lead to dead ends or are never
            // taken). The swap was for `slice::reverse`; what else it opened
            // in regex-syntax was `loopvec`'s early-exit conversion of
            // `[ClassUnicodeRange]` equality (two `i32` compares per element,
            // about 270 instructions per loop, LLVM keeps it scalar): SIZ
            // regex-syntax +2.3% (docs/history/2026-12-21-memstride.md).
            let swap = pliron_cfg::env_is("PLIRON_COUNT_SWAP", "1")
                && (!pliron_cfg::env_is("PLIRON_COUNT_SWAP_ONEEXIT", "1")
                    || info.exits.iter().all(|&e| {
                        (e.inst == exit.inst && e.slot == exit.slot)
                            || never_taken(func, e)
                            || deadend(func, edge_dest(func, e))
                    }));
            let stay = if swap { stay.swap_args() } else { stay };
            (iv_side_base(func, info, kinds, y, baseinv)?, bound_of(x)?, stay)
        };
    let Param::Step(step) = kinds[idx] else {
        return None;
    };
    // Countdowns (`step < 0`) only under `relax` — `plan_dead`'s folded
    // countdown idiom; `Param::Step(0)` never occurs.
    if step < 0 && !relax {
        return None;
    }
    Some(Count {
        iv: func.dfg.block_params(info.h)[idx],
        iv0: info.entry_args[idx],
        base,
        step,
        bound,
        stay,
        post_tested: dt.try_dominates(store, exit.inst, &func.layout),
        on_next,
        cc: cond,
        x,
        y,
        stay_true: exit.slot == 1,
    })
}

/// `b` is a diverging dead end: every path from it leaves the frame or
/// spins inside the cone — it can never resume the loop. Paths end at
/// `trap`, at a `cold` `return`/`return_call` (emulated-EH unwind
/// propagation ends in a flag-clearing cold `return`; a normal early
/// return is never cold), or at a `try_call` whose normal-return
/// continuation is itself dead — rustc points a `-> !` callee's
/// impossible "normal return" at `trap`, and the exception edges unwind
/// out of the frame. Branch edges recurse through the whole cone: panic
/// paths on emulated-EH targets dispatch on the TLS flag across several
/// cold blocks (`bcheck::dead_end` makes the same walk). Non-cold
/// interior blocks are admitted — edge-splitting passes forward to cold
/// blocks through unmarked ones — but a path reaching a non-cold
/// `return` is a live exit, not a dead end. Bounded; a cycle counts as
/// diverging.
pub fn deadend(func: &Function, b: Block) -> bool {
    let mut seen: FxHashSet<Block> = FxHashSet::default();
    let mut stack = vec![b];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur) {
            continue;
        }
        if seen.len() > 64 {
            return false;
        }
        let Some(t) = func.layout.last_inst(cur) else {
            return false;
        };
        let dests =
            func.dfg.insts[t].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
        match func.dfg.insts[t].opcode() {
            Opcode::Trap => {}
            Opcode::Return | Opcode::ReturnCall | Opcode::ReturnCallIndirect
                if func.layout.is_cold(cur) => {}
            Opcode::TryCall | Opcode::TryCallIndirect => {
                // The exception table lists the handler targets first and
                // the normal-return continuation last.
                if let Some(bc) = dests.last() {
                    stack.push(bc.block(&func.dfg.value_lists));
                }
            }
            _ if !dests.is_empty() => {
                for bc in dests {
                    stack.push(bc.block(&func.dfg.value_lists));
                }
            }
            _ => return false,
        }
    }
    true
}

/// `deadend` for a block of `info`'s body. A body block reaches the header,
/// so it's a dead end only when the whole loop is — a cleanup loop on an
/// unwind path (rayon's ZST `CollectResult` drop loop before `resume`),
/// whose effects are observable. Such a loop has no skippable blocks.
pub fn body_deadend(func: &Function, info: &Info, b: Block) -> bool {
    deadend(func, b) && !deadend(func, info.h)
}

/// Exit edge `e` is never taken because its `brif` arg is a constant
/// selecting the in-loop destination (a folded-away interior test).
pub fn never_taken(func: &Function, e: Edge) -> bool {
    let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
        return false;
    };
    match iconst(func, func.dfg.resolve_aliases(arg)) {
        Some(k) => e.slot == usize::from(k != 0),
        None => false,
    }
}

/// `x` as `iv + k` for the counted iv: the iv itself (`k = 0`), or an
/// `iadd`/`isub` by a constant. `isub(iv, c)` reports `-c`.
fn iv_add_k(func: &Function, iv: Value, x: Value) -> Option<i64> {
    let x = func.dfg.resolve_aliases(x);
    if x == iv {
        return Some(0);
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(x) else {
        return None;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            if func.dfg.resolve_aliases(a) == iv {
                iconst(func, b)
            } else if func.dfg.resolve_aliases(b) == iv {
                iconst(func, a)
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Isub,
            args: [a, b],
        } if func.dfg.resolve_aliases(a) == iv => iconst(func, b).and_then(|k| k.checked_neg()),
        _ => None,
    }
}

/// Exit edge `e` is a provably-dead bounds-check-style guard: its target is a
/// deadend block reached through a `brif` on the same `icmp` as the loop's
/// stay test, going the failing way. Only sound pre-test (`!post_tested`):
/// in-loop execution then implies the stay condition already held.
pub fn guard_dead(func: &Function, cnt: &Count, e: Edge) -> bool {
    if !deadend(func, edge_dest(func, e)) {
        return false;
    }
    let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
        return false;
    };
    let c = func.dfg.resolve_aliases(arg);
    // A constant-folded guard (`brif 1, stay, cold`) never takes the edge a
    // zero would select, independent of the stay test or test order.
    if let Some(k) = iconst(func, c) {
        return e.slot == usize::from(k != 0);
    }
    // The icmp's condition under which the exit edge is taken: `cond` on a
    // taken exit, its complement on a not-taken exit. `x u>= bound` and
    // `x u> bound` spellings share the same deadness proofs below.
    let fires = |cond: IntCC, slot: usize| match slot {
        0 => Some(cond),
        1 => Some(cond.complement()),
        _ => None,
    };
    // A descending-index bounds check `ult(bound-1-iv, bound)` never fires:
    // a unit-step stay condition keeps `iv <= bound-1`, so the index stays
    // in `[0, bound-1]` (no wrap) on every iteration. The index must read
    // the *current* iv — `iv+step` wraps on the last iteration.
    if cnt.base.is_none()
        && let ValueDef::Result(ci, _) = func.dfg.value_def(c)
        && let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } = func.dfg.insts[ci]
        && matches!(
            fires(cond, e.slot),
            Some(IntCC::UnsignedGreaterThanOrEqual | IntCC::UnsignedGreaterThan)
        )
        && func.dfg.resolve_aliases(y) == cnt.bound
        && cnt.step == 1
        && matches!(cnt.stay, IntCC::UnsignedLessThan | IntCC::NotEqual)
    {
        let xv = func.dfg.resolve_aliases(x);
        if let ValueDef::Result(xi, _) = func.dfg.value_def(xv)
            && let InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [a, b],
            } = func.dfg.insts[xi]
            && func.dfg.resolve_aliases(b) == cnt.iv
            && let ValueDef::Result(ai, _) = func.dfg.resolved_value_def(a)
        {
            let km1 = match func.dfg.insts[ai] {
                InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args: [t, k],
                } => func.dfg.resolve_aliases(t) == cnt.bound && iconst(func, k) == Some(1),
                InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [t, k],
                } => func.dfg.resolve_aliases(t) == cnt.bound && iconst(func, k) == Some(-1),
                _ => false,
            };
            if km1 {
                return true;
            }
        }
    }
    // `ult(iv - k, bound)` — an offset-index bounds check (e.g. `a[i-4]`).
    // The pre-tested stay condition keeps every in-body iv below `bound`;
    // when `iv0 >= k` is provable the subtraction can't wrap, so
    // `iv - k` stays in `[0, bound)` and the check never fires. (The
    // `iv + k` mirror is NOT dead — it can exceed `bound`.)
    if cnt.base.is_none()
        && !cnt.post_tested
        && cnt.step > 0
        && matches!(
            cnt.stay,
            IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual | IntCC::NotEqual
        )
        && let ValueDef::Result(ci, _) = func.dfg.value_def(c)
        && let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args: [x, y],
        } = func.dfg.insts[ci]
        && matches!(
            fires(cond, e.slot),
            Some(IntCC::UnsignedGreaterThanOrEqual | IntCC::UnsignedGreaterThan)
        )
        && func.dfg.resolve_aliases(y) == cnt.bound
        && let Some(k) = iv_add_k(func, cnt.iv, x)
        && k < 0
        && iconst(func, cnt.iv0).is_some_and(|v0| v0.checked_add(k).is_some_and(|s| s >= 0))
    {
        return true;
    }
    // An `icmp` guard is implied by the stay test only when the test runs
    // before the body each iteration.
    if cnt.post_tested {
        return false;
    }
    let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
        return false;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [x, y],
    } = func.dfg.insts[ci]
    else {
        return false;
    };
    if cond != cnt.cc
        || func.dfg.resolve_aliases(x) != cnt.x
        || func.dfg.resolve_aliases(y) != cnt.y
    {
        return false;
    }
    // The cold edge fires iff the in-body cond differs from the stay value.
    e.slot == usize::from(cnt.stay_true)
}

/// When a diverging guard can't be proven dead outright, `ult(iv, lim)`-style
/// guards (cold edge on the false side, iv compared at the same test point)
/// still admit the fast path under the runtime check `bound <=u lim`: the iv
/// rises monotonically and every stored index stays below `bound`, hence below
/// `lim`. Works for any bound relationship (e.g. rustc's `min` trip counts).
///
/// Affine index expressions generalize this: `ult(iv + k, lim)` needs
/// `bound + k <=u lim`, `ult(iv - k, lim)` additionally needs `iv0 >=u k`
/// so the offset can't wrap, and a descending `ult(c - iv, lim)` needs the
/// entry-side value `c - iv0 <u lim` plus `bound - 1 <=u c` so it can't
/// wrap mid-loop. Returns `false` when the guard isn't an affine `ult`
/// against an invariant limit; otherwise pushes the runtime predicates.
pub fn guard_pred(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    cnt: &Count,
    e: Edge,
    out: &mut Vec<Pred>,
) -> bool {
    if !deadend(func, edge_dest(func, e)) {
        return false;
    }
    let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
        return false;
    };
    let c = func.dfg.resolve_aliases(arg);
    let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
        return false;
    };
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond,
        args: [x, y],
    } = func.dfg.insts[ci]
    else {
        return false;
    };
    if cond != IntCC::UnsignedLessThan || e.slot != 1 {
        return false;
    }
    let Some(lim) = outv(func, info, kinds, y) else {
        return false;
    };
    let xr = func.dfg.resolve_aliases(x);
    if xr == cnt.x {
        out.push(Pred::Cmp(
            IntCC::UnsignedLessThanOrEqual,
            Ins::Val(cnt.bound),
            Ins::Val(lim),
        ));
        return true;
    }
    if cnt.step <= 0 || cnt.base.is_some() {
        return false;
    }
    // `iv + k` / `iv - k` against an invariant limit.
    if let Some(k) = iv_add_k(func, cnt.iv, x) {
        if k == 0 {
            // The same index as the stay test, compared at a different
            // bound: `bound <=u lim`.
            out.push(Pred::Cmp(
                IntCC::UnsignedLessThanOrEqual,
                Ins::Val(cnt.bound),
                Ins::Val(lim),
            ));
        } else if k > 0 {
            // Largest checked index is `bound-1+k`; `lim - k` saturates to
            // keep the compare honest when `lim < k`.
            out.push(Pred::Cmp(
                IntCC::UnsignedLessThanOrEqual,
                Ins::Val(cnt.bound),
                Ins::SatSub(Box::new(Ins::Val(lim)), Box::new(Ins::K(k))),
            ));
            // A post-tested loop runs its body once with `iv0` before any
            // stay test — cover that check too.
            if cnt.post_tested {
                out.push(Pred::Cmp(
                    IntCC::UnsignedLessThan,
                    Ins::Add(Box::new(Ins::Val(cnt.iv0)), Box::new(Ins::K(k))),
                    Ins::Val(lim),
                ));
            }
        } else {
            // `iv - |k|`: largest is `bound-1-|k|`, so `satsub(bound,|k|)
            // <= lim` covers the range; the sub itself must not wrap, so
            // `iv >= |k|` on every iteration — i.e. `iv0 >= |k|` (step > 0).
            let Some(nk) = k.checked_neg() else {
                return false;
            };
            if iconst(func, cnt.iv0).is_none_or(|v0| v0.checked_add(k).is_none_or(|s| s < 0)) {
                out.push(Pred::Cmp(
                    IntCC::UnsignedGreaterThanOrEqual,
                    Ins::Val(cnt.iv0),
                    Ins::K(nk),
                ));
            }
            out.push(Pred::Cmp(
                IntCC::UnsignedLessThanOrEqual,
                Ins::SatSub(Box::new(Ins::Val(cnt.bound)), Box::new(Ins::K(nk))),
                Ins::Val(lim),
            ));
            // Same post-tested first-iteration cover as above; the iv0 >=
            // |k| pred already emitted (or statically true) rules out wrap.
            if cnt.post_tested {
                out.push(Pred::Cmp(
                    IntCC::UnsignedLessThan,
                    Ins::Sub(Box::new(Ins::Val(cnt.iv0)), Box::new(Ins::K(nk))),
                    Ins::Val(lim),
                ));
            }
        }
        return true;
    }
    // `c - iv` against an invariant limit (descending index, e.g.
    // `a[m - i]`): the largest index is `c - iv0`; no wrap needs every
    // in-body `iv <= c`, implied by `bound - 1 <=u c` (saturated).
    let ValueDef::Result(xi, _) = func.dfg.value_def(x) else {
        return false;
    };
    if let InstructionData::Binary {
        opcode: Opcode::Isub,
        args: [a, b],
    } = func.dfg.insts[xi]
        && func.dfg.resolve_aliases(b) == cnt.iv
        && let Some(cv) = outv(func, info, kinds, a)
    {
        out.push(Pred::Cmp(
            IntCC::UnsignedLessThanOrEqual,
            Ins::SatSub(Box::new(Ins::Val(cnt.bound)), Box::new(Ins::K(1))),
            Ins::Val(cv),
        ));
        out.push(Pred::Cmp(
            IntCC::UnsignedLessThan,
            Ins::Sub(Box::new(Ins::Val(cv)), Box::new(Ins::Val(cnt.iv0))),
            Ins::Val(lim),
        ));
        return true;
    }
    false
}

/// `base + iv0*K` as a plan expression.
pub fn start_expr(iv0: Value, base: Value, k: i64) -> Ins {
    Ins::Add(
        Box::new(Ins::Val(base)),
        Box::new(Ins::Mul(Box::new(Ins::Val(iv0)), Box::new(Ins::K(k)))),
    )
}

/// Element count for an index induction (`iv` counts, address = base+iv*K).
/// `ne` needs `step == 1`; `ult` divides the saturated difference.
pub fn trips_idx(cnt: &Count) -> Option<(Ins, Vec<Pred>)> {
    let iv0 = || match cnt.base {
        Some(b) => Ins::Add(Box::new(Ins::Val(b)), Box::new(Ins::Val(cnt.iv0))),
        None => Ins::Val(cnt.iv0),
    };
    let n = || Ins::Val(cnt.bound);
    let base_ult_pred = || {
        if cnt.base.is_some() && cnt.step > 1 {
            vec![Pred::Cmp(
                IntCC::UnsignedLessThanOrEqual,
                n(),
                Ins::K(-cnt.step),
            )]
        } else {
            Vec::new()
        }
    };
    match (cnt.stay, cnt.post_tested, cnt.on_next) {
        // `while iv < n`: count = ceil(sat(n - iv0) / step).
        (IntCC::UnsignedLessThan, false, false) => {
            let diff = Ins::SatSub(Box::new(n()), Box::new(iv0()));
            let count = if cnt.step == 1 {
                diff
            } else {
                Ins::Div(
                    Box::new(Ins::Add(Box::new(diff), Box::new(Ins::K(cnt.step - 1)))),
                    Box::new(Ins::K(cnt.step)),
                )
            };
            Some((count, base_ult_pred()))
        }
        // do-while `iv+step < n`: count = ceil((n - iv0)/step), guarded
        // `iv0 < n` (the body runs at least once even when it isn't).
        (IntCC::UnsignedLessThan, true, true) => {
            let diff = Ins::Sub(Box::new(n()), Box::new(iv0()));
            let count = if cnt.step == 1 {
                diff
            } else {
                Ins::Div(
                    Box::new(Ins::Add(Box::new(diff), Box::new(Ins::K(cnt.step - 1)))),
                    Box::new(Ins::K(cnt.step)),
                )
            };
            let mut ps = vec![Pred::Cmp(IntCC::UnsignedLessThan, iv0(), n())];
            ps.extend(base_ult_pred());
            Some((count, ps))
        }
        // `while iv != n`: count = n - iv0, guarded `iv0 <= n` (pre).
        (IntCC::NotEqual, false, false) if cnt.step == 1 => Some((
            Ins::Sub(Box::new(n()), Box::new(iv0())),
            vec![Pred::Cmp(IntCC::UnsignedLessThanOrEqual, iv0(), n())],
        )),
        // do-while `iv+1 != n`: count = n - iv0, guarded `iv0 < n`.
        (IntCC::NotEqual, true, true) if cnt.step == 1 => Some((
            Ins::Sub(Box::new(n()), Box::new(iv0())),
            vec![Pred::Cmp(IntCC::UnsignedLessThan, iv0(), n())],
        )),
        // do-while `iv != n` (test on current): count = n - iv0 + 1.
        (IntCC::NotEqual, true, false) if cnt.step == 1 => {
            let mut ps = vec![Pred::Cmp(IntCC::UnsignedLessThanOrEqual, iv0(), n())];
            if cnt.base.is_some() {
                ps.push(Pred::Cmp(
                    IntCC::UnsignedLessThan,
                    Ins::Sub(Box::new(n()), Box::new(iv0())),
                    Ins::K(-1),
                ));
            }
            Some((
                Ins::Add(
                    Box::new(Ins::Sub(Box::new(n()), Box::new(iv0()))),
                    Box::new(Ins::K(1)),
                ),
                ps,
            ))
        }
        // do-while `iv < n` on the current iv: the exiting body is the
        // first with `iv >= n`, so count = ceil(sat(n - iv0)/step) + 1
        // (saturating keeps iv0 >= n at exactly one iteration — the
        // post-tested body always runs at least once).
        (IntCC::UnsignedLessThan, true, false) => {
            let diff = Ins::SatSub(Box::new(n()), Box::new(iv0()));
            let count = if cnt.step == 1 {
                diff
            } else {
                Ins::Div(
                    Box::new(Ins::Add(Box::new(diff), Box::new(Ins::K(cnt.step - 1)))),
                    Box::new(Ins::K(cnt.step)),
                )
            };
            Some((
                Ins::Add(Box::new(count), Box::new(Ins::K(1))),
                base_ult_pred(),
            ))
        }
        // do-while `iv+step >= bound` counting down (`step < 0`): the iv
        // descends to `bound-1` and exits — count = iv0 - bound + 1.
        // Wrap arithmetic is the true count when `iv0 < bound`: the loop
        // itself wraps through u64::MAX to reach `bound-1`, and every
        // consumer of `iters` is affine mod 2^64, matching it.
        (IntCC::UnsignedGreaterThanOrEqual, true, true) if cnt.step < 0 && cnt.base.is_none() => {
            Some((
                Ins::Add(
                    Box::new(Ins::Sub(Box::new(iv0()), Box::new(n()))),
                    Box::new(Ins::K(1)),
                ),
                Vec::new(),
            ))
        }
        _ => None,
    }
}

/// Pointer-form count for `p` stepping `size` bytes; len is already bytes.
pub fn trips_ptr(cnt: &Count, size: i64) -> Option<(Ins, Vec<Pred>)> {
    if size <= 0 || (size & (size - 1)) != 0 {
        return None;
    }
    let p0 = || match cnt.base {
        Some(b) => Ins::Add(Box::new(Ins::Val(b)), Box::new(Ins::Val(cnt.iv0))),
        None => Ins::Val(cnt.iv0),
    };
    let end = || Ins::Val(cnt.bound);
    let diff = || Ins::Sub(Box::new(end()), Box::new(p0()));
    let base_ult_pred = || {
        if cnt.base.is_some() {
            vec![Pred::Cmp(
                IntCC::UnsignedLessThanOrEqual,
                end(),
                Ins::K(-size),
            )]
        } else {
            Vec::new()
        }
    };
    match (cnt.stay, cnt.post_tested, cnt.on_next) {
        // `while p < end`: len = round_up(sat(end - p0), size).
        (IntCC::UnsignedLessThan, false, false) => Some((
            Ins::And(
                Box::new(Ins::Add(
                    Box::new(Ins::SatSub(Box::new(end()), Box::new(p0()))),
                    Box::new(Ins::K(size - 1)),
                )),
                Box::new(Ins::K(!(size - 1))),
            ),
            base_ult_pred(),
        )),
        // `while p != end`: len = end - p0, ordered and divisible.
        (IntCC::NotEqual, false, false) => Some((
            diff(),
            vec![
                Pred::Cmp(IntCC::UnsignedGreaterThanOrEqual, end(), p0()),
                Pred::Aligned(diff(), size),
            ],
        )),
        // do-while `p+size != end`: same, but p0 == end spins forever.
        (IntCC::NotEqual, true, true) => Some((
            diff(),
            vec![
                Pred::Cmp(IntCC::UnsignedGreaterThan, end(), p0()),
                Pred::Aligned(diff(), size),
            ],
        )),
        // do-while `p != end` (current ptr): one extra store after reaching it.
        (IntCC::NotEqual, true, false) => {
            let mut ps = vec![
                Pred::Cmp(IntCC::UnsignedGreaterThanOrEqual, end(), p0()),
                Pred::Aligned(diff(), size),
            ];
            if cnt.base.is_some() {
                ps.push(Pred::Cmp(
                    IntCC::UnsignedLessThan,
                    diff(),
                    Ins::K(-size),
                ));
            }
            Some((Ins::Add(Box::new(diff()), Box::new(Ins::K(size))), ps))
        }
        // do-while `p < end` on the current ptr: same as the pre-test form
        // plus one extra step for the body that runs with `p >= end`.
        (IntCC::UnsignedLessThan, true, false) => Some((
            Ins::Add(
                Box::new(Ins::And(
                    Box::new(Ins::Add(
                        Box::new(Ins::SatSub(Box::new(end()), Box::new(p0()))),
                        Box::new(Ins::K(size - 1)),
                    )),
                    Box::new(Ins::K(!(size - 1))),
                )),
                Box::new(Ins::K(size)),
            ),
            base_ult_pred(),
        )),
        _ => None,
    }
}

/// The affine destination `dst0` + byte `len` + guards for one loop, or None.
pub fn plan(
    func: &Function,
    ps: &VMap<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    noalias: &FxHashSet<Value>,
) -> Option<Plan> {
    plan_with(func, ps, cfg, dt, la, lp, noalias, None, passthru_on())
}

pub fn plan_with(
    func: &Function,
    ps: &VMap<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
    noalias: &FxHashSet<Value>,
    vfacts: Option<&crate::vfacts::VFacts>,
    passthru: bool,
) -> Option<Plan> {
    let info = gather(func, cfg, dt, la, lp)?;
    let kinds = param_kinds_pt(func, &info, passthru);
    // Collect the store, any load, and reject everything else that is not a
    // speculatable side-effect-free instruction or a plain branch. Trap-
    // terminating dead ends (bounds-check panics) are skipped here and must
    // still be proven unreachable via `guard_dead` below.
    let mut store: Option<Inst> = None;
    let mut load: Option<Inst> = None;
    for &b in &info.body {
        if body_deadend(func, &info, b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator() {
                if !matches!(op, Opcode::Jump | Opcode::Brif) {
                    return None;
                }
                continue;
            }
            if store_parts(func, i).is_some() {
                if store.is_some() {
                    return None;
                }
                store = Some(i);
                continue;
            }
            if matches!(
                func.dfg.insts[i],
                InstructionData::Load {
                    opcode: Opcode::Load,
                    ..
                }
            ) && loadfwd::notrap(func, i)
            {
                if load.is_some() {
                    return None;
                }
                load = Some(i);
                continue;
            }
            if func.dfg.inst_results(i).is_empty()
                || op.can_trap()
                || op.can_load()
                || op.can_store()
                || op.is_call()
                || op.other_side_effects()
            {
                return None;
            }
        }
    }
    let Some(s) = store else {
        why!("no unique store: {:?}", la.loop_header(lp));
    };
    let Some((val, addr, size)) = store_parts(func, s) else {
        why!("store shape: {:?}", la.loop_header(lp));
    };
    // The store must run on every iteration: it must dominate every latch,
    // otherwise a conditionally-executed store becomes a full-range
    // memset/memcpy. A load feeding the store transitively dominates the
    // latches too; a load that does not is unobservable once the loop is
    // replaced.
    for &l in &info.latches {
        if !dt.try_dominates(s, l.inst, &func.layout) {
            why!("conditional store: {:?}", la.loop_header(lp));
        }
    }
    // Find the exit edge that gives a usable count; every other exit must be
    // a provably-dead guard or yield a runtime bound check for the fast path.
    let (exit, cnt, extra) = info
        .exits
        .iter()
        .find_map(|&e| {
            let c = count(func, dt, &info, &kinds, e, s, false)?;
            let mut ps = Vec::new();
            for &e2 in &info.exits {
                if e2 == e {
                    continue;
                }
                if !guard_dead(func, &c, e2) && !guard_pred(func, &info, &kinds, &c, e2, &mut ps) {
                    return None;
                }
            }
            Some((e, c, ps))
        })
        .or_else(|| {
            if pliron_cfg::tracing_on() && tracing::enabled!(target: "pliron::loopidiom", tracing::Level::DEBUG) {
                if pliron_cfg::tracing_on() { tracing::debug!(target: "pliron::loopidiom", "idiom bail: count/guards {:?}", la.loop_header(lp)) };
            }
            None
        })?;
    // An address affine to the loop: a header param stepping `size` bytes, or
    // `base + iv*K` on the counted iv. Returns the expression plus the
    // outside-the-loop base value (for alias roots).
    let affine = |func: &Function, a: Value| -> Option<(Ins, Value)> {
        let a = func.dfg.resolve_aliases(a);
        let params = func.dfg.block_params(info.h).to_vec();
        for (j, &p) in params.iter().enumerate() {
            if a == p {
                return match kinds[j] {
                    Param::Step(s) if s == size => {
                        Some((Ins::Val(info.entry_args[j]), info.entry_args[j]))
                    }
                    _ => None,
                };
            }
        }
        if let Some((base, k)) = scaled_addr(func, cnt.iv, a)
            && k * cnt.step == size
        {
            let base = outv(func, &info, &kinds, base)?;
            return Some((start_expr(cnt.iv0, base, k), base));
        }
        // `base + p*K` on another param stepping in lockstep with the
        // count (a `mintrip` pre-loop counts with its own `j`; the fill's
        // address still indexes by `len`).
        for (j, &p) in params.iter().enumerate() {
            let Param::Step(sj) = kinds[j] else { continue };
            if let Some((base, k)) = scaled_addr(func, p, a)
                && k * sj == size
            {
                let base = outv(func, &info, &kinds, base)?;
                return Some((start_expr(info.entry_args[j], base, k), base));
            }
        }
        None
    };
    let Some((dst0, dbase)) = affine(func, addr) else {
        why!("dst affine: {:?}", la.loop_header(lp));
    };
    // Byte length comes from the exit test: when the counted iv is itself a
    // byte-stepping pointer the difference is already bytes.
    let iv_is_addr = func.dfg.resolve_aliases(addr) == cnt.iv
        || load.is_some_and(|l| {
            matches!(func.dfg.insts[l], InstructionData::Load { arg, .. } if func.dfg.resolve_aliases(arg) == cnt.iv)
        })
        || (cnt.base.is_some() && cnt.step == size);
    let (len, mut preds) = if iv_is_addr {
        let Some((len, mut preds)) = trips_ptr(&cnt, size) else {
            why!("trips_ptr: {:?}", la.loop_header(lp));
        };
        if cnt.base.is_none()
            && crate::env_is("PLIRON_LOOPIDIOM_NUW", "1")
            && let Some(vf) = vfacts
            && let Some([a, b]) = vf.gep_nuw_iadd_args(func, cnt.bound)
        {
            let iv0 = func.dfg.resolve_aliases(cnt.iv0);
            let ar = func.dfg.resolve_aliases(a);
            let br = func.dfg.resolve_aliases(b);
            let other = if ar == iv0 {
                Some(br)
            } else if br == iv0 {
                Some(ar)
            } else {
                None
            };
            if let Some(off) = other {
                // `gep nuw` guarantees `cnt.iv0 + off` does not wrap unsigned,
                // so `cnt.bound >=u cnt.iv0` holds unconditionally.
                preds.retain(|pr| {
                    !matches!(
                        pr,
                        Pred::Cmp(
                            IntCC::UnsignedGreaterThanOrEqual,
                            Ins::Val(hi),
                            Ins::Val(lo),
                        ) if *hi == cnt.bound && *lo == cnt.iv0
                    )
                });
                let aligned = iconst(func, off).is_some_and(|k| k >= 0 && k % size == 0)
                    || matches!(
                        func.dfg.value_def(off),
                        ValueDef::Result(oi, 0)
                            if match func.dfg.insts[oi] {
                                InstructionData::Binary {
                                    opcode: Opcode::Imul,
                                    args: [x, y],
                                } => iconst(func, x).is_some_and(|k| k >= 0 && k % size == 0)
                                    || iconst(func, y).is_some_and(|k| k >= 0 && k % size == 0),
                                InstructionData::Binary {
                                    opcode: Opcode::Iadd,
                                    args: [x, y],
                                } => size == 2
                                    && func.dfg.resolve_aliases(x) == func.dfg.resolve_aliases(y),
                                InstructionData::Binary {
                                    opcode: Opcode::Ishl,
                                    args: [_, s],
                                } => size > 0
                                    && (size as u64).is_power_of_two()
                                    && iconst(func, s)
                                        .is_some_and(|k| k >= 0 && k >= size.trailing_zeros() as i64),
                                _ => false,
                            }
                    );
                if aligned {
                    preds.retain(|pr| !matches!(pr, Pred::Aligned(_, s) if *s == size));
                }
            }
        }
        (len, preds)
    } else {
        let Some((count, preds)) = trips_idx(&cnt) else {
            why!("trips_idx: {:?}", la.loop_header(lp));
        };
        (Ins::Mul(Box::new(count), Box::new(Ins::K(size))), preds)
    };
    preds.extend(extra);
    // Exit block arguments must all be loop-invariant.
    let exit_args: Option<Vec<Value>> = edge_args(func, exit)
        .iter()
        .map(|&v| outv(func, &info, &kinds, v))
        .collect();
    let Some(exit_args) = exit_args else {
        why!("exit args: {:?}", la.loop_header(lp));
    };
    // No value defined in the loop may be used outside it, except in the
    // proven-dead guard blocks (their only incoming edges can't execute).
    let dead: FxHashSet<Block> = info
        .exits
        .iter()
        .filter(|&&e| e != exit)
        .map(|&e| edge_dest(func, e))
        .collect();
    let defs: FxHashSet<Value> = info
        .body
        .iter()
        .flat_map(|&b| {
            func.dfg
                .block_params(b)
                .iter()
                .copied()
                .chain(
                    func.layout
                        .block_insts(b)
                        .flat_map(|i| func.dfg.inst_results(i).iter().copied()),
                )
                .collect::<Vec<Value>>()
        })
        .map(|v| func.dfg.resolve_aliases(v))
        .collect();
    let mut inv_map: Vec<(Value, Value)> = Vec::new();
    let mut inv_fix: Vec<Inst> = Vec::new();
    let mut defs = defs;
    if passthru {
        for (i, &hp) in func.dfg.block_params(info.h).iter().enumerate() {
            if matches!(kinds.get(i), Some(Param::Inv))
                && let Some(&ev) = info.entry_args.get(i)
            {
                defs.remove(&hp);
                inv_map.push((hp, ev));
            }
        }
    }
    for b in func.layout.blocks() {
        if info.body.contains(&b) || dead.contains(&b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            if func
                .dfg
                .inst_values(i)
                .any(|v| defs.contains(&func.dfg.resolve_aliases(v)))
            {
                why!("loop def escapes: {:?}", la.loop_header(lp));
            }
            if !inv_map.is_empty()
                && func.dfg.inst_values(i).any(|v| {
                    let v = func.dfg.resolve_aliases(v);
                    inv_map.iter().any(|&(hp, _)| hp == v)
                })
            {
                inv_fix.push(i);
            }
            let t = func.layout.last_inst(b).unwrap_or(i);
            for bc in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc
                    .args(&func.dfg.value_lists)
                    .any(|a| matches!(a, BlockArg::Value(v) if defs.contains(&func.dfg.resolve_aliases(v))))
                {
                    why!("loop def in edge arg: {:?}", la.loop_header(lp));
                }
            }
        }
    }
    let fill;
    let src;
    if let Some(b) = fill_byte(func, val) {
        src = None;
        fill = Some(match b {
            Some(v) => {
                // The fill byte must be materializable before the loop.
                Fill::V(outv(func, &info, &kinds, v)?)
            }
            None => Fill::C(iconst(func, val)? & 0xff),
        });
    } else {
        // Copy form: one `notrap` load of the same element size at the same
        // stride, stored value is the loaded value, roots provably disjoint.
        fill = None;
        let l = load?;
        let InstructionData::Load {
            arg: laddr, offset, ..
        } = func.dfg.insts[l]
        else {
            return None;
        };
        if i32::from(offset) != 0
            || !loadfwd::notrap(func, l)
            || func.dfg.resolve_aliases(func.dfg.first_result(l)) != val
            || func.dfg.value_type(func.dfg.first_result(l)).bytes() as i64 != size
        {
            return None;
        }
        let Some((s0, sbase)) = affine(func, laddr) else {
            why!("src affine: {:?}", la.loop_header(lp));
        };
        // Disjointness on the entry-side base values: stack slots differ, or
        // either base resolves to a rustc-`noalias` param (its pointee
        // aliases nothing else accessed in the function). Otherwise version
        // the loop under a runtime overlap check (LLVM-style alias
        // predicates) — `isolated` itself is stricter than needed here since
        // it also guards load-forwarding, which drops roots whose pointers
        // are offset by dynamic amounts.
        let (sr, _) = loadfwd::norm_root(func, ps, noalias, sbase);
        let (dr, _) = loadfwd::norm_root(func, ps, noalias, dbase);
        let na = |r: Root| matches!(r, Root::V(v) if noalias.contains(&v));
        let proven = match (sr, dr) {
            (Root::S(a), Root::S(b)) => a != b,
            // A lone `noalias` is no proof: the other side could be a pointer
            // derived from it. Two distinct `noalias` params can't be based
            // on each other, and nothing derived can address a stack slot.
            _ => {
                sr != dr
                    && ((na(sr) && (na(dr) || matches!(dr, Root::S(_))))
                        || (na(dr) && matches!(sr, Root::S(_))))
            }
        };
        if !proven {
            preds.push(Pred::Disjoint);
        }
        src = Some(s0);
    }
    Some(Plan {
        entry: info.entry,
        h: info.h,
        entry_args: info.entry_args,
        exit_dest: edge_dest(func, exit),
        exit_args,
        preds,
        dst: dst0,
        len,
        src,
        fill,
        inv_fix,
        inv_map,
    })
}

/// `memset`/`memcpy` as a `LibCall` import of `func`.
pub fn libcall(
    func: &mut Function,
    tcfg: cranelift_codegen::isa::TargetFrontendConfig,
    lc: LibCall,
) -> FuncRef {
    let pt = tcfg.pointer_type();
    let mut sig = Signature::new(tcfg.default_call_conv);
    let argt = match lc {
        LibCall::Memset => vec![pt, types::I32, pt],
        _ => vec![pt, pt, pt],
    };
    sig.params = argt.into_iter().map(AbiParam::new).collect();
    sig.returns.push(AbiParam::new(pt));
    let sr = func.import_signature(sig);
    func.import_function(ExtFuncData {
        name: ExternalName::LibCall(lc),
        signature: sr,
        colocated: false,
        patchable: false,
    })
}

/// Rewrite `p`: route the entry edge through a check block running `preds`,
/// emit the libcall on success and keep the loop as the fallback path.
pub fn apply(func: &mut Function, p: &Plan, tcfg: cranelift_codegen::isa::TargetFrontendConfig) {
    for &i in &p.inv_fix {
        // Each operand (as written, alias or not) that resolves to an
        // invariant header param, and its replacement.
        let subst: Vec<(Value, Value)> = func
            .dfg
            .inst_values(i)
            .filter_map(|v| {
                let r = func.dfg.resolve_aliases(v);
                p.inv_map.iter().find(|&&(hp, _)| hp == r).map(|&(_, ev)| (v, ev))
            })
            .collect();
        func.dfg.map_inst_values(i, |v| {
            subst.iter().find(|&&(w, _)| w == v).map_or(v, |&(_, ev)| ev)
        });
    }
    let pblock = func.layout.inst_block(p.entry.inst).unwrap();
    let nb = func.dfg.make_block();
    func.layout.insert_block_after(nb, pblock);
    // Redirect the entry edge to `nb`.
    {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[p.entry.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[p.entry.slot];
        *bc = BlockCall::new(nb, core::iter::empty(), &mut dfg.value_lists);
    }
    let pty = tcfg.pointer_type();
    let mut pos = FuncCursor::new(func).at_bottom(nb);
    let emit_call = |pos: &mut FuncCursor| {
        let dst = emit(pos, pty, &p.dst);
        let len = emit(pos, pty, &p.len);
        let exit_args: Vec<BlockArg> = p.exit_args.iter().map(|&v| BlockArg::Value(v)).collect();
        match (p.fill, &p.src) {
            (Some(fill), None) => {
                let f = libcall(pos.func, tcfg, LibCall::Memset);
                let byte = match fill {
                    Fill::C(c) => pos.ins().iconst(types::I32, c),
                    Fill::V(v) => {
                        if pos.func.dfg.value_type(v) == types::I32 {
                            v
                        } else {
                            pos.ins().uextend(types::I32, v)
                        }
                    }
                };
                pos.ins().call(f, &[dst, byte, len]);
            }
            (None, Some(src)) => {
                let f = libcall(pos.func, tcfg, LibCall::Memcpy);
                let src = emit(pos, pty, src);
                pos.ins().call(f, &[dst, src, len]);
            }
            _ => unreachable!(),
        }
        pos.ins().jump(p.exit_dest, &exit_args);
    };
    if p.preds.is_empty() {
        emit_call(&mut pos);
        return;
    }
    let mb = pos.func.dfg.make_block();
    pos.func.layout.insert_block_after(mb, nb);
    // Emit guards: all must hold to take the fast path.
    let mut ok: Option<Value> = None;
    for pr in &p.preds {
        let c = match pr {
            Pred::Cmp(cc, a, b) => {
                let (a, b) = (emit(&mut pos, pty, a), emit(&mut pos, pty, b));
                pos.ins().icmp(*cc, a, b)
            }
            Pred::Aligned(a, size) => {
                let m = emit(&mut pos, pty, a);
                let k = pos.ins().iconst(pty, size - 1);
                let r = pos.ins().band(m, k);
                let z = pos.ins().iconst(pty, 0);
                pos.ins().icmp(IntCC::Equal, r, z)
            }
            Pred::Disjoint => {
                let dlo = emit(&mut pos, pty, &p.dst);
                let l1 = emit(&mut pos, pty, &p.len);
                let dhi = pos.ins().iadd(dlo, l1);
                let slo = emit(&mut pos, pty, p.src.as_ref().unwrap());
                let l2 = emit(&mut pos, pty, &p.len);
                let shi = pos.ins().iadd(slo, l2);
                // Neither interval may wrap, then one must end before the
                // other begins.
                let c1 = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, dlo, dhi);
                let c2 = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, slo, shi);
                let a = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, dhi, slo);
                let b = pos.ins().icmp(IntCC::UnsignedLessThanOrEqual, shi, dlo);
                let ab = pos.ins().bor(a, b);
                let nw = pos.ins().band(c1, c2);
                pos.ins().band(nw, ab)
            }
        };
        ok = Some(match ok {
            None => c,
            Some(o) => pos.ins().band(o, c),
        });
    }
    let ok = ok.unwrap();
    let h_args: Vec<BlockArg> = p.entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
    pos.ins().brif(ok, mb, &[], p.h, &h_args);
    let mut pos = FuncCursor::new(func).at_bottom(mb);
    emit_call(&mut pos);
}

/// A counted loop whose body is pure computation: every inst is removable
/// (no memory, calls, traps, or other side effects) and every exit is
/// either the provable count exit or an already-dead guard edge. Skipping
/// the loop is then just computing the exit values from the trip count —
/// route the entry through a check block that verifies the trips' preds
/// and jumps to the exit with them, else falls back to the loop.
struct DeadPlan {
    entry: Edge,
    h: Block,
    entry_args: Vec<Value>,
    exit_dest: Block,
    exit_args: Vec<Ins>,
    /// Loop-defined values read by `exit_dest` directly (SSA uses rather
    /// than edge args): each becomes an appended `exit_dest` param that
    /// loop-side edges bind to the original value and the fast edge binds
    /// to the closed form. This is how a licm-promoted loop's exit store
    /// (`store acc` just past the loop) survives deletion.
    escapes: Vec<(Value, Ins)>,
    /// Same-address RMW chains (`*p += K` per iteration) the loop performs:
    /// the fast path emits one load, the closed form, one store per loc.
    /// Emitted only when `iters` provably ≥ 1 (post-tested counts).
    iters: Ins,
    rmw: Vec<RmwLoc>,
    preds: Vec<Pred>,
}

/// How a stored value relates to the location's current contents.
pub enum RmwDelta {
    /// `st(ld)` — contents unchanged.
    Keep,
    /// `st(ld + d)` or `st(d + ld)`: final = `init + d * iters`.
    Add(Ins),
    /// `st(ld - d)`: final = `init - d * iters`.
    Sub(Ins),
    /// `st(v)`, `v` invariant: final = `v`.
    Set(Ins),
}

/// One invariant-address location the loop RMWs every iteration.
struct RmwLoc {
    ty: Type,
    /// Address root: an emitted expression, or a stack slot.
    addr: RmwAddr,
    offset: i32,
    load_flags: MemFlagsData,
    store_flags: MemFlagsData,
    delta: RmwDelta,
}

enum RmwAddr {
    V(Ins),
    S(StackSlot),
}

/// Exit-edge arg `v` as an `Ins` over the entry args and `itb` — the trip
/// count less one for post-tested loops, since a header param `i` reads
/// `entry_i + itb*step_i` in the exiting iteration (pre-tested exits
/// evaluate params after the last update, so `itb` is `iters` there).
/// Anything else must be a loop-invariant value or foldable arithmetic.
fn arg_ins(
    func: &Function,
    info: &Info,
    kinds: &[Param],
    itb: &Ins,
    fwd: &FxHashMap<Value, Ins>,
    loadable: &FxHashSet<Inst>,
    v: Value,
    depth: u32,
) -> Option<Ins> {
    if depth > 8 {
        return None;
    }
    let v = func.dfg.resolve_aliases(v);
    if let Some(ins) = fwd.get(&v) {
        return Some(ins.clone());
    }
    if let ValueDef::Param(b, i) = func.dfg.value_def(v) {
        return if b == info.h {
            match kinds[i] {
                Param::Inv => Some(Ins::Val(info.entry_args[i])),
                Param::Step(s) => Some(Ins::Add(
                    Box::new(Ins::Val(info.entry_args[i])),
                    Box::new(Ins::Mul(Box::new(itb.clone()), Box::new(Ins::K(s)))),
                )),
                Param::Other => None,
            }
        } else if info.body.contains(&b) {
            // A param of a loop-internal block has no closed form — the
            // emitted `Ins::Val` would dangle on the fast path.
            None
        } else {
            Some(Ins::Val(v))
        };
    }
    if let Some(k) = iconst(func, v) {
        return Some(Ins::K(k));
    }
    let ValueDef::Result(i, _) = func.dfg.value_def(v) else {
        return None;
    };
    if !func
        .layout
        .inst_block(i)
        .is_some_and(|b| info.body.contains(&b))
    {
        return Some(Ins::Val(v));
    }
    // A `loadable` in-loop load's exit-iteration read is one load on the
    // fast path, emitted after the folded stores.
    if let InstructionData::Load { arg, offset, .. } = func.dfg.insts[i]
        && loadable.contains(&i)
    {
        let a = outv(func, info, kinds, func.dfg.resolve_aliases(arg))?;
        let ty = func.dfg.value_type(func.dfg.first_result(i));
        let flags = func.dfg.insts[i]
            .memflags_data(&func.dfg)
            .unwrap_or_else(MemFlagsData::new);
        return Some(Ins::Load(a, i32::from(offset), ty, flags));
    }
    let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
        return None;
    };
    let (a, b) = (
        arg_ins(func, info, kinds, itb, fwd, loadable, args[0], depth + 1)?,
        arg_ins(func, info, kinds, itb, fwd, loadable, args[1], depth + 1)?,
    );
    Some(match opcode {
        Opcode::Iadd => Ins::Add(Box::new(a), Box::new(b)),
        Opcode::Isub => Ins::Sub(Box::new(a), Box::new(b)),
        Opcode::Imul => Ins::Mul(Box::new(a), Box::new(b)),
        Opcode::Band => Ins::And(Box::new(a), Box::new(b)),
        _ => return None,
    })
}

/// Exit edge `e` is never taken when its `brif` condition is loop-invariant
/// and the fast path requires the value that keeps control in the loop.
/// This is a one-branch slice of loop unswitching: an invariant guard such
/// as rustc's `0 < len` bounds check is the same test on every iteration,
/// so requiring it once up front makes the edge provably dead.
fn inv_guard_pred(func: &Function, info: &Info, kinds: &[Param], e: Edge) -> Option<Pred> {
    let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
        return None;
    };
    let c = outv(func, info, kinds, func.dfg.resolve_aliases(arg))?;
    // `brif c, then, else`: the exit edge fires on `slot==0` iff `c != 0`,
    // on `slot==1` iff `c == 0`. Staying in the loop needs the complement.
    let cc = if e.slot == 1 {
        IntCC::NotEqual
    } else {
        IntCC::Equal
    };
    Some(Pred::Cmp(cc, Ins::Val(c), Ins::K(0)))
}

/// Classify `loads`/`stores` as per-location same-address RMW chains:
/// every access touches an invariant address, each location has at most
/// one store, byte ranges on a shared root don't overlap, distinct roots
/// are only stack slots (a param root may alias another param's pointee),
/// and each store's value is `ld`, `ld ± inv`, or an invariant. Returns
/// None when the shape doesn't fit — the loop stays undeleted.
fn rmw_locs(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    dt: &DominatorTree,
    info: &Info,
    kinds: &[Param],
    itb: &Ins,
    set_iv: bool,
    loads: &[Inst],
    stores: &[Inst],
) -> Option<Vec<RmwLoc>> {
    // (root, byte offset) -> (ty, byte width, load insts, store inst)
    let mut groups: FxHashMap<(Root, i64), (Type, i64, Vec<Inst>, Option<Inst>)> =
        FxHashMap::default();
    for &i in loads {
        let InstructionData::Load { arg, offset, .. } = func.dfg.insts[i] else {
            return None;
        };
        let ty = func.dfg.value_type(func.dfg.first_result(i));
        let (r, o) = loadfwd::norm_root(func, ps, na, arg);
        let o = o.wrapping_add(i64::from(i32::from(offset)));
        let e = groups
            .entry((r, o))
            .or_insert((ty, i64::from(ty.bytes()), Vec::new(), None));
        if e.0 != ty {
            return None;
        }
        e.2.push(i);
    }
    for &i in stores {
        let InstructionData::Store { args, offset, .. } = func.dfg.insts[i] else {
            return None;
        };
        let ty = func.dfg.value_type(func.dfg.resolve_aliases(args[0]));
        let (r, o) = loadfwd::norm_root(func, ps, na, args[1]);
        let o = o.wrapping_add(i64::from(i32::from(offset)));
        let e = groups
            .entry((r, o))
            .or_insert((ty, i64::from(ty.bytes()), Vec::new(), None));
        if e.0 != ty || e.3.is_some() {
            return None;
        }
        e.1 = e.1.max(i64::from(ty.bytes()));
        e.3 = Some(i);
    }
    // At most one non-stack *stored* root, and its locations must not
    // overlap — a second param root may alias the first's pointee, so two
    // param-rooted stores could fight over one address with an order the
    // folded emission can't reproduce. Load-only locs are exempt: they
    // re-execute on the fast path (`loadable`), which orders them after
    // every folded store regardless of aliasing.
    let mut vroot: Option<(Root, Vec<(i64, i64)>)> = None;
    for (&(r, o), &(_, w, _, st)) in &groups {
        if st.is_none() || matches!(r, Root::S(_)) {
            continue;
        }
        match &mut vroot {
            None => vroot = Some((r, vec![(o, w)])),
            Some((vr, ranges)) if *vr == r => {
                for &(o2, w2) in ranges.iter() {
                    if o < o2 + w2 && o2 < o + w {
                        return None;
                    }
                }
                ranges.push((o, w));
            }
            Some(_) => return None,
        }
    }
    let mut out = Vec::new();
    for (&(r, o), &(ty, _, ref ls, st)) in &groups {
        // Invariant address: stack slots qualify; a value root must be
        // defined outside the loop.
        if let Root::V(v) = r
            && def_block(func, v).is_some_and(|b| info.body.contains(&b))
        {
            return None;
        }
        let Some(st) = st else {
            // Loads without a matching store have no effect to preserve:
            // they can be dropped with the loop as long as their results
            // don't escape (checked by the caller's escape analysis, which
            // can't express a `load` and will bail).
            continue;
        };
        // The store runs on every iteration.
        if !info
            .latches
            .iter()
            .all(|&l| dt.try_dominates(st, l.inst, &func.layout))
        {
            return None;
        }
        // Each load reads the pre-store value.
        if !ls.iter().all(|&l| dt.try_dominates(l, st, &func.layout)) {
            return None;
        }
        let sval = func.dfg.resolve_aliases(match func.dfg.insts[st] {
            InstructionData::Store { args, .. } => args[0],
            _ => return None,
        });
        let is_ld = |v: Value| {
            func.dfg
                .resolved_value_def(v)
                .inst()
                .is_some_and(|d| ls.contains(&d))
        };
        let delta = if is_ld(sval) {
            RmwDelta::Keep
        } else {
            match func.dfg.value_def(sval) {
                ValueDef::Result(i, _) => match func.dfg.insts[i] {
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [a, b],
                    } => {
                        let d = if is_ld(a) {
                            b
                        } else if is_ld(b) {
                            a
                        } else {
                            return None;
                        };
                        RmwDelta::Add(Ins::Val(outv(func, info, kinds, d)?))
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [a, b],
                    } if is_ld(a) => RmwDelta::Sub(Ins::Val(outv(func, info, kinds, b)?)),
                    // `st(f(iv))` (`PLIRON_LOOPDEL`): the last iteration
                    // writes the closed form at `itb`. An empty
                    // `loadable` keeps in-loop loads out of the value —
                    // this emission precedes the loc's own folded store.
                    _ if set_iv => {
                        let (ef, el) = (FxHashMap::default(), FxHashSet::default());
                        let ins = arg_ins(func, info, kinds, itb, &ef, &el, sval, 0)?;
                        RmwDelta::Set(ins)
                    }
                    _ => return None,
                },
                _ => {
                    if let Some(k) = iconst(func, sval) {
                        RmwDelta::Set(Ins::K(k))
                    } else if let Some(v) = outv(func, info, kinds, sval) {
                        RmwDelta::Set(Ins::Val(v))
                    } else if set_iv {
                        // `st(f(iv))` — the last iteration writes the
                        // closed form at `itb`. An empty `loadable` keeps
                        // in-loop loads out of the value: this emission
                        // precedes the loc's own folded store.
                        let (ef, el) = (FxHashMap::default(), FxHashSet::default());
                        let ins = arg_ins(func, info, kinds, itb, &ef, &el, sval, 0)?;
                        RmwDelta::Set(ins)
                    } else {
                        return None;
                    }
                }
            }
        };
        let (load_flags, store_flags) = (
            ls.first()
                .and_then(|&l| func.dfg.insts[l].memflags_data(&func.dfg))
                .unwrap_or_else(MemFlagsData::new),
            match func.dfg.insts[st].memflags_data(&func.dfg) {
                Some(f) => f,
                None => return None,
            },
        );
        // The peeled root carries the address; `o` already folds any `+k`
        // in the address expression plus the inst offset.
        let addr = match r {
            Root::V(v) => RmwAddr::V(Ins::Val(outv(func, info, kinds, v)?)),
            Root::S(ss) => RmwAddr::S(ss),
        };
        out.push(RmwLoc {
            ty,
            addr,
            offset: i32::try_from(o).ok()?,
            load_flags,
            store_flags,
            delta,
        });
    }
    Some(out)
}

/// Plan the dead-loop rewrite for `lp`, or None if the body has effects,
/// the count isn't provable, or an exit edge arg can't be recomputed.
fn plan_dead(
    func: &Function,
    ps: &VMap<Value>,
    na: &FxHashSet<Value>,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    la: &LoopAnalysis,
    lp: Loop,
) -> Option<DeadPlan> {
    let Some(info) = gather(func, cfg, dt, la, lp) else {
        why!("dead: gather {:?}", la.loop_header(lp));
    };
    let kinds = param_kinds(func, &info);
    if kinds.iter().any(|k| matches!(k, Param::Other)) {
        why!("dead: non-affine param {:?}", info.h);
    }
    let mut loads = Vec::new();
    let mut stores = Vec::new();
    for &b in &info.body {
        if body_deadend(func, &info, b) {
            continue;
        }
        for i in func.layout.block_insts(b) {
            let op = func.dfg.insts[i].opcode();
            if op.is_terminator() {
                match op {
                    Opcode::Jump => {}
                    Opcode::Brif if info.exits.iter().any(|e| e.inst == i) => {}
                    _ => why!("dead: term {:?} {b:?}", op),
                }
                continue;
            }
            if op.can_load() || op.can_store() {
                match func.dfg.insts[i] {
                    InstructionData::Load {
                        opcode: Opcode::Load,
                        ..
                    } => loads.push(i),
                    InstructionData::Store {
                        opcode: Opcode::Store,
                        ..
                    } => stores.push(i),
                    _ => why!("dead: mem inst {:?} {b:?}", op),
                }
                continue;
            }
            if op.can_trap() || op.is_call() || op.other_side_effects() {
                why!("dead: inst {:?} {b:?}", op);
            }
        }
    }
    // `PLIRON_LOOPDEL` (opt-in): an in-loop load may be re-executed once
    // on the fast path when its last-iteration read is reproducible
    // there — its address root is loop-invariant and either every store
    // dominates it (its last read is the post-store state, which the
    // post-store emission position sees) or its loc is provably disjoint
    // from every stored loc (the value never changes).
    let loopdel = pliron_cfg::env_is("PLIRON_LOOPDEL", "1");
    let mut loadable = FxHashSet::default();
    if loopdel {
        for &l in &loads {
            let InstructionData::Load { arg, .. } = func.dfg.insts[l] else {
                continue;
            };
            let ok = match loadfwd::norm_root(func, ps, na, arg).0 {
                Root::S(_) => true,
                Root::V(v) => {
                    !def_block(func, v).is_some_and(|b| info.body.contains(&b))
                        && (stores
                            .iter()
                            .all(|&s| dt.try_dominates(s, l, &func.layout))
                            || stores.iter().all(|&s| {
                                let InstructionData::Store { args, .. } = func.dfg.insts[s]
                                else {
                                    return false;
                                };
                                matches!(
                                    loadfwd::norm_root(func, ps, na, args[1]).0,
                                    Root::S(_)
                                )
                            }))
                }
            };
            if ok {
                loadable.insert(l);
            }
        }
    }
    'exits: for &e in &info.exits {
        // The iv update inst stands in for `count`'s `store` argument: its
        // dominance over the exit is exactly "the body ran before the
        // test", which is what `post_tested` means for a pure counter.
        let upd = (|| {
            let InstructionData::Brif { arg, .. } = func.dfg.insts[e.inst] else {
                return None;
            };
            let c = func.dfg.resolve_aliases(arg);
            let ValueDef::Result(ci, _) = func.dfg.value_def(c) else {
                return None;
            };
            let InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                args: [x, y],
                ..
            } = func.dfg.insts[ci]
            else {
                return None;
            };
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            let (idx, on_next) =
                iv_side(func, &info, &kinds, x).or_else(|| iv_side(func, &info, &kinds, y))?;
            let upd = info.latches.iter().find_map(|&l| {
                let a = func.dfg.resolve_aliases(*edge_args(func, l).get(idx)?);
                match func.dfg.value_def(a) {
                    ValueDef::Result(i, _) => Some(i),
                    _ => None,
                }
            })?;
            // When the test reads the next value (`iv+step < n`), it must
            // be the very value this brif's latch edge passes back —
            // `iv_side` accepts any `iv+k`, and a different `k` would
            // miscount the closed-form trip count.
            if on_next {
                let side = if iv_side(func, &info, &kinds, x).is_some() {
                    x
                } else {
                    y
                };
                let l = info.latches.iter().find(|l| l.inst == e.inst)?;
                let a = func.dfg.resolve_aliases(*edge_args(func, *l).get(idx)?);
                (a == side).then_some(upd)
            } else {
                Some(upd)
            }
        })();
        let Some(cnt) = upd.and_then(|s| count(func, dt, &info, &kinds, e, s, loopdel))
        else {
            if pliron_cfg::tracing_on()
                && tracing::enabled!(target: "pliron::loopidiom", tracing::Level::DEBUG)
            {
                if pliron_cfg::tracing_on() {
                    tracing::debug!(target: "pliron::loopidiom", "dead: no count {:?} exit {:?}", info.h, e.inst)
                };
            }
            continue;
        };
        let mut inv_preds = Vec::new();
        if !info.exits.iter().all(|&e2| {
            e2 == e
                || never_taken(func, e2)
                || guard_dead(func, &cnt, e2)
                || inv_guard_pred(func, &info, &kinds, e2).is_some_and(|p| {
                    inv_preds.push(p);
                    true
                })
        }) {
            continue;
        }
        // Trip count: `trips_idx` already divides by the step for `ult`;
        // the pointer form returns a byte distance, scaled back to
        // iterations by `step`.
        let (iters, preds) = if let Some(t) = trips_idx(&cnt) {
            t
        } else {
            let Some((len, ps)) = trips_ptr(&cnt, cnt.step) else {
                why!("dead: trips {:?}", info.h);
            };
            (Ins::Div(Box::new(len), Box::new(Ins::K(cnt.step))), ps)
        };
        let itb = if cnt.post_tested {
            Ins::Sub(Box::new(iters.clone()), Box::new(Ins::K(1)))
        } else {
            iters.clone()
        };
        // Memory work confined to disjoint invariant-address `ld`/`st`
        // pairs folds into a same-address RMW chain closed-form on the
        // fast path. Computed per exit: `set_iv` store values evaluate
        // the iv at this exit's `itb`.
        let rmw = if loads.is_empty() && stores.is_empty() {
            Vec::new()
        } else {
            let Some(r) = rmw_locs(
                func, ps, na, dt, &info, &kinds, &itb, loopdel, &loads, &stores,
            ) else {
                continue 'exits;
            };
            r
        };
        // A store folded into the RMW form only runs when the loop body
        // executes at least once — post-tested counts guarantee that.
        if !rmw.is_empty() && !cnt.post_tested {
            continue;
        }
        // Fold statically-known preds (e.g. `iv0 < bound` with both
        // constant); a statically-false one means the fast path can never
        // run, so skip the transform entirely.
        let raw_preds: Vec<Pred> = preds.into_iter().chain(inv_preds).collect();
        let mut preds: Vec<Pred> = Vec::with_capacity(raw_preds.len());
        for pr in raw_preds {
            let known = match &pr {
                Pred::Cmp(cc, a, b) => ins_eval(func, a)
                    .zip(ins_eval(func, b))
                    .map(|(x, y)| cmp_cc(*cc, x, y)),
                Pred::Aligned(a, size) => ins_eval(func, a).map(|x| *size > 0 && x % size == 0),
                Pred::Disjoint => None,
            };
            match known {
                Some(true) => {}
                Some(false) => continue 'exits,
                None => preds.push(pr),
            }
        }
        // Resolve the exit edge's args, then walk trivial forwarder blocks
        // (a lone `jump next(args)`): their bodies may read the deleted
        // loop's header params directly, which the new edge would leave
        // undefined, so the params get bound to the resolved args instead.
        let mut fwd: FxHashMap<Value, Ins> = FxHashMap::default();
        // `exit_args` must always describe `dest`'s params: a walk that
        // runs out of budget while still on a forwarder has stepped `dest`
        // past the block its args were resolved for, so it gives up
        // instead (`settled`). A chain of more than `MAX_FWD` forwarders
        // is what an exit looks like with `PLIRON_JUMPTHREAD=0`, which
        // leaves the forwarders jumpthread would have threaded; it
        // crashed `apply_dead` (std `from_iter_in_place` on wasm32).
        const MAX_FWD: usize = 8;
        let mut dest = edge_dest(func, e);
        let mut args = edge_args(func, e);
        let mut exit_args = Vec::new();
        let mut settled = false;
        for _ in 0..MAX_FWD {
            if func.dfg.block_params(dest).len() != args.len() {
                continue 'exits;
            }
            exit_args.clear();
            for &v in &args {
                let Some(a) = arg_ins(func, &info, &kinds, &itb, &fwd, &loadable, v, 0)
                else {
                    continue 'exits;
                };
                exit_args.push(a);
            }
            settled = true;
            let mut it = func.layout.block_insts(dest);
            let Some(t) = it.next() else { break };
            if it.next().is_some() {
                break;
            }
            if !matches!(func.dfg.insts[t], InstructionData::Jump { .. }) {
                break;
            }
            settled = false;
            for (p, a) in func
                .dfg
                .block_params(dest)
                .iter()
                .copied()
                .zip(exit_args.iter().cloned())
            {
                fwd.insert(p, a);
            }
            let ne = Edge { inst: t, slot: 0 };
            dest = edge_dest(func, ne);
            args = edge_args(func, ne);
        }
        if !settled {
            continue 'exits;
        }
        // No inst reachable from the new edge's dest — without re-entering
        // the loop — may read a loop-internal value: the deleted body no
        // longer dominates those uses. The exception is `dest` itself: a
        // loop value it reads directly (e.g. the promoted accumulator in a
        // `store acc` just past the loop) becomes an appended block param,
        // bound to the original value on the loop-side edges — it dominated
        // `dest`, hence every pred edge — and to the closed form on the
        // fast edge.
        let loop_val = |v: Value| match func.dfg.resolved_value_def(v) {
            ValueDef::Param(b, _) => info.body.contains(&b),
            ValueDef::Result(i, _) => func
                .layout
                .inst_block(i)
                .is_some_and(|b| info.body.contains(&b)),
            _ => false,
        };
        // Params of the forwarder blocks walked above (bound in `fwd`)
        // behave like escaping loop values: the fast edge skips their
        // binding block, so uses under `dest` must be rebound to an
        // appended param. Unlike loop values they may appear at any
        // depth — every legal use is dominated by `dest`, since the
        // forwarder's lone `jump` continues through it (std
        // `PathBuf::__push` wasm ICE: `isub` read `block20`'s param from
        // `block268` past the new bypass edge).
        let fwd_val = |v: Value| fwd.contains_key(&func.dfg.resolve_aliases(v));
        // That holds only when the forwarder binding `v` dominates `dest`
        // (so `v` is in scope on every old edge into `dest`, which passes
        // it to the new param) and the use is in `dest` or a block it
        // dominates (so the remap in `apply_dead` reaches it). A walked
        // forwarder can be a merge with other preds, and the scan can come
        // back round to the forwarders through an outer loop; without
        // jumpthread both happen (`PLIRON_JUMPTHREAD=0`: wasm `top_stmts`
        // passed `block175`'s param into `dest` from a block it does not
        // dominate). A forwarder reading its own param needs no escape: it
        // still binds it on the slow path. `Some(true)`: an escape;
        // `Some(false)`: nothing to do; `None`: give this exit up.
        let fwd_use = |b: Block, v: Value| -> Option<bool> {
            let ValueDef::Param(fb, _) = func.dfg.resolved_value_def(v) else {
                return None;
            };
            if b == fb {
                return Some(false);
            }
            let under = b == dest || dt.block_dominates(dest, b);
            (under && dt.block_dominates(fb, dest)).then_some(true)
        };
        let mut escapes: Vec<(Value, Ins)> = Vec::new();
        let mut seen = info.body.clone();
        let mut wl = vec![dest];
        while let Some(b) = wl.pop() {
            if !seen.insert(b) {
                continue;
            }
            for i in func.layout.block_insts(b) {
                for &a in func.dfg.inst_args(i) {
                    if !loop_val(a) && !fwd_val(a) {
                        continue;
                    }
                    if b != dest && !fwd_val(a) {
                        why!("dead: {b:?} reads loop values");
                    }
                    if fwd_val(a) {
                        match fwd_use(b, a) {
                            None => continue 'exits,
                            Some(false) => continue,
                            Some(true) => {}
                        }
                    }
                    if !escapes.iter().any(|&(v, _)| v == a) {
                        let Some(ins) =
                            arg_ins(func, &info, &kinds, &itb, &fwd, &loadable, a, 0)
                        else {
                            continue 'exits;
                        };
                        escapes.push((a, ins));
                    }
                }
                for bc in func.dfg.insts[i]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                {
                    for a in bc.args(&func.dfg.value_lists) {
                        let BlockArg::Value(v) = a else {
                            continue;
                        };
                        if !loop_val(v) && !fwd_val(v) {
                            continue;
                        }
                        if b != dest && !fwd_val(v) {
                            why!("dead: {b:?} reads loop values");
                        }
                        if fwd_val(v) {
                            match fwd_use(b, v) {
                                None => continue 'exits,
                                Some(false) => continue,
                                Some(true) => {}
                            }
                        }
                        if !escapes.iter().any(|&(e, _)| e == v) {
                            let Some(ins) =
                                arg_ins(func, &info, &kinds, &itb, &fwd, &loadable, v, 0)
                            else {
                                continue 'exits;
                            };
                            escapes.push((v, ins));
                        }
                    }
                    wl.push(bc.block(&func.dfg.value_lists));
                }
            }
        }
        return Some(DeadPlan {
            entry: info.entry,
            h: info.h,
            entry_args: info.entry_args,
            exit_dest: dest,
            exit_args,
            escapes,
            iters,
            rmw,
            preds,
        });
    }
    None
}

/// Rewrite `p`: the entry edge goes to a check block that verifies the
/// preds and jumps to the exit with the recomputed args, or enters the
/// loop unchanged.
fn apply_dead(
    func: &mut Function,
    p: &DeadPlan,
    tcfg: cranelift_codegen::isa::TargetFrontendConfig,
    dt: &DominatorTree,
) {
    // `dt` predates this rewrite — `block_dominates` reads garbage
    // (`SecondaryMap` defaults) for blocks created below, so resolve
    // `exit_dest`'s dominion before any `make_block`.
    let dominated: FxHashSet<Block> = func
        .layout
        .blocks()
        .filter(|&b| b == p.exit_dest || dt.block_dominates(p.exit_dest, b))
        .collect();
    let pblock = func.layout.inst_block(p.entry.inst).unwrap();
    let nb = func.dfg.make_block();
    func.layout.insert_block_after(nb, pblock);
    {
        let dfg = &mut func.dfg;
        let bc = &mut dfg.insts[p.entry.inst]
            .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[p.entry.slot];
        *bc = BlockCall::new(nb, core::iter::empty(), &mut dfg.value_lists);
    }
    let pty = tcfg.pointer_type();
    let dst_params: Vec<Value> = func.dfg.block_params(p.exit_dest).to_vec();
    // Escaped loop values: `exit_dest` gains one param each. Every existing
    // edge into it passes the original value (it dominated `exit_dest`, so
    // it's in scope on all preds); the new fast edge passes the closed form.
    let new_params: Vec<Value> = p
        .escapes
        .iter()
        .map(|&(v, _)| {
            let ty = func.dfg.value_type(v);
            func.dfg.append_block_param(p.exit_dest, ty)
        })
        .collect();
    if !new_params.is_empty() {
        // Rewrite escaping uses to the new params — in `exit_dest` and
        // the blocks it dominates, not everywhere: forwarder-param
        // escapes (`fwd`) can be read in any block `dest` dominates (std
        // `PathBuf::__push` had a `call fn2(v0, v1432, …)` two blocks
        // down), but the loop itself stays reachable on the non-fast
        // path and its body still binds `v` — rewriting in-body uses to
        // `np` leaves a use `np` doesn't dominate (egg's
        // `SymbolLang::matches` latch counted `v147+1` after `v120` was
        // sunk). This runs BEFORE args are appended to the old edges so
        // the freshly-passed originals aren't remapped — `np` isn't in
        // scope on those edges.
        let remap: FxHashMap<Value, Value> = p
            .escapes
            .iter()
            .zip(&new_params)
            .flat_map(|(&(v, _), &np)| [(v, np), (func.dfg.resolve_aliases(v), np)])
            .collect();
        for b in func.layout.blocks().collect::<Vec<_>>() {
            if !dominated.contains(&b) {
                continue;
            }
            let insts: Vec<Inst> = func.layout.block_insts(b).collect();
            for i in insts {
                for a in func.dfg.inst_args_mut(i) {
                    if let Some(&np) = remap.get(&*a) {
                        *a = np;
                    }
                }
                let dfg = &mut func.dfg;
                for bc in dfg.insts[i]
                    .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)
                {
                    bc.update_args(&mut dfg.value_lists, |a| match a {
                        BlockArg::Value(v) => {
                            remap.get(&v).map(|&np| BlockArg::Value(np)).unwrap_or(a)
                        }
                        a => a,
                    });
                }
            }
        }
        // Edges into `exit_dest`, before the fast edge exists.
        let mut edges: Vec<(Inst, usize)> = Vec::new();
        for b in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(b) else {
                continue;
            };
            for (slot, bc) in func.dfg.insts[t]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                .iter()
                .enumerate()
            {
                if bc.block(&func.dfg.value_lists) == p.exit_dest {
                    edges.push((t, slot));
                }
            }
        }
        for (inst, slot) in edges {
            // An edge from inside `exit_dest`'s dominion (a back edge when
            // `exit_dest` heads a loop of its own) passes the new param
            // itself: the fast edge now reaches `exit_dest` without the
            // original's definition, so the original no longer dominates
            // that edge (yaml-rust's `Scanner`, wasm32: a forwarder's
            // param bound on the latch of the loop after it), and inside
            // the dominion the param is what the value is called.
            let inside = func.layout.inst_block(inst).is_some_and(|b| dominated.contains(&b));
            let dfg = &mut func.dfg;
            let bc = &mut dfg.insts[inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables)[slot];
            for (&(v, _), &np) in p.escapes.iter().zip(&new_params) {
                bc.append_argument(BlockArg::Value(if inside { np } else { v }), &mut dfg.value_lists);
            }
        }
    }
    let mut pos = FuncCursor::new(func).at_bottom(nb);
    let mut ok: Option<Value> = None;
    for pr in &p.preds {
        let c = match pr {
            Pred::Cmp(cc, a, b) => {
                let (a, b) = (emit(&mut pos, pty, a), emit(&mut pos, pty, b));
                pos.ins().icmp(*cc, a, b)
            }
            Pred::Aligned(a, size) => {
                let m = emit(&mut pos, pty, a);
                let k = pos.ins().iconst(pty, size - 1);
                let r = pos.ins().band(m, k);
                let z = pos.ins().iconst(pty, 0);
                pos.ins().icmp(IntCC::Equal, r, z)
            }
            Pred::Disjoint => unreachable!(),
        };
        ok = Some(match ok {
            None => c,
            Some(o) => pos.ins().band(o, c),
        });
    }
    let h_args: Vec<BlockArg> = p.entry_args.iter().map(|&v| BlockArg::Value(v)).collect();
    // Fast-path loads in the exit args (a `loadable` in-loop load) must
    // emit past the preds check and after the folded stores: their
    // in-loop reads were dominated by every store, so the last-iteration
    // read is the post-store state.
    let mem_side = !p.rmw.is_empty()
        || p
            .exit_args
            .iter()
            .chain(p.escapes.iter().map(|e| &e.1))
            .any(ins_has_load);
    if mem_side {
        let mb = pos.func.dfg.make_block();
        pos.func.layout.insert_block_after(mb, nb);
        match ok {
            Some(ok) => {
                pos.ins().brif(ok, mb, &[], p.h, &h_args);
            }
            None => {
                pos.ins().jump(mb, &[]);
            }
        }
        let mut pos = FuncCursor::new(func).at_bottom(mb);
        for r in &p.rmw {
            let a = match &r.addr {
                RmwAddr::V(e) => emit(&mut pos, pty, e),
                RmwAddr::S(ss) => pos.ins().stack_addr(pty, *ss, 0),
            };
            let fin = match &r.delta {
                RmwDelta::Set(v) => emit(&mut pos, r.ty, v),
                RmwDelta::Keep => pos.ins().load(r.ty, r.load_flags, a, r.offset),
                RmwDelta::Add(d) | RmwDelta::Sub(d) => {
                    let init = pos.ins().load(r.ty, r.load_flags, a, r.offset);
                    let d = emit(&mut pos, r.ty, d);
                    let n = emit(&mut pos, r.ty, &p.iters);
                    let m = pos.ins().imul(d, n);
                    match r.delta {
                        RmwDelta::Add(_) => pos.ins().iadd(init, m),
                        _ => pos.ins().isub(init, m),
                    }
                }
            };
            pos.ins().store(r.store_flags, fin, a, r.offset);
        }
        let mut exit_args: Vec<BlockArg> =
            Vec::with_capacity(p.exit_args.len() + p.escapes.len());
        for (j, ins) in p.exit_args.iter().enumerate() {
            let ty = pos.func.dfg.value_type(dst_params[j]);
            let v = emit(&mut pos, ty, ins);
            exit_args.push(BlockArg::Value(v));
        }
        for (&np, (_, ins)) in new_params.iter().zip(&p.escapes) {
            let ty = pos.func.dfg.value_type(np);
            let v = emit(&mut pos, ty, ins);
            exit_args.push(BlockArg::Value(v));
        }
        pos.ins().jump(p.exit_dest, &exit_args);
        return;
    }
    let mut exit_args: Vec<BlockArg> = Vec::with_capacity(p.exit_args.len() + p.escapes.len());
    for (j, ins) in p.exit_args.iter().enumerate() {
        let ty = pos.func.dfg.value_type(dst_params[j]);
        let v = emit(&mut pos, ty, ins);
        exit_args.push(BlockArg::Value(v));
    }
    for (&np, (_, ins)) in new_params.iter().zip(&p.escapes) {
        let ty = pos.func.dfg.value_type(np);
        let v = emit(&mut pos, ty, ins);
        exit_args.push(BlockArg::Value(v));
    }
    match ok {
        Some(ok) => {
            pos.ins().brif(ok, p.exit_dest, &exit_args, p.h, &h_args);
        }
        None => {
            pos.ins().jump(p.exit_dest, &exit_args);
        }
    }
}

pub fn run(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    noalias: &FxHashSet<Value>,
    tcfg: cranelift_codegen::isa::TargetFrontendConfig,
    fname: &str,
) -> usize {
    run_with(func, an, noalias, tcfg, fname, None, passthru_on())
}

pub fn run_with(
    func: &mut Function,
    an: &mut crate::pipeline::Analysis,
    noalias: &FxHashSet<Value>,
    tcfg: cranelift_codegen::isa::TargetFrontendConfig,
    fname: &str,
    vfacts: Option<&crate::vfacts::VFacts>,
    passthru: bool,
) -> usize {
    // A libcall inside `memset`/`memcpy` itself would be an infinite call cycle.
    if ["memset", "memcpy", "memmove", "memcmp", "bcmp"]
        .iter()
        .any(|s| fname.contains(s))
    {
        return 0;
    }
    let debug = pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::loopidiom", tracing::Level::DEBUG);
    let mut n = 0;
    // `apply` rewires the CFG, so recompute the analyses before each
    // conversion rather than letting `plan` see stale dominance/latches.
    let mut done = FxHashSet::default();
    'outer: for _ in 0..MAX_LOOPS {
        let crate::pipeline::CfgDtLa { cfg, dt, la } = an.cfg_dt_la(func);
        let ps = crate::loadfwd::param_src(func);
        for lp in la.loops().collect::<Vec<_>>() {
            if done.contains(&la.loop_header(lp)) {
                continue;
            }
            if let Some(p) = plan_with(func, &ps, cfg, dt, la, lp, noalias, vfacts, passthru) {
                if debug {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::loopidiom", "idiom {fname}: loop {:?} -> {}",
                            p.h,
                            if p.src.is_some() { "memcpy" } else { "memset" }
                        )
                    };
                }
                apply(func, &p, tcfg);
                done.insert(p.h);
            } else if let Some(d) = plan_dead(func, &ps, noalias, cfg, dt, la, lp) {
                if debug {
                    if pliron_cfg::tracing_on() {
                        tracing::debug!(target: "pliron::loopidiom", "idiom {fname}: dead loop {:?} eliminated", d.h)
                    };
                }
                apply_dead(func, &d, tcfg, dt);
                done.insert(d.h);
            } else {
                continue;
            }
            n += 1;
            if n >= MAX_CONV {
                break 'outer;
            }
            // `apply`/`apply_dead` rewired the CFG — refresh analyses
            // before the next conversion rather than letting `plan`
            // see stale dominance/latches.
            an.invalidate(func);
            continue 'outer;
        }
        break;
    }
    n
}
