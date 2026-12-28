//! Value ranges (W3 of `docs/codegen-plan.md`): one on-demand, memoized
//! interval analysis for CLIF values, in the spirit of LLVM's
//! LazyValueInfo and GCC's ranger, that the folding passes query instead of
//! each keeping a private copy (`clifpeep::vmax`, `ovkill`'s bounds map,
//! `celim`'s and `jumpthread`'s `urange`).
//!
//! A range is an unsigned interval `[ulo, uhi]` and a signed interval
//! `[slo, shi]` of the value's own width. [`Ranges::def`] answers from the
//! definition alone (constants, extensions, masks, shifts, narrow loads,
//! `urem`/`udiv` by constants, `umin`/`umax`, `select`, `icmp`, carry-free
//! `iadd`/`imul`, and block params as the join of their incoming args,
//! with a loop param widened to its stepping side). [`Ranges::at`] refines
//! that with the compare facts of the single-predecessor `brif` edges that
//! dominate a block (idom walk, like `jumpthread::facts_at`).
//!
//! Soundness: every rule is exact in the value's width; arithmetic that
//! could wrap returns the full range. Every walk has a budget
//! (`MAX_DEPTH`, `MAX_WORK`); exhausting it returns the full range, never
//! a wrong one. CLIF carries no `nsw`/`nuw`; rustc's flags and load
//! ranges arrive as side facts ([`Ranges::with_facts`], `crate::vfacts`,
//! recorded under `PLIRON_VFACTS=1`): a value that breaks one is
//! undefined behavior, so its range is met with the fact.

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{Block, Function, Inst, InstructionData, Opcode, Type, Value, ValueDef, types};
use std::rc::Rc;
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_DEPTH: u32 = 12;
const MAX_WORK: usize = 200_000;
const MAX_FACT_HOPS: usize = 48;
/// `iadd`/`isub`-const chain peel and `lin` recursion limits for the
/// correlated-difference machinery (`implied`).
const STRIP_DEPTH: u32 = 8;
const LIN_DEPTH: u32 = 3;
const DIFF_HOPS: usize = 16;
/// Most predecessors a multi-pred block may have and still contribute
/// all-agree edge facts (a wider join is a merge point, not a fact
/// source, and the per-edge work would grow unbounded).
const MAX_EDGE_PREDS: usize = 8;

/// Interval of a `bits`-wide integer, as unsigned and as signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub bits: u32,
    pub ulo: u64,
    pub uhi: u64,
    pub slo: i64,
    pub shi: i64,
}

fn umask(bits: u32) -> u64 {
    if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 }
}
fn smax(bits: u32) -> i64 {
    if bits >= 64 { i64::MAX } else { (1i64 << (bits - 1)) - 1 }
}
fn smin(bits: u32) -> i64 {
    if bits >= 64 { i64::MIN } else { -(1i64 << (bits - 1)) }
}
/// Sign-extend the low `bits` of `x`.
fn sext(x: u64, bits: u32) -> i64 {
    if bits >= 64 { x as i64 } else { ((x << (64 - bits)) as i64) >> (64 - bits) }
}

/// A value of a type the analysis does not model (vectors, i128): every
/// 64-bit pattern, so any rule consuming it stays conservative.
pub const UNKNOWN: Range = Range { bits: 0, ulo: 0, uhi: u64::MAX, slo: i64::MIN, shi: i64::MAX };

impl Range {
    pub fn full(bits: u32) -> Range {
        Range { bits, ulo: 0, uhi: umask(bits), slo: smin(bits), shi: smax(bits) }
    }
    pub fn is_full(&self) -> bool {
        *self == Range::full(self.bits)
    }
    pub fn konst(bits: u32, k: i64) -> Range {
        let u = (k as u64) & umask(bits);
        Range { bits, ulo: u, uhi: u, slo: sext(u, bits), shi: sext(u, bits) }
    }
    /// Unsigned interval only; the signed one follows when it has no
    /// sign-bit crossing, else is full.
    pub fn unsigned(bits: u32, ulo: u64, uhi: u64) -> Range {
        let m = umask(bits);
        let (ulo, uhi) = (ulo & m, uhi.min(m));
        let half = 1u64 << (bits - 1);
        let (slo, shi) = if uhi < half || ulo >= half {
            (sext(ulo, bits), sext(uhi, bits))
        } else {
            (smin(bits), smax(bits))
        };
        Range { bits, ulo, uhi, slo, shi }
    }
    pub fn signed(bits: u32, slo: i64, shi: i64) -> Range {
        let (slo, shi) = (slo.max(smin(bits)), shi.min(smax(bits)));
        let (ulo, uhi) = if slo >= 0 || shi < 0 {
            ((slo as u64) & umask(bits), (shi as u64) & umask(bits))
        } else {
            (0, umask(bits))
        };
        Range { bits, ulo, uhi, slo, shi }
    }
    pub fn join(&self, o: &Range) -> Range {
        Range {
            bits: self.bits,
            ulo: self.ulo.min(o.ulo),
            uhi: self.uhi.max(o.uhi),
            slo: self.slo.min(o.slo),
            shi: self.shi.max(o.shi),
        }
    }
    /// Intersection; `None` when empty (an unreachable combination: the
    /// caller treats it as full to stay conservative).
    pub fn meet(&self, o: &Range) -> Option<Range> {
        let r = Range {
            bits: self.bits,
            ulo: self.ulo.max(o.ulo),
            uhi: self.uhi.min(o.uhi),
            slo: self.slo.max(o.slo),
            shi: self.shi.min(o.shi),
        };
        (r.ulo <= r.uhi && r.slo <= r.shi).then_some(r)
    }
    pub fn is_const(&self) -> Option<u64> {
        (self.ulo == self.uhi).then_some(self.ulo)
    }
}

/// Exact superset of values `Ranges::fact` can constrain for one edge
/// `(c, arg_map)`: `map(c)`, `map(rx)`, `map(ry)`, and the `base` of any
/// `Isub(base, const)` / `Iadd(base, const)` compare operand.
#[derive(Clone, Copy)]
struct FactVars {
    vs: [Value; 5],
    len: u8,
}

impl FactVars {
    #[inline]
    fn contains(&self, v: Value) -> bool {
        self.vs[..self.len as usize].contains(&v)
    }
}

fn fact_vars_of(func: &Function, c: Value, arg_map: &FxHashMap<Value, Value>) -> FactVars {
    let mut vs = [c; 5];
    let mut len = 0usize;
    let map = |u: Value| {
        if arg_map.is_empty() {
            u
        } else {
            arg_map.get(&u).copied().unwrap_or(u)
        }
    };
    let mut push = |u: Value| {
        if !vs[..len].contains(&u) && len < 5 {
            vs[len] = u;
            len += 1;
        }
    };
    push(map(c));
    if let Some(ci) = func.dfg.value_def(c).inst()
        && let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            args: [rx, ry],
            ..
        } = func.dfg.insts[ci]
    {
        for raw in [rx, ry] {
            let r = func.dfg.resolve_aliases(raw);
            push(map(r));
            if let Some(di) = func.dfg.value_def(r).inst() {
                let base = match func.dfg.insts[di] {
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [a, b],
                    } if iconst(func, b).is_some() => Some(a),
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [a, b],
                    } => {
                        if iconst(func, b).is_some() {
                            Some(a)
                        } else if iconst(func, a).is_some() {
                            Some(b)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(b) = base {
                    push(map(func.dfg.resolve_aliases(b)));
                }
            }
        }
    }
    FactVars {
        vs,
        len: len as u8,
    }
}

/// Location of blocks whose `FactVars` contain a value: `One(b)` avoids
/// hashing `edge_fact` / `edge_facts_multi` on intermediate dominator hops
/// (and stops immediately once `b` is reached or skipped), while `Many(n)`
/// stops early once all `n` distinct fact blocks have been visited.
#[derive(Clone, Copy)]
enum FactLoc {
    One(Block),
    Many(u32),
}

/// The analysis state for one function (rebuild after mutation).
pub struct Ranges {
    memo: FxHashMap<Value, Range>,
    visiting: FxHashSet<Value>,
    work: usize,
    /// Per block: the single-pred `brif` fact that holds on entry:
    /// (cond value, arm taken, branch-arg → block-param bindings, FactVars).
    /// Compared values that cross the edge as arguments get renamed to
    /// the param so facts reach the param's uses.
    edge_fact: Rc<FxHashMap<Block, (Value, bool, FxHashMap<Value, Value>, FactVars)>>,
    /// Per multi-pred block whose EVERY pred is a `brif` with a
    /// distinct other dest: one (cond, arm-into-block, arg_map, FactVars)
    /// per edge. A fact holds on entry only when every edge proves it.
    edge_facts_multi: Rc<FxHashMap<Block, Vec<(Value, bool, FxHashMap<Value, Value>, FactVars)>>>,
    /// Exact block-location summary of all `FactVars` across `edge_fact`
    /// and `edge_facts_multi` — `at_d` skips the entire `MAX_FACT_HOPS`
    /// dominator walk for any value outside this map while `fact_vars_valid`
    /// is true, avoids intermediate map lookups for `One(fb)`, and stops
    /// early for `Many(n)` once all `n` blocks are seen.
    fact_vars: FxHashMap<Value, FactLoc>,
    /// False once a caller mutates `func` in place after `Ranges::new`
    /// (currently `clifpeep`'s cursor loop), forcing live inspection of
    /// edge compare instructions.
    fact_vars_valid: bool,
    /// Block param → its single incoming source value, when every
    /// non-self edge arg names the same value (loop-preserving self
    /// edges keep the induction). One pass at construction.
    param_src: FxHashMap<Value, Value>,
    /// `(block, param index)` → every incoming `(predecessor, arg)`.
    /// `None` is an edge that does not pass the param (exception edges);
    /// it poisons proofs about the param.
    param_incoming: FxHashMap<(Block, usize), Vec<(Block, Option<Value>)>>,
    /// `at()` results per (value, block); unrolled runs re-ask the
    /// same question down the same dominator chain.
    at_memo: FxHashMap<(Value, Block), Range>,
    /// `PLIRON_VRP_LATCH_RANGE=1`: inductive `[0, hi]` upper bounds for
    /// multi-predecessor block params whose every incoming edge is either
    /// an `iconst <= hi` or a `brif` arm proving `arg <= hi` (including
    /// `arg == pv + 1 && arg != hi + 1`).
    latch_bounds: FxHashMap<Value, Range>,
    /// `PLIRON_VRP_COUPLED_IV=1`: range of an ascending IV inside the
    /// dominated region of its coupled countdown param's `rem != 0` guard.
    coupled_dom_bounds: FxHashMap<Value, (Block, Range)>,
    /// rustc's load ranges and no-wrap flags ([`Ranges::with_facts`]).
    facts: crate::vfacts::VFacts,
}

/// `a op b`'s interval when rustc's `nw` bits (`vfacts::NSW`/`NUW`) say
/// the operation does not wrap: the exact interval of the mathematical
/// result, clamped to what the type holds (a result outside it is
/// undefined behavior).
fn nw_range(bits: u32, op: Opcode, a: &Range, b: &Range, nw: u8) -> Vec<Range> {
    let mut out = Vec::new();
    let m = umask(bits) as u128;
    if nw & crate::vfacts::NUW != 0 {
        let (al, ah, bl, bh) = (a.ulo as u128, a.uhi as u128, b.ulo as u128, b.uhi as u128);
        let iv = match op {
            Opcode::Iadd => Some((al + bl, ah + bh)),
            Opcode::Isub => Some((al.saturating_sub(bh), ah.checked_sub(bl).unwrap_or(0))).filter(|_| ah >= bl),
            Opcode::Imul => Some((al * bl, ah * bh)),
            _ => None,
        };
        if let Some((lo, hi)) = iv
            && lo <= m
        {
            out.push(Range::unsigned(bits, lo as u64, hi.min(m) as u64));
        }
    }
    if nw & crate::vfacts::NSW != 0 {
        let (al, ah, bl, bh) = (a.slo as i128, a.shi as i128, b.slo as i128, b.shi as i128);
        let iv = match op {
            Opcode::Iadd => Some((al + bl, ah + bh)),
            Opcode::Isub => Some((al - bh, ah - bl)),
            Opcode::Imul => {
                let c = [al * bl, al * bh, ah * bl, ah * bh];
                Some((*c.iter().min().unwrap(), *c.iter().max().unwrap()))
            }
            _ => None,
        };
        if let Some((lo, hi)) = iv {
            let (lo, hi) = (lo.max(smin(bits) as i128), hi.min(smax(bits) as i128));
            if lo <= hi {
                out.push(Range::signed(bits, lo as i64, hi as i64));
            }
        }
    }
    out
}

fn width(ty: Type) -> Option<u32> {
    if ty.is_int() && ty.bits() <= 64 { Some(ty.bits()) } else { None }
}

/// On a self-edge (`pred == dest`) a compare operand that is a param
/// of `dest` and was not passed as an arg refers to the OLD binding —
/// the fact says nothing about the param the edge binds. Poison those
/// params so the translation never matches them to a query.
fn poison_self_params(func: &Function, b: Block, pred: Block, arg_map: &mut FxHashMap<Value, Value>) {
    if pred != b {
        return;
    }
    for &pv in func.dfg.block_params(b) {
        arg_map.entry(pv).or_insert(Value::from_bits(u32::MAX));
    }
}

fn iconst(func: &Function, v: Value) -> Option<i64> {
    match func.dfg.value_def(func.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
            _ => None,
        },
        _ => None,
    }
}

/// `v` with `iadd`/`isub`-by-constant peeled: `(base, off)` with machine
/// `v = base + off`. Pure syntactic strip; wrap checks are the callers'
/// (`fits`). Depth-bounded for the `x+1+1+…` chains unrolling leaves.
fn strip_add(func: &Function, mut v: Value, mut depth: u32) -> (Value, i128) {
    let mut off: i128 = 0;
    loop {
        v = func.dfg.resolve_aliases(v);
        if depth == 0 {
            return (v, off);
        }
        depth -= 1;
        let bits = func.dfg.value_type(v).bits();
        let next = match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => match func.dfg.insts[i] {
                InstructionData::Binary { opcode: Opcode::Iadd, args: [x, y] } => {
                    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                    if let Some(k) = iconst(func, y) {
                        Some((x, k, false))
                    } else {
                        iconst(func, x).map(|k| (y, k, false))
                    }
                }
                InstructionData::Binary { opcode: Opcode::Isub, args: [x, y] } => {
                    iconst(func, func.dfg.resolve_aliases(y))
                        .map(|k| (func.dfg.resolve_aliases(x), k, true))
                }
                _ => None,
            },
            _ => None,
        };
        let Some((nv, k, neg)) = next else { return (v, off) };
        v = nv;
        let k = sext((k as u64) & umask(bits), bits) as i128;
        off += if neg { -k } else { k };
    }
}

/// `base + off` stays in `0..=m` for `base`'s whole range — the machine
/// `iadd`/`isub` then equals the integer sum.
fn fits(m: u64, r: &Range, off: i128) -> bool {
    if off >= 0 {
        r.uhi as i128 + off <= m as i128
    } else {
        r.ulo as i128 + off >= 0
    }
}

impl Ranges {
    pub fn new(func: &Function, cfg: &ControlFlowGraph) -> Ranges {
        let nb = func.dfg.num_blocks().min(4096);
        let mut edge_fact = FxHashMap::with_capacity_and_hasher(nb / 2, Default::default());
        let mut fact_vars: FxHashMap<Value, FactLoc> =
            FxHashMap::with_capacity_and_hasher(nb, Default::default());
        let mut record_fact_var = |u: Value, b: Block| {
            fact_vars
                .entry(u)
                .and_modify(|loc| {
                    *loc = match *loc {
                        FactLoc::One(prev) if prev == b => FactLoc::One(prev),
                        FactLoc::One(_) => FactLoc::Many(2),
                        FactLoc::Many(n) => FactLoc::Many(n + 1),
                    };
                })
                .or_insert(FactLoc::One(b));
        };
        // Param single-sources: one pass over every branch arg in the
        // function (the `resolve_param` queries would otherwise rescan
        // the layout per block param).
        let mut param_src: FxHashMap<Value, Option<Value>> =
            FxHashMap::with_capacity_and_hasher(nb / 2, Default::default());
        let mut param_incoming: FxHashMap<(Block, usize), Vec<(Block, Option<Value>)>> =
            FxHashMap::with_capacity_and_hasher(nb / 2, Default::default());
        for pb in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(pb) else { continue };
            let data = &func.dfg.insts[t];
            if !data.opcode().is_branch() {
                continue;
            }
            for bc in data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                let db = bc.block(&func.dfg.value_lists);
                let params = func.dfg.block_params(db);
                for (i, &pv) in params.iter().enumerate() {
                    // An edge passing no value for this param poisons it
                    // (exception-table edges bind only the tag operands).
                    let arg = match bc.args(&func.dfg.value_lists).nth(i) {
                        Some(cranelift_codegen::ir::BlockArg::Value(v)) => Some(func.dfg.resolve_aliases(v)),
                        _ => None,
                    };
                    param_incoming.entry((db, i)).or_default().push((pb, arg));
                    let Some(v) = arg else {
                        param_src.insert(pv, None);
                        continue;
                    };
                    if v == pv {
                        continue;
                    }
                    match param_src.entry(pv) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(Some(v));
                        }
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            if *e.get() != Some(v) {
                                e.insert(None);
                            }
                        }
                    }
                }
            }
        }
        let param_src = param_src
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        let mut edge_facts_multi: FxHashMap<Block, Vec<(Value, bool, FxHashMap<Value, Value>, FactVars)>> =
            FxHashMap::default();
        for b in func.layout.blocks() {
            let mut preds = cfg.pred_iter(b);
            let Some(p) = preds.next() else { continue };
            if preds.next().is_none() {
                if let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[p.inst] {
                    let d0 = blocks[0].block(&func.dfg.value_lists);
                    let d1 = blocks[1].block(&func.dfg.value_lists);
                    if d0 == d1 {
                        continue;
                    }
                    let (arm, bc) = if d0 == b {
                        (true, &blocks[0])
                    } else if d1 == b {
                        (false, &blocks[1])
                    } else {
                        continue;
                    };
                    let mut arg_map = FxHashMap::default();
                    let params = func.dfg.block_params(b);
                    for (i, ba) in bc.args(&func.dfg.value_lists).enumerate() {
                        if let (cranelift_codegen::ir::BlockArg::Value(v), Some(&pv)) =
                            (ba, params.get(i))
                        {
                            arg_map.insert(func.dfg.resolve_aliases(v), pv);
                        }
                    }
                    poison_self_params(func, b, p.block, &mut arg_map);
                    let c = func.dfg.resolve_aliases(arg);
                    let fv = fact_vars_of(func, c, &arg_map);
                    for &u in &fv.vs[..fv.len as usize] {
                        record_fact_var(u, b);
                    }
                    edge_fact.insert(b, (c, arm, arg_map, fv));
                }
                continue;
            }
            // Multi-pred: every pred a `brif` with a distinct other
            // dest records one edge; any other shape proves nothing.
            if 2 + preds.count() > MAX_EDGE_PREDS {
                continue;
            }
            let mut edges = Vec::new();
            let mut ok = true;
            for p in cfg.pred_iter(b) {
                let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[p.inst] else {
                    ok = false;
                    break;
                };
                let d0 = blocks[0].block(&func.dfg.value_lists);
                let d1 = blocks[1].block(&func.dfg.value_lists);
                if d0 == d1 {
                    ok = false;
                    break;
                }
                let (arm, bc) = if d0 == b {
                    (true, &blocks[0])
                } else if d1 == b {
                    (false, &blocks[1])
                } else {
                    ok = false;
                    break;
                };
                let mut arg_map = FxHashMap::default();
                let params = func.dfg.block_params(b);
                for (i, ba) in bc.args(&func.dfg.value_lists).enumerate() {
                    if let (cranelift_codegen::ir::BlockArg::Value(v), Some(&pv)) =
                        (ba, params.get(i))
                    {
                        arg_map.insert(func.dfg.resolve_aliases(v), pv);
                    }
                }
                poison_self_params(func, b, p.block, &mut arg_map);
                let c = func.dfg.resolve_aliases(arg);
                let fv = fact_vars_of(func, c, &arg_map);
                edges.push((c, arm, arg_map, fv));
            }
            if ok {
                // Multi-pred blocks yield a fact for `u` only when every
                // edge's `FactVars` contains `u`, so record their intersection
                // once per block (matches `Many(n)` distinct-block counting).
                if let Some((_, _, _, first)) = edges.first() {
                    for &u in &first.vs[..first.len as usize] {
                        if edges[1..].iter().all(|(_, _, _, fv)| fv.contains(u)) {
                            record_fact_var(u, b);
                        }
                    }
                }
                edge_facts_multi.insert(b, edges);
            }
        }
        let latch_bounds = if pliron_cfg::env_is("PLIRON_VRP_LATCH_RANGE", "1") {
            compute_latch_bounds(func, cfg)
        } else {
            FxHashMap::default()
        };
        Ranges {
            memo: FxHashMap::default(),
            visiting: FxHashSet::default(),
            work: 0,
            edge_fact: Rc::new(edge_fact),
            edge_facts_multi: Rc::new(edge_facts_multi),
            fact_vars,
            fact_vars_valid: true,
            param_src,
            param_incoming,
            at_memo: FxHashMap::default(),
            latch_bounds,
            coupled_dom_bounds: FxHashMap::default(),
            facts: Default::default(),
        }
    }

    /// Derive inductive bounds for loop header parameters coupled to a
    /// constant-init countdown parameter (`rem` init `K`, backedge `rem - 1`,
    /// `rem != 0` guard dominating the latch — e.g. Rust `StepBy::next`).
    /// Opt-in: `PLIRON_VRP_COUPLED_IV=1`.
    pub fn with_coupled_iv(
        mut self,
        func: &Function,
        cfg: &ControlFlowGraph,
        dt: &DominatorTree,
    ) -> Ranges {
        static ON: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VRP_COUPLED_IV", "1"));
        if *ON {
            compute_coupled_iv_bounds(
                func,
                cfg,
                dt,
                &mut self.latch_bounds,
                &mut self.coupled_dom_bounds,
            );
        }
        self
    }

    /// Range of `v` from its definition alone.
    pub fn def(&mut self, func: &Function, v: Value) -> Range {
        let v = func.dfg.resolve_aliases(v);
        let Some(bits) = width(func.dfg.value_type(v)) else { return UNKNOWN };
        if let Some(r) = self.memo.get(&v) {
            return *r;
        }
        let r = self.compute(func, v, bits, 0);
        self.memo.insert(v, r);
        r
    }

    fn compute(&mut self, func: &Function, v: Value, bits: u32, depth: u32) -> Range {
        let full = Range::full(bits);
        if depth > MAX_DEPTH || self.work > MAX_WORK || !self.visiting.insert(v) {
            return full;
        }
        self.work += 1;
        let mut r = self.compute_inner(func, v, bits, depth).unwrap_or(full);
        if !self.facts.is_empty() {
            if let Some(f) = self.fact_range(func, v, bits, depth) {
                // Empty: the value breaks its fact here (undefined
                // behavior or unreachable); keep the plain answer.
                r = r.meet(&f).unwrap_or(r);
            }
        }
        self.visiting.remove(&v);
        r
    }

    /// Use rustc's facts on this function's values (`crate::vfacts`).
    pub fn with_facts(mut self, facts: &crate::vfacts::VFacts) -> Ranges {
        self.facts = facts.clone();
        self
    }

    /// What `v`'s facts alone say: its load range, or its add/sub/mul's
    /// interval without wrapping when rustc said it does not wrap.
    fn fact_range(&mut self, func: &Function, v: Value, bits: u32, depth: u32) -> Option<Range> {
        let mut out: Option<Range> = None;
        let mut put = |r: Range| {
            out = Some(match out {
                Some(o) => o.meet(&r).unwrap_or(o),
                None => r,
            })
        };
        if let Some(&(fb, start, end)) = self.facts.range.get(&v)
            && fb == bits
        {
            let m = umask(bits);
            let (start, end) = (start & m, end & m);
            if start <= end {
                put(Range::unsigned(bits, start, end));
            } else if sext(start, bits) <= sext(end, bits) {
                // Wraps through zero: a signed interval around it.
                put(Range::signed(bits, sext(start, bits), sext(end, bits)));
            }
        }
        if let Some(nw) = self.facts.nw_of(func, v)
            && let ValueDef::Result(inst, 0) = func.dfg.value_def(v)
            && let InstructionData::Binary { opcode, args: [x, y] } = func.dfg.insts[inst]
            && matches!(opcode, Opcode::Iadd | Opcode::Isub | Opcode::Imul)
        {
            let a = self.sub(func, x, depth);
            let b = self.sub(func, y, depth);
            if a.bits == bits && b.bits == bits {
                for r in nw_range(bits, opcode, &a, &b, nw) {
                    put(r);
                }
            }
        }
        out
    }

    fn sub(&mut self, func: &Function, v: Value, depth: u32) -> Range {
        let v = func.dfg.resolve_aliases(v);
        let Some(bits) = width(func.dfg.value_type(v)) else { return UNKNOWN };
        if let Some(r) = self.memo.get(&v) {
            return *r;
        }
        let r = self.compute(func, v, bits, depth + 1);
        // Memoize only complete answers (a budget bail is not a fact
        // about the value).
        if depth == 0 || self.work <= MAX_WORK {
            self.memo.insert(v, r);
        }
        r
    }

    fn compute_inner(&mut self, func: &Function, v: Value, bits: u32, depth: u32) -> Option<Range> {
        let full = Range::full(bits);
        let m = umask(bits);
        match func.dfg.value_def(v) {
            ValueDef::Union(..) => None,
            ValueDef::Param(b, idx) => {
                // Join of the incoming args; a value fed by itself plus a
                // constant (a counted loop param) keeps the other side's
                // bound on the side it moves away from.
                if Some(b) == func.layout.entry_block() {
                    return None;
                }
                let mut acc: Option<Range> = None;
                let mut step: Option<i64> = Some(0);
                let mut nonself = 0;
                let args = self.incoming(func, b, idx);
                if args.is_empty() {
                    return None;
                }
                for a in args {
                    let a = func.dfg.resolve_aliases(a);
                    if a == v {
                        continue;
                    }
                    // `v + k`?
                    let mut k = None;
                    if let ValueDef::Result(i, _) = func.dfg.value_def(a)
                        && let InstructionData::Binary { opcode, args: [x, y] } = func.dfg.insts[i]
                    {
                        let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                        k = match opcode {
                            Opcode::Iadd if x == v => iconst(func, y),
                            Opcode::Iadd if y == v => iconst(func, x),
                            Opcode::Isub if x == v => iconst(func, y).and_then(|c| c.checked_neg()),
                            _ => None,
                        };
                    }
                    match k {
                        Some(k) => {
                            step = match step {
                                Some(0) => Some(k),
                                Some(s) if s == k => Some(s),
                                _ => None,
                            };
                        }
                        None => {
                            nonself += 1;
                            let r = self.sub(func, a, depth);
                            acc = Some(acc.map_or(r, |x| x.join(&r)));
                        }
                    }
                }
                let base = acc?;
                if nonself == 0 {
                    return None;
                }
                match step {
                    Some(0) => Some(match self.latch_bounds.get(&v) {
                        Some(lb) => base.meet(lb).unwrap_or(base),
                        None => base,
                    }),
                    // Counting up from `base`: the low bound holds while
                    // it cannot wrap below (it can't: unsigned up-count
                    // only grows until it wraps to 0; so only the signed
                    // low bound is kept when the start is non-negative and
                    // the unsigned one when the step is small enough to
                    // reach the top first — neither is exact under
                    // wrapping, so keep nothing but the obvious: none),
                    // unless `latch_bounds` proved an inductive `[0, hi]`.
                    _ => self.latch_bounds.get(&v).copied(),
                }
            }
            ValueDef::Result(i, ri) => {
                let data = func.dfg.insts[i];
                match data {
                    InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(Range::konst(bits, imm.bits())),
                    InstructionData::Unary { opcode, arg } => {
                        let a = self.sub(func, arg, depth);
                        match opcode {
                            Opcode::Uextend => Some(Range::unsigned(bits, a.ulo, a.uhi)),
                            Opcode::Sextend => Some(Range::signed(bits, a.slo, a.shi)),
                            Opcode::Ireduce => {
                                if a.uhi <= m {
                                    Some(Range::unsigned(bits, a.ulo, a.uhi))
                                } else if a.slo >= smin(bits) && a.shi <= smax(bits) {
                                    Some(Range::signed(bits, a.slo, a.shi))
                                } else {
                                    None
                                }
                            }
                            Opcode::Popcnt => Some(Range::unsigned(bits, 0, bits as u64)),
                            // `clz`/`ctz` of a nonzero value is below
                            // the bit width — `NonZero`'s `ilog2` is
                            // `BITS-1 - lz` = `lz ^ (BITS-1)`.
                            Opcode::Clz | Opcode::Ctz => Some(if a.ulo > 0 {
                                Range::unsigned(bits, 0, bits as u64 - 1)
                            } else {
                                Range::unsigned(bits, 0, bits as u64)
                            }),
                            Opcode::Bmask => Some(full),
                            _ => None,
                        }
                    }
                    InstructionData::Load { opcode, .. } => match opcode {
                        Opcode::Uload8 => Some(Range::unsigned(bits, 0, 0xff)),
                        Opcode::Uload16 => Some(Range::unsigned(bits, 0, 0xffff)),
                        Opcode::Uload32 => Some(Range::unsigned(bits, 0, 0xffff_ffff)),
                        Opcode::Sload8 => Some(Range::signed(bits, -128, 127)),
                        Opcode::Sload16 => Some(Range::signed(bits, -32768, 32767)),
                        Opcode::Sload32 => Some(Range::signed(bits, i32::MIN as i64, i32::MAX as i64)),
                        _ => None,
                    },
                    InstructionData::IntCompare { .. } => Some(Range::unsigned(bits, 0, 1)),
                    InstructionData::Binary { opcode, args: [x, y] } => {
                        let a = self.sub(func, x, depth);
                        let b = self.sub(func, y, depth);
                        let kb = b.is_const();
                        match opcode {
                            // Commutative with a constant on the left.
                            Opcode::Band | Opcode::Bor | Opcode::Bxor | Opcode::Iadd | Opcode::Imul | Opcode::Umin | Opcode::Umax | Opcode::Smin | Opcode::Smax
                                if kb.is_none() && a.is_const().is_some() =>
                            {
                                self.binary(bits, opcode, b, a, a.is_const())
                            }
                            _ => self.binary(bits, opcode, a, b, kb),
                        }
                    }
                    InstructionData::Ternary { opcode: Opcode::Select | Opcode::Bitselect, args: [c, x, y] } if ri == 0 => {
                        if data.opcode() == Opcode::Bitselect {
                            return None;
                        }
                        let a = self.sub(func, x, depth);
                        let b = self.sub(func, y, depth);
                        let _ = c;
                        Some(a.join(&b))
                    }
                    _ => None,
                }
            }
        }
    }

    /// Binary op rule: `a op b`, with `kb` when `b` is a constant.
    fn binary(&mut self, bits: u32, op: Opcode, a: Range, b: Range, kb: Option<u64>) -> Option<Range> {
        let m = umask(bits);
        match op {
            Opcode::Band => {
                let hi = match kb {
                    Some(k) => a.uhi.min(k),
                    None => a.uhi.min(b.uhi),
                };
                Some(Range::unsigned(bits, 0, hi))
            }
            Opcode::Bor => {
                // `x | y >= max(x, y)` — or'ing a nonzero constant in
                // proves the result nonzero (`ctlz`/`cttz` then stay
                // below the bit width). `lo` holds even when `hi` can't
                // be tightened below the top bit.
                let lo = a.ulo.max(b.ulo);
                // Below the next power of two above both tops.
                let top = a.uhi.max(b.uhi);
                if top == m || top.leading_zeros() == 0 {
                    return Some(Range::unsigned(bits, lo, m));
                }
                let hi = if top == 0 { 0 } else { (1u64 << (64 - top.leading_zeros())) - 1 };
                Some(Range::unsigned(bits, lo, hi.min(m)))
            }
            Opcode::Bxor => {
                let top = a.uhi.max(b.uhi);
                if top == m || top.leading_zeros() == 0 {
                    return None;
                }
                let hi = if top == 0 { 0 } else { (1u64 << (64 - top.leading_zeros())) - 1 };
                Some(Range::unsigned(bits, 0, hi.min(m)))
            }
            Opcode::Ushr => {
                let k = kb? & (bits as u64 - 1);
                Some(Range::unsigned(bits, a.ulo >> k, a.uhi >> k))
            }
            Opcode::Sshr => {
                let k = kb? & (bits as u64 - 1);
                Some(Range::signed(bits, a.slo >> k, a.shi >> k))
            }
            Opcode::Ishl => {
                let k = kb? & (bits as u64 - 1);
                if k == 0 {
                    return Some(a);
                }
                if a.uhi.leading_zeros() as u64 + bits as u64 >= 64 + k {
                    Some(Range::unsigned(bits, a.ulo << k, a.uhi << k))
                } else {
                    None
                }
            }
            Opcode::Urem => {
                let k = kb?;
                if k == 0 {
                    return None;
                }
                Some(Range::unsigned(bits, 0, (k - 1).min(a.uhi)))
            }
            Opcode::Udiv => {
                let k = kb?;
                if k == 0 {
                    return None;
                }
                Some(Range::unsigned(bits, a.ulo / k, a.uhi / k))
            }
            Opcode::Umin => Some(Range::unsigned(bits, a.ulo.min(b.ulo), a.uhi.min(b.uhi))),
            Opcode::Umax => Some(Range::unsigned(bits, a.ulo.max(b.ulo), a.uhi.max(b.uhi))),
            Opcode::Smin => Some(Range::signed(bits, a.slo.min(b.slo), a.shi.min(b.shi))),
            Opcode::Smax => Some(Range::signed(bits, a.slo.max(b.slo), a.shi.max(b.shi))),
            Opcode::Iadd => {
                let u = a.uhi.checked_add(b.uhi).filter(|&s| s <= m).map(|_| Range::unsigned(bits, a.ulo + b.ulo, a.uhi + b.uhi));
                let s = a.shi.checked_add(b.shi).filter(|&s| s <= smax(bits)).and_then(|_| a.slo.checked_add(b.slo).filter(|&s| s >= smin(bits))).map(|_| Range::signed(bits, a.slo + b.slo, a.shi + b.shi));
                match (u, s) {
                    (Some(u), Some(s)) => u.meet(&s).or(Some(u)),
                    (Some(u), None) => Some(u),
                    (None, Some(s)) => Some(s),
                    (None, None) => None,
                }
            }
            Opcode::Isub => {
                let u = (a.ulo >= b.uhi).then(|| Range::unsigned(bits, a.ulo - b.uhi, a.uhi - b.ulo));
                let s = a.slo.checked_sub(b.shi).filter(|&s| s >= smin(bits)).and_then(|_| a.shi.checked_sub(b.slo).filter(|&s| s <= smax(bits))).map(|_| Range::signed(bits, a.slo - b.shi, a.shi - b.slo));
                match (u, s) {
                    (Some(u), Some(s)) => u.meet(&s).or(Some(u)),
                    (Some(u), None) => Some(u),
                    (None, Some(s)) => Some(s),
                    (None, None) => None,
                }
            }
            Opcode::Imul => {
                let hi = a.uhi.checked_mul(b.uhi)?;
                if hi > m {
                    return None;
                }
                Some(Range::unsigned(bits, a.ulo.wrapping_mul(b.ulo), hi))
            }
            _ => None,
        }
    }

    /// `(base + k)` decomposition for a narrow affine-recurrence proof.
    fn const_add(&self, func: &Function, v: Value) -> Option<(Value, u64)> {
        let di = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [x, y],
        } = func.dfg.insts[di]
        else {
            return None;
        };
        let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
        if let Some(k) = iconst(func, y) {
            (k >= 0).then_some((x, k as u64))
        } else {
            iconst(func, x).and_then(|k| (k >= 0).then_some((y, k as u64)))
        }
    }

    /// Upper bound obvious from the shape of `v` alone, even when `v`'s
    /// input participates in a data-flow cycle. Unlike `def`, this never
    /// recursively analyzes the opaque input of a mask/narrow load, so it
    /// cannot be poisoned by the cyclic query that needs it.
    fn inherent_ub(&self, func: &Function, v: Value, depth: u32) -> Option<u64> {
        if depth == 0 {
            return None;
        }
        let v = func.dfg.resolve_aliases(v);
        if let Some(k) = iconst(func, v) {
            return (k >= 0).then_some(k as u64);
        }
        match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => match func.dfg.insts[i] {
                InstructionData::Binary {
                    opcode: Opcode::Band,
                    args: [x, y],
                } => {
                    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                    if let Some(k) = iconst(func, y) {
                        return (k >= 0).then_some(k as u64);
                    }
                    if let Some(k) = iconst(func, x) {
                        return (k >= 0).then_some(k as u64);
                    }
                    let a = self.inherent_ub(func, x, depth - 1);
                    let b = self.inherent_ub(func, y, depth - 1);
                    match (a, b) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                }
                InstructionData::Binary {
                    opcode: Opcode::Umin,
                    args: [x, y],
                } => {
                    let a = self.inherent_ub(func, x, depth - 1)?;
                    let b = self.inherent_ub(func, y, depth - 1)?;
                    Some(a.min(b))
                }
                InstructionData::Unary {
                    opcode: Opcode::Uextend,
                    arg,
                } => width(func.dfg.value_type(func.dfg.resolve_aliases(arg))).map(umask),
                InstructionData::Load { opcode, .. } => match opcode {
                    Opcode::Uload8 => Some(0xff),
                    Opcode::Uload16 => Some(0xffff),
                    Opcode::Uload32 => Some(0xffff_ffff),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    /// Bounded affine difference for a counted loop parameter `q` whose
    /// initial value is `base + off` and whose backedge adds `step`.
    /// Returns `off + step·trip_ub`. The trip bound comes from a
    /// sibling zero-based `+1` counter whose increment is compared
    /// signed-less-than a bounded limit on the backedge. This is the
    /// standard byte-chunk matching loop shape; every equality is an
    /// exact machine equality because callers use the result only when
    /// the total stays far below the word width.
    fn counted_diff_ub(
        &mut self,
        func: &Function,
        dt: &DominatorTree,
        q: Value,
        baseq: Value,
        at: Block,
    ) -> Option<u128> {
        let q = func.dfg.resolve_aliases(q);
        let baseq = func.dfg.resolve_aliases(baseq);
        let ValueDef::Param(h, qidx) = func.dfg.value_def(q) else {
            return None;
        };
        let edges = self.param_incoming.get(&(h, qidx))?.clone();
        if edges.len() != 2 {
            return None;
        }
        // Find the backedge `q + step` and the initial edge.
        let mut init = None;
        let mut back = None;
        for (pred, arg) in edges {
            let arg = func.dfg.resolve_aliases(arg?);
            if let Some(ai) = func.dfg.value_def(arg).inst()
                && let InstructionData::Binary {
                    opcode: Opcode::Iadd,
                    args: [x, y],
                } = func.dfg.insts[ai]
            {
                let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                let step = if x == q {
                    iconst(func, y)
                } else if y == q {
                    iconst(func, x)
                } else {
                    None
                };
                if let Some(step) = step.filter(|&k| k > 0) {
                    back = Some((pred, step as u64));
                    continue;
                }
            }
            init = Some((pred, arg));
        }
        let (Some((_, initv)), Some((bp, step))) = (init, back) else {
            return None;
        };
        // The initial value must literally be `baseq + off`, and `baseq`
        // itself must be fixed for the duration of the loop. A value
        // computed in a strictly dominating block is invariant across every
        // iteration; without this, a recomputed or loop-carried "base"
        // would invalidate the affine difference.
        let (ibase, off) = self.const_add(func, initv)?;
        if func.dfg.resolve_aliases(ibase) != baseq {
            return None;
        };
        let base_fixed = match func.dfg.value_def(baseq) {
            ValueDef::Result(i, _) => func
                .layout
                .inst_block(i)
                .is_some_and(|db| db != h && dt.dominates(db, h, &func.layout)),
            ValueDef::Param(db, _) => db != h && dt.dominates(db, h, &func.layout),
            ValueDef::Union(..) => false,
        };
        if !base_fixed {
            return None;
        }
        // Find the sibling counter increment tested by the backedge
        // branch: `brif (counter + 1) <s limit, header, exit`.
        let ti = func.layout.last_inst(bp)?;
        let InstructionData::Brif {
            arg: cond, blocks, ..
        } = func.dfg.insts[ti]
        else {
            return None;
        };
        let d0 = blocks[0].block(&func.dfg.value_lists);
        let d1 = blocks[1].block(&func.dfg.value_lists);
        let arm = if d0 == h && d1 != h {
            true
        } else if d1 == h && d0 != h {
            false
        } else {
            return None;
        };
        let ci = func.dfg.value_def(func.dfg.resolve_aliases(cond)).inst()?;
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: cc0,
            args: [cx, cy],
        } = func.dfg.insts[ci]
        else {
            return None;
        };
        let cc = if arm { cc0 } else { cc0.complement() };
        if cc != IntCC::SignedLessThan {
            return None;
        }
        let nextc = func.dfg.resolve_aliases(cx);
        let limit = func.dfg.resolve_aliases(cy);
        let (cp, one) = self.const_add(func, nextc)?;
        if one != 1 {
            return None;
        }
        let cp = func.dfg.resolve_aliases(cp);
        let ValueDef::Param(ch, cidx) = func.dfg.value_def(cp) else {
            return None;
        };
        if ch != h {
            return None;
        }
        // Same backedge, and the counter's other input is zero.
        let cedges = self.param_incoming.get(&(h, cidx))?.clone();
        let mut ok0 = false;
        let mut okback = false;
        for (pred, arg) in cedges {
            let arg = func.dfg.resolve_aliases(arg?);
            if pred == bp {
                okback = arg == nextc;
            } else {
                ok0 = iconst(func, arg) == Some(0);
            }
        }
        if !ok0 || !okback {
            return None;
        }
        let mut lr = self.at(func, dt, limit, bp);
        if lr.is_full()
            && let Some(u) = self.inherent_ub(func, limit, 8)
        {
            lr = Range::unsigned(lr.bits, 0, u);
        }
        if lr.slo < 0 || lr.uhi == 0 {
            return None;
        }
        // `base` too must be small enough that every affine machine add
        // is the integer add (the caller additionally caps the total).
        // Use a cycle-independent shape bound: the base is commonly a
        // masked position whose input is itself part of the loop cycle.
        let Some(base_ub) = self.inherent_ub(func, baseq, 8) else {
            return None;
        };
        let diff = u128::from(off) + u128::from(step) * u128::from(lr.uhi);
        let qbits = width(func.dfg.value_type(q)).unwrap_or(64);
        let wrap_cap = if qbits >= 64 {
            1u128 << 63
        } else {
            1u128 << qbits
        };
        if u128::from(base_ub) + diff >= wrap_cap {
            return None;
        }
        Some(diff)
    }

    /// A small nonnegative machine integer upper bound, used only for
    /// proving that wide-to-narrow reduction cannot turn nonzero into
    /// zero. This deliberately handles just transparent arithmetic and
    /// the counted affine difference above; unknown remains unknown.
    fn small_ub(
        &mut self,
        func: &Function,
        dt: &DominatorTree,
        v: Value,
        at: Block,
        depth: u32,
    ) -> Option<u128> {
        if depth == 0 {
            return None;
        }
        let v = func.dfg.resolve_aliases(v);
        if let Some(k) = iconst(func, v) {
            return (k >= 0).then_some(k as u128);
        }
        let r = self.at(func, dt, v, at);
        if r.slo >= 0 && r.uhi < (1u64 << 32) {
            return Some(u128::from(r.uhi));
        }
        let di = func.dfg.value_def(v).inst()?;
        match func.dfg.insts[di] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [x, y],
            } => {
                let a = self.small_ub(func, dt, x, at, depth - 1)?;
                let b = self.small_ub(func, dt, y, at, depth - 1)?;
                let s = a.checked_add(b)?;
                let bits = width(func.dfg.value_type(v)).unwrap_or(64);
                let cap = if bits >= 64 { 1u128 << 63 } else { 1u128 << bits };
                (s < cap).then_some(s)
            }
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [x, y],
            } => self.counted_diff_ub(func, dt, x, y, at),
            InstructionData::Binary {
                opcode: Opcode::Band,
                args: [x, y],
            } => {
                // A mask is small even when its input is opaque or part
                // of a cycle.
                let k = iconst(func, x).or_else(|| iconst(func, y))?;
                (k >= 0).then_some((k as u128).min(u128::from(u64::MAX)))
            }
            InstructionData::Binary {
                opcode: Opcode::Ushr,
                args: [x, y],
            } => {
                let a = self.small_ub(func, dt, x, at, depth - 1)?;
                let k = iconst(func, y)?;
                // Any right shift only decreases an unsigned value. Use
                // the tighter bound for an in-range constant, but never
                // assume oversized/masked counts shift by more than they
                // do in the target semantics.
                let bits = width(func.dfg.value_type(v)).unwrap_or(64);
                if k < 0 {
                    None
                } else if (k as u64) < u64::from(bits) {
                    Some(a >> k)
                } else {
                    Some(a)
                }
            }
            InstructionData::Unary {
                opcode: Opcode::Ctz | Opcode::Clz | Opcode::Popcnt,
                ..
            } => width(func.dfg.value_type(v)).map(u128::from),
            _ => None,
        }
    }

    /// `pred` taking the edge to `dest` makes `v` nonzero, when the
    /// terminator is a `brif` whose taken compare arm implies it.
    /// Facts that already hold inside `pred` are the caller's job (`at`);
    /// this covers only the outcome of the edge itself.
    fn edge_nonzero_fact(&self, func: &Function, pred: Block, dest: Block, v: Value) -> bool {
        let Some(t) = func.layout.last_inst(pred) else {
            return false;
        };
        let InstructionData::Brif { arg: c, blocks, .. } = func.dfg.insts[t] else {
            return false;
        };
        let d0 = blocks[0].block(&func.dfg.value_lists);
        let d1 = blocks[1].block(&func.dfg.value_lists);
        let arm = if d0 == dest && d1 != dest {
            true
        } else if d1 == dest && d0 != dest {
            false
        } else {
            return false;
        };
        let c = func.dfg.resolve_aliases(c);
        let v = func.dfg.resolve_aliases(v);
        // `brif x` tests x != 0 directly.
        if c == v && arm {
            return true;
        }
        let Some(ci) = func.dfg.value_def(c).inst() else {
            return false;
        };
        let InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond,
            args,
        } = func.dfg.insts[ci]
        else {
            return false;
        };
        let cc = if arm { cond } else { cond.complement() };
        let (a, b) = (
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
        );
        // After complementing for the taken arm these forms all imply
        // nonzero: `x != 0`, `x >u 0`, `x >s 0`, `x >=u 1`, `x >=s 1`
        // (and the same comparisons written with the constant first).
        let zero_first = iconst(func, a) == Some(0);
        let zero_second = iconst(func, b) == Some(0);
        let one_first = iconst(func, a) == Some(1);
        let one_second = iconst(func, b) == Some(1);
        (a == v
            && zero_second
            && matches!(
                cc,
                IntCC::NotEqual | IntCC::UnsignedGreaterThan | IntCC::SignedGreaterThan
            ))
            || (b == v
                && zero_first
                && matches!(
                    cc,
                    IntCC::NotEqual | IntCC::UnsignedLessThan | IntCC::SignedLessThan
                ))
            || (a == v
                && one_second
                && matches!(
                    cc,
                    IntCC::UnsignedGreaterThanOrEqual | IntCC::SignedGreaterThanOrEqual
                ))
            || (b == v
                && one_first
                && matches!(
                    cc,
                    IntCC::UnsignedLessThanOrEqual | IntCC::SignedLessThanOrEqual
                ))
    }

    /// Is `v` provably nonzero at entry to `at`? This is a proof search,
    /// not merely the interval answer: it follows zero-preserving
    /// operations, treats loop self-edges as induction hypotheses, and
    /// uses edge compare outcomes. Every recursion is depth-bounded and
    /// cycle-cut; failure is always conservative.
    pub fn nonzero_at(&mut self, func: &Function, dt: &DominatorTree, v: Value, at: Block) -> bool {
        let mut active = FxHashSet::default();
        self.nonzero_rec(func, dt, v, at, &mut active, 10)
    }

    fn nonzero_rec(
        &mut self,
        func: &Function,
        dt: &DominatorTree,
        v: Value,
        at: Block,
        active: &mut FxHashSet<(Value, Block)>,
        depth: u32,
    ) -> bool {
        if depth == 0 || !func.dfg.value_is_valid(v) {
            return false;
        }
        let v = func.dfg.resolve_aliases(v);
        if iconst(func, v).is_some_and(|k| k != 0) {
            return true;
        }
        if !active.insert((v, at)) {
            return false;
        }
        let out = self.nonzero_rec_inner(func, dt, v, at, active, depth);
        active.remove(&(v, at));
        out
    }

    fn nonzero_rec_inner(
        &mut self,
        func: &Function,
        dt: &DominatorTree,
        v: Value,
        at: Block,
        active: &mut FxHashSet<(Value, Block)>,
        depth: u32,
    ) -> bool {
        if self.at(func, dt, v, at).ulo >= 1 {
            return true;
        }
        match func.dfg.value_def(v) {
            ValueDef::Param(b, idx) => {
                let Some(edges) = self.param_incoming.get(&(b, idx)).cloned() else {
                    return false;
                };
                // Loop induction: an edge passing the param to itself is
                // nonzero whenever the param already was. Every non-self
                // incoming value still needs a proof at the end of its
                // own predecessor (including that edge's compare outcome).
                let mut nonself = false;
                for (pred, arg) in edges {
                    let Some(arg) = arg else { return false };
                    let arg = func.dfg.resolve_aliases(arg);
                    if arg == v {
                        continue;
                    }
                    nonself = true;
                    if !self.nonzero_rec(func, dt, arg, pred, active, depth - 1)
                        && !self.edge_nonzero_fact(func, pred, b, arg)
                    {
                        return false;
                    }
                }
                nonself
            }
            ValueDef::Result(i, _) => match func.dfg.insts[i] {
                InstructionData::Unary {
                    opcode: Opcode::Uextend | Opcode::Sextend,
                    arg,
                } => self.nonzero_rec(func, dt, arg, at, active, depth - 1),
                InstructionData::Unary {
                    opcode: Opcode::Ireduce,
                    arg,
                } => {
                    if !self.nonzero_rec(func, dt, arg, at, active, depth - 1) {
                        return false;
                    }
                    // Truncation preserves nonzero when the source value
                    // is representable in the destination width, either as
                    // an unsigned or as a two's-complement signed value.
                    let tb = width(func.dfg.value_type(v)).unwrap_or(0);
                    if tb == 0 {
                        return false;
                    }
                    let r = self.at(func, dt, arg, at);
                    r.uhi <= umask(tb)
                        || (r.slo >= smin(tb) && r.shi <= smax(tb))
                        || self
                            .small_ub(func, dt, arg, at, 8)
                            .is_some_and(|u| u <= u128::from(umask(tb)))
                }
                InstructionData::Binary { opcode, args } => match opcode {
                    Opcode::Umax | Opcode::Bor => {
                        self.nonzero_rec(func, dt, args[0], at, active, depth - 1)
                            || self.nonzero_rec(func, dt, args[1], at, active, depth - 1)
                    }
                    Opcode::Umin => {
                        self.nonzero_rec(func, dt, args[0], at, active, depth - 1)
                            && self.nonzero_rec(func, dt, args[1], at, active, depth - 1)
                    }
                    _ => false,
                },
                InstructionData::Ternary {
                    opcode: Opcode::Select,
                    args: [_, x, y],
                } => {
                    self.nonzero_rec(func, dt, x, at, active, depth - 1)
                        && self.nonzero_rec(func, dt, y, at, active, depth - 1)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Incoming edge args of param `idx` of `b`. Whole-layout scan —
    /// call only under `def`'s per-value memo, never from a per-query
    /// recursion (`param_src` covers the single-source query).
    fn incoming(&self, func: &Function, b: Block, idx: usize) -> Vec<Value> {
        let mut out = Vec::new();
        for pb in func.layout.blocks() {
            let Some(t) = func.layout.last_inst(pb) else { continue };
            let data = &func.dfg.insts[t];
            if !data.opcode().is_branch() {
                continue;
            }
            for bc in data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) == b {
                    if let Some(cranelift_codegen::ir::BlockArg::Value(v)) = bc.args(&func.dfg.value_lists).nth(idx) {
                        out.push(v);
                    } else {
                        return Vec::new();
                    }
                }
            }
        }
        out
    }

    /// Disable the precomputed `FactVars` filter after an in-place DFG
    /// mutation so `fact` inspects current compare instructions live.
    pub fn invalidate_fact_vars(&mut self) {
        self.fact_vars_valid = false;
    }

    /// Range of `v` at the entry of `at`: the definition range refined by
    /// the compare facts of dominating single-predecessor edges.
    pub fn at(&mut self, func: &Function, dt: &DominatorTree, v: Value, at: Block) -> Range {
        self.at_d(func, dt, v, at, 0)
    }

    /// `at` at transitive-fact depth `depth`: an edge fact's `other`
    /// operand bounds conditionally too — `i < len` where `len < 5` on
    /// a dominating `!spilled` edge gives `i ≤ 3` (SmallVec's inline
    /// arm: `z.data[i]` stays inside `[v0+8, v0+40)`, disjoint from the
    /// `len` field). Depth-capped; the memoized range is the depth-0
    /// answer, which any depth may reuse (a shallower query's bound is
    /// only ever as strong).
    fn at_d(&mut self, func: &Function, dt: &DominatorTree, v: Value, at: Block, depth: u32) -> Range {
        const MAX_TRANS_DEPTH: u32 = 4;
        let v = func.dfg.resolve_aliases(v);
        if let Some(&r) = self.at_memo.get(&(v, at)) {
            return r;
        }
        let mut r = self.def(func, v);
        let Some(bits) = width(func.dfg.value_type(v)) else {
            if depth == 0 {
                self.at_memo.insert((v, at), r);
            }
            return r;
        };
        if let Some(&(guard_b, gr)) = self.coupled_dom_bounds.get(&v)
            && dt.block_dominates(guard_b, at)
            && let Some(m) = r.meet(&gr)
        {
            r = m;
        }
        let fact_loc = if self.fact_vars_valid {
            self.fact_vars.get(&v).copied()
        } else {
            Some(FactLoc::Many(u32::MAX))
        };
        if let Some(loc) = fact_loc {
            let mut b = at;
            let mut hops = 0;
            let mut rem = match loc {
                FactLoc::One(_) => 1,
                FactLoc::Many(n) => n,
            };
            let only_block = match loc {
                FactLoc::One(fb) => Some(fb),
                FactLoc::Many(_) => None,
            };
            let edge_fact = Rc::clone(&self.edge_fact);
            let edge_facts_multi = Rc::clone(&self.edge_facts_multi);
            loop {
                if only_block.is_none_or(|fb| fb == b) {
                    let mut matched_block = false;
                    if let Some((c, arm, arg_map, fv)) = edge_fact.get(&b)
                        && (!self.fact_vars_valid || fv.contains(v))
                    {
                        matched_block = true;
                        if let Some(f) = self.fact(func, *c, *arm, v, bits, arg_map, &mut |s: &mut Self, f2, o| {
                            if depth < MAX_TRANS_DEPTH {
                                s.at_d(f2, dt, o, b, depth + 1)
                            } else {
                                s.def(f2, o)
                            }
                        }) {
                            if let Some(m) = r.meet(&f) {
                                r = m;
                            }
                        }
                    }
                    if let Some(edges) = edge_facts_multi.get(&b) {
                        // Each edge's fact is conditional on arriving via that
                        // edge: `v` at `b` is the JOIN of the per-edge ranges
                        // (unconditional), but only when every edge yields a
                        // bound — one that can't leaves `v` unrestricted.
                        let all_hit = !self.fact_vars_valid
                            || edges.iter().all(|(_, _, _, fv)| fv.contains(v));
                        if all_hit {
                            matched_block = true;
                            let mut u = None;
                            for (c, arm, arg_map, _) in edges.iter() {
                                match self.fact(func, *c, *arm, v, bits, arg_map, &mut |s: &mut Self, f2, o| {
                                    if depth < MAX_TRANS_DEPTH {
                                        s.at_d(f2, dt, o, b, depth + 1)
                                    } else {
                                        s.def(f2, o)
                                    }
                                }) {
                                    Some(f) => {
                                        u = Some(u.map_or(f, |u: Range| u.join(&f)));
                                    }
                                    None => {
                                        u = None;
                                        break;
                                    }
                                }
                            }
                            if let Some(u) = u
                                && let Some(m) = r.meet(&u)
                            {
                                r = m;
                            }
                        }
                    }
                    if self.fact_vars_valid && matched_block {
                        rem -= 1;
                        if rem == 0 {
                            break;
                        }
                    }
                }
                hops += 1;
                if hops > MAX_FACT_HOPS {
                    break;
                }
                match dt.idom(b) {
                    Some(i) => b = i,
                    None => break,
                }
                if b == at {
                    break;
                }
            }
        }
        if depth < MAX_TRANS_DEPTH {
            // Peel single-source block params (`param_src`): when a param
            // always equals one dominating value `s`, refine with `s`'s
            // block-refined range (e.g. `iadd(band(pos, 0x7fff), len)`
            // threaded across a split bounds-check block in `miniz_oxide`).
            let mut dv = v;
            if !self.param_src.is_empty() {
                for _ in 0..8 {
                    if let Some(&src) = self.param_src.get(&dv)
                        && src != dv
                    {
                        dv = func.dfg.resolve_aliases(src);
                    } else {
                        break;
                    }
                }
            }
            if dv != v {
                let rf = self.at_d(func, dt, dv, at, depth + 1);
                if let Some(m) = r.meet(&rf) {
                    r = m;
                }
            } else if let ValueDef::Result(i, _) = func.dfg.value_def(v) {
                let refined = match func.dfg.insts[i] {
                    InstructionData::Binary {
                        opcode: op @ (Opcode::Iadd | Opcode::Isub),
                        args: [x, y],
                    } => {
                        let a = self.at_d(func, dt, x, at, depth + 1);
                        let b = self.at_d(func, dt, y, at, depth + 1);
                        let kb = b.is_const();
                        if op == Opcode::Iadd && kb.is_none() && a.is_const().is_some() {
                            self.binary(bits, op, b, a, a.is_const())
                        } else {
                            self.binary(bits, op, a, b, kb)
                        }
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Ishl,
                        args: [x, y],
                    } if pliron_cfg::env_is("PLIRON_VRP_LATCH_RANGE", "1") => {
                        let a = self.at_d(func, dt, x, at, depth + 1);
                        let b = self.at_d(func, dt, y, at, depth + 1);
                        self.binary(bits, Opcode::Ishl, a, b, b.is_const())
                    }
                    InstructionData::Unary {
                        opcode: Opcode::Uextend,
                        arg,
                    } => {
                        let a = self.at_d(func, dt, arg, at, depth + 1);
                        Some(Range::unsigned(bits, a.ulo, a.uhi))
                    }
                    _ => None,
                };
                if let Some(rf) = refined
                    && let Some(m) = r.meet(&rf)
                {
                    r = m;
                }
            }
        }
        if depth == 0 {
            self.at_memo.insert((v, at), r);
        }
        r
    }

    /// What `brif c` taking arm `arm` says about `v`. `arg_map` renames
    /// the edge's branch args to the dest block's params so the fact
    /// reaches values bound on the edge. `ob` bounds the compare's other
    /// operand — unconditional definition ranges normally, an `at_d`
    /// recursion when the caller wants transitive edge facts.
    fn fact(&mut self, func: &Function, c: Value, arm: bool, v: Value, bits: u32, arg_map: &FxHashMap<Value, Value>, ob: &mut dyn FnMut(&mut Self, &Function, Value) -> Range) -> Option<Range> {
        // `c` itself (or the param it binds on this edge): 0 on the
        // false arm, nonzero on the true (brif tests != 0 at any width).
        let map = |u: Value| {
            if arg_map.is_empty() {
                u
            } else {
                arg_map.get(&u).copied().unwrap_or(u)
            }
        };
        if map(c) == v {
            return Some(if arm {
                Range::unsigned(bits, 1, umask(bits))
            } else {
                Range::konst(bits, 0)
            });
        }
        let ci = func.dfg.value_def(c).inst()?;
        let (cc, x, y) = match func.dfg.insts[ci] {
            InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: [x, y] } => (cond, func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y)),
            _ => return None,
        };
        let x = map(x);
        let y = map(y);
        // A poisoned operand (self-edge old binding) invalidates the fact.
        if !func.dfg.value_is_valid(x) || !func.dfg.value_is_valid(y) {
            return None;
        }
        let (cc, other, sub_k) = if x == v {
            (cc, y, 0u64)
        } else if y == v {
            (cc.swap_args(), x, 0u64)
        } else {
            // Back-propagate `(v - k) <u C` / `(v - k) <=u C` / `(v - k) == C`
            // (including `v + (-k)` after egraph canonicalization).
            let m = umask(bits);
            let sub_of = |cand: Value| -> Option<u64> {
                let raw = func.dfg.resolve_aliases(cand);
                if width(func.dfg.value_type(raw)) != Some(bits) {
                    return None;
                }
                let di = func.dfg.value_def(raw).inst()?;
                let (base, k) = match func.dfg.insts[di] {
                    InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: [a, b],
                    } => {
                        let k = (iconst(func, b)? as u64) & m;
                        (func.dfg.resolve_aliases(a), k)
                    }
                    InstructionData::Binary {
                        opcode: Opcode::Iadd,
                        args: [a, b],
                    } => {
                        if let Some(c) = iconst(func, b) {
                            (func.dfg.resolve_aliases(a), (c.wrapping_neg() as u64) & m)
                        } else if let Some(c) = iconst(func, a) {
                            (func.dfg.resolve_aliases(b), (c.wrapping_neg() as u64) & m)
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                };
                if k == 0 {
                    return None;
                }
                let mapped = map(base);
                (func.dfg.value_is_valid(mapped) && mapped == v).then_some(k)
            };
            // Match against the pre-renamed icmp operands (`x`/`y` already
            // checked != v; if `x` wasn't renamed by `arg_map`, inspect it).
            let InstructionData::IntCompare { args: [rx, ry], .. } = func.dfg.insts[ci] else {
                return None;
            };
            if let Some(k) = sub_of(rx) {
                (cc, y, k)
            } else if let Some(k) = sub_of(ry) {
                (cc.swap_args(), x, k)
            } else {
                return None;
            }
        };
        let cc = if arm { cc } else { cc.complement() };
        let o = ob(self, func, other);
        let m = umask(bits);
        if sub_k != 0 {
            // Modular interval inversion: for `0 < k <= m` and `k + hi <= m`,
            // `(v - k) mod 2^bits <= hi` holds iff `v in [k, k + hi]` (no
            // separate `v >= k` needed since `v < k` wraps to `>= 2^bits - k > hi`).
            return match cc {
                IntCC::Equal => {
                    let lo = (o.ulo as u128).checked_add(sub_k as u128)?;
                    let hi = (o.uhi as u128).checked_add(sub_k as u128)?;
                    (hi <= m as u128).then(|| Range::unsigned(bits, lo as u64, hi as u64))
                }
                IntCC::UnsignedLessThan => {
                    let hi = o.uhi.checked_sub(1)?;
                    let top = (sub_k as u128) + (hi as u128);
                    (top <= m as u128).then(|| Range::unsigned(bits, sub_k, top as u64))
                }
                IntCC::UnsignedLessThanOrEqual => {
                    let top = (sub_k as u128) + (o.uhi as u128);
                    (top <= m as u128).then(|| Range::unsigned(bits, sub_k, top as u64))
                }
                _ => None,
            };
        }
        Some(match cc {
            IntCC::Equal => o,
            // `x != k` tightens one side only when k sits at a domain
            // edge: != 0 / != umax bound the unsigned side, != smin /
            // != smax the signed. Anything else is not an interval.
            IntCC::NotEqual => {
                let k = o.is_const()?;
                if k == 0 {
                    Range::unsigned(bits, 1, m)
                } else if k == m {
                    Range::unsigned(bits, 0, m - 1)
                } else {
                    let sk = sext(k, bits);
                    if sk == smin(bits) {
                        Range::signed(bits, smin(bits) + 1, smax(bits))
                    } else if sk == smax(bits) {
                        Range::signed(bits, smin(bits), smax(bits) - 1)
                    } else {
                        return None;
                    }
                }
            }
            IntCC::UnsignedLessThan => Range::unsigned(bits, 0, o.uhi.checked_sub(1)?),
            IntCC::UnsignedLessThanOrEqual => Range::unsigned(bits, 0, o.uhi),
            IntCC::UnsignedGreaterThan => Range::unsigned(bits, o.ulo.checked_add(1).filter(|&x| x <= m)?, m),
            IntCC::UnsignedGreaterThanOrEqual => Range::unsigned(bits, o.ulo, m),
            IntCC::SignedLessThan => Range::signed(bits, smin(bits), o.shi.checked_sub(1)?),
            IntCC::SignedLessThanOrEqual => Range::signed(bits, smin(bits), o.shi),
            IntCC::SignedGreaterThan => Range::signed(bits, o.slo.checked_add(1)?, smax(bits)),
            IntCC::SignedGreaterThanOrEqual => Range::signed(bits, o.slo, smax(bits)),
        })
    }

    // ---- correlated-difference facts ----
    //
    // `at()` refines one value at a time; it cannot use a dominating
    // `idx < end - min(end, k)` guard to decide `idx + j < end`.
    // `implied` instead treats each dominating edge compare as an
    // integer inequality and bounds `D = yb - xb`, which decides the
    // sign of `x - y = (kx - ky) - D` for `x = xb + kx`, `y = yb + ky`.
    // Every reconstructed side needs a no-wrap certificate (`fits` on
    // the `at()`-refined range): machine `b + k` equals the integer
    // `b + k` only when `b`'s range plus `k` stays inside `0..=m`.

    /// `v` as the integer `cx·xb + cy·yb + t` evaluated at `cb`, or
    /// None. `cx`/`cy` are small (usually ±1); constructions that can
    /// wrap or aren't affine in the bases fail.
    fn lin(&mut self, func: &Function, dt: &DominatorTree, v: Value, xb: Value, yb: Value, cb: Block, depth: u32) -> Option<(i32, i32, i128)> {
        let v = func.dfg.resolve_aliases(v);
        if v == xb {
            return Some((1, 0, 0));
        }
        if v == yb {
            return Some((0, 1, 0));
        }
        let v = self.resolve_param(func, v);
        if v == xb {
            return Some((1, 0, 0));
        }
        if v == yb {
            return Some((0, 1, 0));
        }
        let bits = width(func.dfg.value_type(v))?;
        let r = self.at(func, dt, v, cb);
        if let Some(k) = r.is_const() {
            return Some((0, 0, k as i128));
        }
        if depth == 0 {
            return None;
        }
        let (b, o) = strip_add(func, v, STRIP_DEPTH);
        if b != v {
            if !fits(umask(bits), &self.at(func, dt, b, cb), o) {
                return None;
            }
            let (cx, cy, t) = self.lin(func, dt, b, xb, yb, cb, depth - 1)?;
            return Some((cx, cy, t + o));
        }
        if let ValueDef::Result(i, _) = func.dfg.value_def(v)
            && let InstructionData::Binary { opcode: Opcode::Isub, args: [p, q] } = func.dfg.insts[i]
        {
            let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
            if self.no_wrap_sub(func, p, q) {
                let (cx1, cy1, t1) = self.lin(func, dt, p, xb, yb, cb, depth - 1)?;
                let (cx2, cy2, t2) = self.lin(func, dt, q, xb, yb, cb, depth - 1)?;
                return Some((cx1 - cx2, cy1 - cy2, t1 - t2));
            }
        }
        None
    }

    /// `isub p, q` computes the nonnegative integer `p - q` (no wrap):
    /// `q <= p` for every value, from ranges or `q`'s shape.
    fn no_wrap_sub(&mut self, func: &Function, p: Value, q: Value) -> bool {
        if self.def(func, q).uhi <= self.def(func, p).ulo {
            return true;
        }
        let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
        let ValueDef::Result(i, _) = func.dfg.value_def(q) else { return false };
        match func.dfg.insts[i] {
            // `min(p,·) <= p`, `p & · <= p`, `p % · <= p`, `p >> · <= p`.
            InstructionData::Binary { opcode, args: [x, y] } => {
                let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                match opcode {
                    Opcode::Umin | Opcode::Band | Opcode::Urem => x == p || y == p,
                    Opcode::Ushr => x == p,
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// `q` is `umin(p, k)`: the value `q` is forced to whenever
    /// `p - q > 0` is known (satisfiability: `p - min(p,k) >= 1` needs
    /// `p > k`, so `min(p,k) = k`).
    fn umin_bound(&self, func: &Function, p: Value, q: Value) -> Option<i64> {
        let p = func.dfg.resolve_aliases(p);
        let ValueDef::Result(i, _) = func.dfg.value_def(func.dfg.resolve_aliases(q)) else { return None };
        if let InstructionData::Binary { opcode: Opcode::Umin, args: [x, y] } = func.dfg.insts[i] {
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            if x == p {
                return iconst(func, y);
            }
            if y == p {
                return iconst(func, x);
            }
        }
        None
    }

    /// `A - B` expressed in `D = yb - xb`: returns `(cy, t)` with
    /// `A - B = cy·D + t`, `cy` ±1 — the only coefficients that decide
    /// the sign from a `D` bound.
    fn diff_term(&mut self, func: &Function, dt: &DominatorTree, a: Value, b: Value, xb: Value, yb: Value, cb: Block) -> Option<(i32, i128)> {
        let (cxa, cya, ta) = self.lin(func, dt, a, xb, yb, cb, LIN_DEPTH)?;
        let (cxb, cyb, tb) = self.lin(func, dt, b, xb, yb, cb, LIN_DEPTH)?;
        let (cx, cy) = (cxa - cxb, cya - cyb);
        if cx + cy != 0 || cy.abs() != 1 {
            return None;
        }
        Some((cy, ta - tb))
    }

    /// `A cc (P - Q)`: `P - Q` a certified nonnegative integer whose
    /// `lin` failed (the `umin`-clamped remainder idiom). Bounds `D`
    /// through `P - A` vs `Q`'s range.
    fn sub_diff(&mut self, func: &Function, dt: &DominatorTree, a: Value, b: Value, cc: IntCC, xb: Value, yb: Value, cb: Block, lo: &mut i128, hi: &mut i128) {
        let b = self.resolve_param(func, b);
        let ValueDef::Result(i, _) = func.dfg.value_def(b) else { return };
        let InstructionData::Binary { opcode: Opcode::Isub, args: [p, q] } = func.dfg.insts[i] else { return };
        let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
        if !self.no_wrap_sub(func, p, q) {
            return;
        }
        let Some((1, 0, at_)) = self.lin(func, dt, a, xb, yb, cb, LIN_DEPTH) else { return };
        let Some((0, 1, pt)) = self.lin(func, dt, p, xb, yb, cb, LIN_DEPTH) else { return };
        // `A cc (P - Q)` ⇔ `A + Q - P cc 0` ⇔ `Q - (D + pt - at_) cc 0`
        // — bounds on `Q` transfer to `D`. `e = at_ - pt`.
        let e = at_ - pt;
        let rq = self.at(func, dt, q, cb);
        let (mut qlo, qhi) = (rq.ulo as i128, rq.uhi as i128);
        match cc {
            // `A < P - Q` ⇒ `P - A > Q` ⇒ `D + pt - at_ >= Q + 1`; with
            // `q = umin(p, k)` satisfiability forces `q = k`.
            IntCC::UnsignedLessThan => {
                if let Some(k) = self.umin_bound(func, p, q) {
                    qlo = qlo.max(k as i128);
                }
                *lo = (*lo).max(e + qlo + 1)
            }
            IntCC::UnsignedLessThanOrEqual => *lo = (*lo).max(e + qlo),
            // `A >= P - Q` ⇔ `P - A <= Q` ⇒ `D <= at_ - pt + qhi`.
            IntCC::UnsignedGreaterThanOrEqual => *hi = (*hi).min(e + qhi),
            IntCC::UnsignedGreaterThan => *hi = (*hi).min(e + qhi - 1),
            // `A = P - Q` ⇔ `D = at_ - pt + Q`.
            IntCC::Equal => {
                *lo = (*lo).max(e + qlo);
                *hi = (*hi).min(e + qhi);
            }
            _ => {}
        }
    }

    /// `cy·D + t cc 0` narrows `[lo, hi]` for `D`.
    fn cmp_bound(cc: IntCC, cy: i32, t: i128, lo: &mut i128, hi: &mut i128) {
        match (cy, cc) {
            (1, IntCC::UnsignedLessThan) => *hi = (*hi).min(-t - 1),
            (1, IntCC::UnsignedLessThanOrEqual) => *hi = (*hi).min(-t),
            (1, IntCC::UnsignedGreaterThan) => *lo = (*lo).max(-t + 1),
            (1, IntCC::UnsignedGreaterThanOrEqual) => *lo = (*lo).max(-t),
            (-1, IntCC::UnsignedLessThan) => *lo = (*lo).max(t + 1),
            (-1, IntCC::UnsignedLessThanOrEqual) => *lo = (*lo).max(t),
            (-1, IntCC::UnsignedGreaterThan) => *hi = (*hi).min(t - 1),
            (-1, IntCC::UnsignedGreaterThanOrEqual) => *hi = (*hi).min(t),
            (_, IntCC::Equal) => {
                let d = if cy == 1 { -t } else { t };
                *lo = (*lo).max(d);
                *hi = (*hi).min(d);
            }
            _ => {}
        }
    }

    /// `v` behind single-source block-param bindings: when a param's
    /// non-self incoming args all name one value (precomputed in
    /// `param_src`), the param is that value for analysis purposes.
    /// Bounded chain.
    fn resolve_param(&self, func: &Function, mut v: Value) -> Value {
        for _ in 0..8 {
            v = func.dfg.resolve_aliases(v);
            match self.param_src.get(&v) {
                Some(&w) => v = w,
                None => return v,
            }
        }
        v
    }

    /// One dominating edge compare's contribution to `[lo, hi]` for
    /// `D = yb - xb` at edge-dest block `cb`.
    fn edge_diff(&mut self, func: &Function, dt: &DominatorTree, c: Value, arm: bool, xb: Value, yb: Value, cb: Block, arg_map: &FxHashMap<Value, Value>, lo: &mut i128, hi: &mut i128) {
        let Some(ci) = func.dfg.value_def(func.dfg.resolve_aliases(c)).inst() else { return };
        let InstructionData::IntCompare { opcode: Opcode::Icmp, cond: cc0, args: [a2, b2] } = func.dfg.insts[ci] else { return };
        let cc0 = if arm { cc0 } else { cc0.complement() };
        for (a, b, cc) in [(a2, b2, cc0), (b2, a2, cc0.swap_args())] {
            let a = arg_map.get(&a).copied().unwrap_or(a);
            let b = arg_map.get(&b).copied().unwrap_or(b);
            if !func.dfg.value_is_valid(a) || !func.dfg.value_is_valid(b) {
                continue;
            }
            if let Some((cy, t)) = self.diff_term(func, dt, a, b, xb, yb, cb) {
                Self::cmp_bound(cc, cy, t, lo, hi);
                continue;
            }
            self.sub_diff(func, dt, a, b, cc, xb, yb, cb, lo, hi);
        }
    }

    /// What `brif c` arm `arm` says about `x == y` on that edge:
    /// Some(true) provably equal, Some(false) provably different —
    /// the relations interval facts can't express (`x != y` for
    /// non-constant `y`). `arg_map` is as in `fact`.
    fn edge_rel(&mut self, func: &Function, c: Value, arm: bool, arg_map: &FxHashMap<Value, Value>, x: Value, y: Value) -> Option<bool> {
        // `c` bound to a param: pv = 0 on the false arm, nonzero on the
        // true. `pv == other` settles when `other` is a constant (0 is
        // decided on both arms; nonzero only on the false arm).
        if let Some(&pv) = arg_map.get(&c) {
            for (q, other) in [(x, y), (y, x)] {
                if q != pv {
                    continue;
                }
                if let Some(ko) = iconst(func, other) {
                    if !arm {
                        return Some(ko == 0);
                    }
                    if ko == 0 {
                        return Some(false);
                    }
                }
            }
        }
        let ci = func.dfg.value_def(c).inst()?;
        let InstructionData::IntCompare { opcode: Opcode::Icmp, cond: cc0, args: [a2, b2] } = func.dfg.insts[ci] else { return None };
        let cc = if arm { cc0 } else { cc0.complement() };
        let a = func.dfg.resolve_aliases(a2);
        let b = func.dfg.resolve_aliases(b2);
        let a = arg_map.get(&a).copied().unwrap_or(a);
        let b = arg_map.get(&b).copied().unwrap_or(b);
        if !func.dfg.value_is_valid(a) || !func.dfg.value_is_valid(b) {
            return None;
        }
        let a = self.resolve_param(func, a);
        let b = self.resolve_param(func, b);
        for (a, b, cc) in [(a, b, cc), (b, a, cc.swap_args())] {
            if a != x {
                continue;
            }
            // Fact `x cc y` settles `x == y` for eq/ne/strict order.
            if b == y {
                return match cc {
                    IntCC::Equal => Some(true),
                    IntCC::NotEqual
                    | IntCC::UnsignedLessThan
                    | IntCC::UnsignedGreaterThan
                    | IntCC::SignedLessThan
                    | IntCC::SignedGreaterThan => Some(false),
                    _ => None,
                };
            }
            // `x cc k` settles `x == y` when `y` is a constant.
            if let (Some(kb), Some(ky)) = (iconst(func, b), iconst(func, y)) {
                return match cc {
                    IntCC::Equal => Some(kb == ky),
                    IntCC::NotEqual
                    | IntCC::UnsignedLessThan
                    | IntCC::UnsignedGreaterThan
                    | IntCC::SignedLessThan
                    | IntCC::SignedGreaterThan => {
                        if kb == ky { Some(false) } else { None }
                    }
                    _ => None,
                };
            }
        }
        None
    }

    /// `x == y` decided by dominating edge facts. Single-pred edges
    /// prove relations on entry to their dest; a multi-pred block's
    /// edges must all agree (the unproven edge would admit anything).
    pub fn known_rel(&mut self, func: &Function, dt: &DominatorTree, x: Value, y: Value, at: Block) -> Option<bool> {
        let x = self.resolve_param(func, x);
        let y = self.resolve_param(func, y);
        if x == y {
            return Some(true);
        }
        let mut b = at;
        let mut hops = 0;
        let edge_fact = Rc::clone(&self.edge_fact);
        let edge_facts_multi = Rc::clone(&self.edge_facts_multi);
        loop {
            if let Some((c, arm, arg_map, _)) = edge_fact.get(&b) {
                if let Some(r) = self.edge_rel(func, *c, *arm, arg_map, x, y) {
                    return Some(r);
                }
            }
            if let Some(edges) = edge_facts_multi.get(&b) {
                let mut verdict = None;
                let mut ok = true;
                for (c, arm, arg_map, _) in edges.iter() {
                    match self.edge_rel(func, *c, *arm, arg_map, x, y) {
                        Some(v) if verdict.is_none_or(|w| w == v) => verdict = Some(v),
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    return verdict;
                }
            }
            hops += 1;
            if hops > MAX_FACT_HOPS {
                return None;
            }
            match dt.idom(b) {
                Some(i) => b = i,
                None => return None,
            }
            if b == at {
                return None;
            }
        }
    }

    /// Integer bounds `[lo, hi]` on `yb - xb` at `at`: the `at()` ranges
    /// plus every dominating edge compare that mentions the bases.
    fn diff_bounds(&mut self, func: &Function, dt: &DominatorTree, xb: Value, yb: Value, rx: &Range, ry: &Range, at: Block) -> (i128, i128) {
        let mut lo = ry.ulo as i128 - rx.uhi as i128;
        let mut hi = ry.uhi as i128 - rx.ulo as i128;
        let mut b = at;
        let mut hops = 0;
        let edge_fact = Rc::clone(&self.edge_fact);
        let edge_facts_multi = Rc::clone(&self.edge_facts_multi);
        loop {
            if let Some((c, arm, arg_map, _)) = edge_fact.get(&b) {
                self.edge_diff(func, dt, *c, *arm, xb, yb, b, arg_map, &mut lo, &mut hi);
            }
            if let Some(edges) = edge_facts_multi.get(&b) {
                // Per-edge bounds are conditional on the arrival path:
                // `D` at `b` is the union (widening) of them.
                let mut elo = i128::MAX;
                let mut ehi = i128::MIN;
                for (c, arm, arg_map, _) in edges.iter() {
                    let (mut l, mut h) = (lo, hi);
                    self.edge_diff(func, dt, *c, *arm, xb, yb, b, arg_map, &mut l, &mut h);
                    elo = elo.min(l);
                    ehi = ehi.max(h);
                }
                lo = elo;
                hi = ehi;
            }
            hops += 1;
            if hops > DIFF_HOPS {
                break;
            }
            match dt.idom(b) {
                Some(i) => b = i,
                None => break,
            }
            if b == at {
                break;
            }
        }
        (lo, hi)
    }

    /// `x cc y` at `at` decided by correlated facts. `x = xb + kx`,
    /// `y = yb + ky` non-wrapping at `at` makes `x - y` the integer
    /// `(kx - ky) - D` with `D = yb - xb`; unsigned compares are plain
    /// sign tests on that difference. The `D` bounds themselves certify
    /// the strips: `D >= d` gives `xb <= yb - d`, so `kx <= d` cannot
    /// wrap even when `xb`'s own range is full. Signed compares need
    /// signed-range reasoning not done here.
    pub fn implied(&mut self, func: &Function, dt: &DominatorTree, cc: IntCC, x: Value, y: Value, at: Block) -> Option<bool> {
        let x = func.dfg.resolve_aliases(x);
        let y = func.dfg.resolve_aliases(y);
        if let Some(r) = self.implied_core(func, dt, cc, x, y, at) {
            return Some(r);
        }
        static VRP_ULE: pliron_cfg::EnvMemo<bool> =
            pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VRP_ULE", "1"));
        if *VRP_ULE {
            if let Some(r) = self.implied_ule_x(func, dt, cc, x, y, at) {
                return Some(r);
            }
            if let Some(r) = self.implied_ule_x(func, dt, cc.swap_args(), y, x, at) {
                return Some(r);
            }
        }
        None
    }

    /// If `x <=u w` (via `uextend(ireduce(w))` or `band(w, k)`), use a proven
    /// unsigned bound on `w` against `y` (`SparseSet::insert` checks
    /// `i < dense.len()` then `StateID::new_unchecked(i) < dense.len()`).
    fn implied_ule_x(
        &mut self,
        func: &Function,
        dt: &DominatorTree,
        cc: IntCC,
        x: Value,
        y: Value,
        at: Block,
    ) -> Option<bool> {
        let (test_cc, result) = match cc {
            IntCC::UnsignedLessThan => (IntCC::UnsignedLessThan, true),
            IntCC::UnsignedLessThanOrEqual => (IntCC::UnsignedLessThanOrEqual, true),
            IntCC::UnsignedGreaterThanOrEqual => (IntCC::UnsignedLessThan, false),
            IntCC::UnsignedGreaterThan => (IntCC::UnsignedLessThanOrEqual, false),
            _ => return None,
        };
        let mut cur = x;
        for _ in 0..4 {
            let Some(w) = unwrap_ule(func, cur) else { break };
            if self.implied_core(func, dt, test_cc, w, y, at) == Some(true) {
                return Some(result);
            }
            cur = w;
        }
        None
    }

    fn implied_core(&mut self, func: &Function, dt: &DominatorTree, cc: IntCC, x: Value, y: Value, at: Block) -> Option<bool> {
        // eq/ne: edge facts (`x != bound` on every way in, `x == y`
        // proven) decide what the intervals cannot.
        if matches!(cc, IntCC::Equal | IntCC::NotEqual)
            && let Some(eq) = self.known_rel(func, dt, x, y, at)
        {
            return Some(if cc == IntCC::Equal { eq } else { !eq });
        }
        let bits = width(func.dfg.value_type(x))?;
        if Some(bits) != width(func.dfg.value_type(y)) {
            return None;
        }
        let m = umask(bits) as i128;
        let (xb, kx) = strip_add(func, x, STRIP_DEPTH);
        let (yb, ky) = strip_add(func, y, STRIP_DEPTH);
        let (rx, ry) = (self.at(func, dt, xb, at), self.at(func, dt, yb, at));
        let (lo, hi) = if xb == yb {
            (0, 0)
        } else {
            self.diff_bounds(func, dt, xb, yb, &rx, &ry, at)
        };
        // Effective base ranges under the `D` bounds: `xb <= yb - lo`
        // etc. `x = xb + kx` is non-wrapping iff the whole effective
        // interval shifted by `kx` stays in `0..=m`.
        let xlo = (rx.ulo as i128).max(ry.ulo as i128 - hi);
        let xhi = (rx.uhi as i128).min(ry.uhi as i128 - lo);
        let ylo = (ry.ulo as i128).max(rx.ulo as i128 + lo);
        let yhi = (ry.uhi as i128).min(rx.uhi as i128 + hi);
        if xlo + kx < 0 || xhi + kx > m || ylo + ky < 0 || yhi + ky > m {
            return None;
        }
        let c = kx - ky;
        // `x - y ∈ [c - hi, c - lo]` (integer).
        let (rlo, rhi) = (c - hi, c - lo);
        match cc {
            IntCC::UnsignedLessThan => {
                if rhi < 0 {
                    Some(true)
                } else if rlo >= 0 {
                    Some(false)
                } else {
                    None
                }
            }
            IntCC::UnsignedLessThanOrEqual => {
                if rhi <= 0 {
                    Some(true)
                } else if rlo > 0 {
                    Some(false)
                } else {
                    None
                }
            }
            IntCC::UnsignedGreaterThan => {
                if rlo > 0 {
                    Some(true)
                } else if rhi <= 0 {
                    Some(false)
                } else {
                    None
                }
            }
            IntCC::UnsignedGreaterThanOrEqual => {
                if rlo >= 0 {
                    Some(true)
                } else if rhi < 0 {
                    Some(false)
                } else {
                    None
                }
            }
            IntCC::Equal => {
                if rlo == 0 && rhi == 0 {
                    Some(true)
                } else if rlo > 0 || rhi < 0 {
                    Some(false)
                } else {
                    None
                }
            }
            IntCC::NotEqual => {
                if rlo > 0 || rhi < 0 {
                    Some(true)
                } else if rlo == 0 && rhi == 0 {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Return `w` when `v` is guaranteed unsigned `<=u w` of the same width
/// (`uextend(ireduce(w))` or `band(w, k)`).
fn unwrap_ule(func: &Function, v: Value) -> Option<Value> {
    let v = func.dfg.resolve_aliases(v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else { return None };
    let vty = func.dfg.value_type(v);
    match func.dfg.insts[inst] {
        InstructionData::Unary { opcode: Opcode::Uextend, arg } => {
            let a = func.dfg.resolve_aliases(arg);
            let ValueDef::Result(ri, _) = func.dfg.value_def(a) else { return None };
            let InstructionData::Unary { opcode: Opcode::Ireduce, arg: w } = func.dfg.insts[ri] else { return None };
            let w = func.dfg.resolve_aliases(w);
            (func.dfg.value_type(w) == vty).then_some(w)
        }
        InstructionData::Binary { opcode: Opcode::Band, args: [a, b] } => {
            if iconst(func, b).is_some() {
                Some(func.dfg.resolve_aliases(a))
            } else if iconst(func, a).is_some() {
                Some(func.dfg.resolve_aliases(b))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Evaluate `a cc b` when the ranges decide it.
pub fn decide(cc: IntCC, a: &Range, b: &Range) -> Option<bool> {
    match cc {
        IntCC::Equal => {
            // `PLIRON_VRP_SIGNEDEQ` (default on, `=0` off): disjoint signed intervals
            // decide equality too. An `Ordering` built as `(a > b) - (a <
            // b)` is signed [-1, 1] but unsigned everything (it wraps to
            // 0xff), and dragon's bignum compare tests it against
            // `ControlFlow::Continue`'s niche -2 on every exit.
            static SEQ: pliron_cfg::EnvMemo<bool> = pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_VRP_SIGNEDEQ", "1"));
            if a.uhi < b.ulo || b.uhi < a.ulo || (*SEQ && (a.shi < b.slo || b.shi < a.slo)) {
                Some(false)
            } else if let (Some(x), Some(y)) = (a.is_const(), b.is_const()) {
                Some(x == y)
            } else {
                None
            }
        }
        IntCC::NotEqual => decide(IntCC::Equal, a, b).map(|x| !x),
        IntCC::UnsignedLessThan => {
            if a.uhi < b.ulo {
                Some(true)
            } else if a.ulo >= b.uhi {
                Some(false)
            } else {
                None
            }
        }
        IntCC::UnsignedLessThanOrEqual => {
            if a.uhi <= b.ulo {
                Some(true)
            } else if a.ulo > b.uhi {
                Some(false)
            } else {
                None
            }
        }
        IntCC::UnsignedGreaterThan => decide(IntCC::UnsignedLessThanOrEqual, a, b).map(|x| !x),
        IntCC::UnsignedGreaterThanOrEqual => decide(IntCC::UnsignedLessThan, a, b).map(|x| !x),
        IntCC::SignedLessThan => {
            if a.shi < b.slo {
                Some(true)
            } else if a.slo >= b.shi {
                Some(false)
            } else {
                None
            }
        }
        IntCC::SignedLessThanOrEqual => {
            if a.shi <= b.slo {
                Some(true)
            } else if a.slo > b.shi {
                Some(false)
            } else {
                None
            }
        }
        IntCC::SignedGreaterThan => decide(IntCC::SignedLessThanOrEqual, a, b).map(|x| !x),
        IntCC::SignedGreaterThanOrEqual => decide(IntCC::SignedLessThan, a, b).map(|x| !x),
    }
}

pub fn bits_of(ty: Type) -> Option<u32> {
    width(ty)
}

fn is_plus_one(func: &Function, arg: Value, pv: Value) -> bool {
    let arg = func.dfg.resolve_aliases(arg);
    let ValueDef::Result(i, 0) = func.dfg.value_def(arg) else {
        return false;
    };
    match func.dfg.insts[i] {
        InstructionData::Binary { opcode: Opcode::Iadd, args: [x, y] } => {
            let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
            (x == pv && iconst(func, y) == Some(1)) || (y == pv && iconst(func, x) == Some(1))
        }
        _ => false,
    }
}

fn brif_edge_ub(
    func: &Function,
    inst: Inst,
    dst: Block,
    arg: Value,
    pv: Value,
    bits: u32,
) -> Option<u64> {
    let InstructionData::Brif { arg: cond_v, blocks, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let d0 = blocks[0].block(&func.dfg.value_lists);
    let d1 = blocks[1].block(&func.dfg.value_lists);
    if d0 == d1 {
        return None;
    }
    let arm = if d0 == dst {
        true
    } else if d1 == dst {
        false
    } else {
        return None;
    };
    let ci = func.dfg.value_def(func.dfg.resolve_aliases(cond_v)).inst()?;
    let InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: [x, y] } = func.dfg.insts[ci]
    else {
        return None;
    };
    let cc = if arm { cond } else { cond.complement() };
    let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
    let (cc, k) = if x == arg {
        (cc, iconst(func, y)?)
    } else if y == arg {
        (cc.swap_args(), iconst(func, x)?)
    } else {
        return None;
    };
    let m = umask(bits);
    let ku = (k as u64) & m;
    let ks = sext(ku, bits);
    let sm = smax(bits);
    match cc {
        IntCC::UnsignedLessThan if ku > 0 => Some(ku - 1),
        IntCC::UnsignedLessThanOrEqual => Some(ku),
        IntCC::NotEqual if ku > 0 && is_plus_one(func, arg, pv) => Some(ku - 1),
        IntCC::SignedLessThan if ks > 0 && ks <= sm && is_plus_one(func, arg, pv) => {
            Some((ks - 1) as u64)
        }
        IntCC::SignedLessThanOrEqual if ks >= 0 && ks < sm && is_plus_one(func, arg, pv) => {
            Some(ks as u64)
        }
        _ => None,
    }
}

/// Inductive `[0, hi]` bounds for multi-pred block params whose every incoming
/// edge passes either an `iconst <= hi` or a `brif`-guarded value proving
/// `arg <= hi` (with `pv <= hi` as the induction hypothesis).
fn compute_latch_bounds(func: &Function, cfg: &ControlFlowGraph) -> FxHashMap<Value, Range> {
    let mut out = FxHashMap::default();
    let entry = func.layout.entry_block();
    for b in func.layout.blocks() {
        if Some(b) == entry {
            continue;
        }
        let params = func.dfg.block_params(b);
        if params.is_empty() {
            continue;
        }
        let preds: Vec<_> = cfg.pred_iter(b).collect();
        if preds.len() < 2 || preds.len() > MAX_EDGE_PREDS {
            continue;
        }
        // Gather each pred's BlockCall targeting `b`. Reject if any pred
        // targets `b` via more than one branch arm (rare; keep simple) or
        // via an exception edge.
        let mut edges: Vec<(Block, Inst, Vec<Value>)> = Vec::with_capacity(preds.len());
        let mut ok = true;
        for p in preds {
            let mut found = None;
            for bc in func.dfg.insts[p.inst].branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables) {
                if bc.block(&func.dfg.value_lists) == b {
                    if found.is_some() {
                        ok = false;
                        break;
                    }
                    let mut vs = Vec::with_capacity(params.len());
                    for ba in bc.args(&func.dfg.value_lists) {
                        match ba {
                            cranelift_codegen::ir::BlockArg::Value(v) => {
                                vs.push(func.dfg.resolve_aliases(v));
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if vs.len() != params.len() {
                        ok = false;
                        break;
                    }
                    found = Some(vs);
                }
            }
            if !ok {
                break;
            }
            let Some(vs) = found else {
                ok = false;
                break;
            };
            edges.push((p.block, p.inst, vs));
        }
        if !ok {
            continue;
        }
        for (idx, &pv) in params.iter().enumerate() {
            let Some(bits) = width(func.dfg.value_type(pv)) else {
                continue;
            };
            let m = umask(bits);
            let mut hi: Option<u64> = None;
            for (_, pinst, vs) in &edges {
                if let Some(ub) = brif_edge_ub(func, *pinst, b, vs[idx], pv, bits) {
                    hi = Some(hi.map_or(ub, |h| h.max(ub)));
                }
            }
            let Some(hi) = hi else {
                continue;
            };
            if hi >= m {
                continue;
            }
            let all_ok = edges.iter().all(|(_, pinst, vs)| {
                let arg = vs[idx];
                if let Some(c) = iconst(func, arg) {
                    ((c as u64) & m) <= hi
                } else {
                    brif_edge_ub(func, *pinst, b, arg, pv, bits).is_some_and(|ub| ub <= hi)
                }
            });
            if all_ok {
                out.insert(pv, Range::unsigned(bits, 0, hi));
            }
        }
    }
    out
}

/// Coupled countdown/ascending induction-variable bounds (`PLIRON_VRP_COUPLED_IV=1`).
///
/// For any two-predecessor loop header `h` (one outside `entry`, one dominated
/// `latch`) carrying a countdown param `rem` (entry const `K > 0`, latch
/// `rem - 1`, with a single-pred `rem != 0` guard block `g` dominating `latch`):
/// `rem` never underflows (`0 <= rem <= K`, and `1 <= rem <= K` inside `dom(g)`).
/// Every sibling ascending param `p` (entry const `c0`, latch `p + s`, `s > 0`,
/// no overflow of `c0 + K * s`) therefore satisfies:
/// - `[c0, c0 + K * s]` at `h`, and
/// - `[c0, c0 + (K - 1) * s]` inside `dom(g)`.
/// And any 1-step delayed copy `p2` (entry const `c1`, latch arg `p`) satisfies
/// `[min(c1, c0), max(c1, c0 + (K - 1) * s)]` at `h`. Strictly linear `O(N)`.
fn compute_coupled_iv_bounds(
    func: &Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    latch_bounds: &mut FxHashMap<Value, Range>,
    dom_bounds: &mut FxHashMap<Value, (Block, Range)>,
) {
    let iconst_u = |v: Value, bits: u32| -> Option<u64> {
        let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        match func.dfg.insts[i] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some((imm.bits() as u64) & umask(bits)),
            _ => None,
        }
    };
    let is_dec1 = |arg: Value, pv: Value, bits: u32| -> bool {
        let Some(i) = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst() else {
            return false;
        };
        let all_ones = umask(bits);
        match func.dfg.insts[i] {
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [a, b],
            } => func.dfg.resolve_aliases(a) == pv && iconst_u(b, bits) == Some(1),
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
                (a == pv && iconst_u(b, bits) == Some(all_ones))
                    || (b == pv && iconst_u(a, bits) == Some(all_ones))
            }
            _ => false,
        }
    };
    let add_const_step = |arg: Value, pv: Value, bits: u32| -> Option<u64> {
        let i = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()?;
        if let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } = func.dfg.insts[i]
        {
            let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
            if a == pv {
                return iconst_u(b, bits).filter(|&s| s > 0);
            }
            if b == pv {
                return iconst_u(a, bits).filter(|&s| s > 0);
            }
        }
        None
    };
    let edge_proves_nonzero = |pred_inst: Inst, target: Block, pv: Value, bits: u32| -> bool {
        let InstructionData::Brif {
            arg,
            blocks: [bt, bf],
            ..
        } = func.dfg.insts[pred_inst]
        else {
            return false;
        };
        let (tb, fb) = (
            bt.block(&func.dfg.value_lists),
            bf.block(&func.dfg.value_lists),
        );
        if tb == fb {
            return false;
        }
        let taken = if target == tb {
            true
        } else if target == fb {
            false
        } else {
            return false;
        };
        let c = func.dfg.resolve_aliases(arg);
        if c == pv {
            return taken;
        }
        let Some(ci) = func.dfg.value_def(c).inst() else {
            return false;
        };
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
            return false;
        };
        let (x, y) = (
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
        );
        let (other, cc) = if x == pv {
            (y, cond)
        } else if y == pv {
            (x, cond.swap_args())
        } else {
            return false;
        };
        let Some(k) = iconst_u(other, bits) else {
            return false;
        };
        match (cc, k, taken) {
            (IntCC::NotEqual, 0, true)
            | (IntCC::Equal, 0, false)
            | (IntCC::UnsignedGreaterThan, 0, true)
            | (IntCC::UnsignedLessThanOrEqual, 0, false)
            | (IntCC::UnsignedGreaterThanOrEqual, 1, true)
            | (IntCC::UnsignedLessThan, 1, false) => true,
            _ => false,
        }
    };
    let insert_meet = |map: &mut FxHashMap<Value, Range>, v: Value, r: Range| {
        map.entry(v)
            .and_modify(|e| {
                if let Some(m) = e.meet(&r) {
                    *e = m;
                }
            })
            .or_insert(r);
    };

    let entry_blk = func.layout.entry_block();
    for h in func.layout.blocks() {
        if Some(h) == entry_blk || !dt.is_reachable(h) {
            continue;
        }
        let params = func.dfg.block_params(h);
        if params.len() < 2 {
            continue;
        }
        let mut pred_it = cfg.pred_iter(h);
        let (Some(p0), Some(p1), None) = (pred_it.next(), pred_it.next(), pred_it.next()) else {
            continue;
        };
        let d0 = dt.block_dominates(h, p0.block);
        let d1 = dt.block_dominates(h, p1.block);
        let (entry_p, latch_p) = match (d0, d1) {
            (false, true) => (p0, p1),
            (true, false) => (p1, p0),
            _ => continue,
        };
        let edge_args = |pred_inst: Inst| -> Option<Vec<Value>> {
            let mut found = None;
            for bc in func.dfg.insts[pred_inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                if bc.block(&func.dfg.value_lists) == h {
                    if found.is_some() {
                        return None;
                    }
                    let mut vs = Vec::with_capacity(params.len());
                    for ba in bc.args(&func.dfg.value_lists) {
                        match ba {
                            cranelift_codegen::ir::BlockArg::Value(v) => {
                                vs.push(func.dfg.resolve_aliases(v));
                            }
                            _ => return None,
                        }
                    }
                    if vs.len() != params.len() {
                        return None;
                    }
                    found = Some(vs);
                }
            }
            found
        };
        let (Some(e_args), Some(l_args)) = (edge_args(entry_p.inst), edge_args(latch_p.inst))
        else {
            continue;
        };

        // Find a countdown parameter with constant entry `k_init > 0`, latch `rem - 1`,
        // and a single-pred `rem != 0` guard block `guard_b` dominating `latch_p.block`.
        let mut countdown: Option<(Value, u32, u64, Block)> = None;
        for (i, &pv) in params.iter().enumerate() {
            let Some(bits) = width(func.dfg.value_type(pv)) else {
                continue;
            };
            if bits != 32 && bits != 64 {
                continue;
            }
            let Some(k_init) = iconst_u(e_args[i], bits) else {
                continue;
            };
            if k_init == 0 || !is_dec1(l_args[i], pv, bits) {
                continue;
            }
            // Walk dominators from latch up to h looking for a single-pred `pv != 0` guard.
            let mut cur = latch_p.block;
            let mut guard_b = None;
            for _ in 0..32 {
                if cur == h {
                    break;
                }
                let mut gpreds = cfg.pred_iter(cur);
                if let (Some(gp), None) = (gpreds.next(), gpreds.next())
                    && edge_proves_nonzero(gp.inst, cur, pv, bits)
                {
                    guard_b = Some(cur);
                    break;
                }
                let Some(id) = dt.idom(cur) else { break };
                if id == cur {
                    break;
                }
                cur = id;
            }
            if let Some(gb) = guard_b {
                countdown = Some((pv, bits, k_init, gb));
                break;
            }
        }
        let Some((rem_v, rem_bits, k_init, guard_b)) = countdown else {
            continue;
        };
        insert_meet(latch_bounds, rem_v, Range::unsigned(rem_bits, 0, k_init));
        dom_bounds.insert(rem_v, (guard_b, Range::unsigned(rem_bits, 1, k_init)));

        // Case A: sibling ascending IVs (`entry = c0`, `latch = pv + s`, no overflow).
        // Record their `dom(guard_b)` range so Case B (delayed copies) can read it.
        let mut case_a_guard: FxHashMap<Value, (u32, u64, u64)> = FxHashMap::default();
        for (i, &pv) in params.iter().enumerate() {
            if pv == rem_v {
                continue;
            }
            let Some(bits) = width(func.dfg.value_type(pv)) else {
                continue;
            };
            if bits != 32 && bits != 64 {
                continue;
            }
            let Some(c0) = iconst_u(e_args[i], bits) else {
                continue;
            };
            let Some(step) = add_const_step(l_args[i], pv, bits) else {
                continue;
            };
            let Some(span) = k_init.checked_mul(step) else {
                continue;
            };
            let Some(hi_hdr) = c0.checked_add(span) else {
                continue;
            };
            if hi_hdr > umask(bits) {
                continue;
            }
            let hi_guard = c0 + (k_init - 1) * step;
            insert_meet(latch_bounds, pv, Range::unsigned(bits, c0, hi_hdr));
            dom_bounds.insert(pv, (guard_b, Range::unsigned(bits, c0, hi_guard)));
            case_a_guard.insert(pv, (bits, c0, hi_guard));
        }

        // Case B: 1-step delayed copies of Case-A params (`entry = c1`, `latch = q`).
        if !case_a_guard.is_empty() {
            for (i, &pv) in params.iter().enumerate() {
                if pv == rem_v || case_a_guard.contains_key(&pv) {
                    continue;
                }
                let Some(bits) = width(func.dfg.value_type(pv)) else {
                    continue;
                };
                let Some(c1) = iconst_u(e_args[i], bits) else {
                    continue;
                };
                if let Some(&(q_bits, q_lo, q_hi_guard)) = case_a_guard.get(&l_args[i])
                    && q_bits == bits
                {
                    let lo = c1.min(q_lo);
                    let hi = c1.max(q_hi_guard);
                    insert_meet(latch_bounds, pv, Range::unsigned(bits, lo, hi));
                }
            }
        }
    }
}

pub const I8: Type = types::I8;

#[cfg(test)]
mod tests {
    use super::*;

    /// `(v - 1) <u 258` proves `v in [1, 258]`, and through block-refined
    /// `iadd` + single-source `param_src`, proves both `(pos & 0x7fff) + v - 1 < 0x8102`
    /// and `(pos & 0x7fff) + v < 0x8102` (the `miniz_oxide` `find_match` guard).
    #[test]
    fn sub_const_backprop_and_param_src_iadd() {
        let src = "function %f(i64, i64) -> i8 {
        block0(v0: i64, v1: i64):
            v2 = iconst.i64 -1
            v3 = iadd v1, v2
            v4 = iconst.i64 258
            v5 = icmp uge v3, v4
            brif v5, block1, block2
        block1:
            v6 = iconst.i8 0
            return v6
        block2:
            v7 = iconst.i64 0x7fff
            v8 = band v0, v7
            v9 = iadd v8, v1
            v10 = iadd v9, v2
            jump block3(v9, v10)
        block3(v11: i64, v12: i64):
            v13 = iconst.i64 0x8102
            v14 = icmp ult v11, v13
            v15 = icmp ult v12, v13
            v16 = band v14, v15
            return v16
        }";
        let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        let mut rs = Ranges::new(&func, &cfg);
        let b3 = func.layout.blocks().nth(3).unwrap();
        let params = func.dfg.block_params(b3);
        let r_sum = rs.at(&func, &dt, params[0], b3);
        let r_sum_m1 = rs.at(&func, &dt, params[1], b3);
        assert_eq!((r_sum.ulo, r_sum.uhi), (1, 0x8101));
        assert_eq!((r_sum_m1.ulo, r_sum_m1.uhi), (0, 0x8100));
        assert_eq!(decide(IntCC::UnsignedLessThan, &r_sum, &Range::konst(64, 0x8102)), Some(true));
        assert_eq!(decide(IntCC::UnsignedLessThan, &r_sum_m1, &Range::konst(64, 0x8102)), Some(true));
    }

    /// `(v + 1) <u 258` wraps across `u64::MAX` (`v == u64::MAX` gives `0 < 258`)
    /// so modular inversion must NOT claim `v <= 257`.
    #[test]
    fn add_const_wrapping_not_falsely_narrowed() {
        let src = "function %f(i64) -> i64 {
        block0(v0: i64):
            v1 = iconst.i64 1
            v2 = iadd v0, v1
            v3 = iconst.i64 258
            v4 = icmp ult v2, v3
            brif v4, block1, block2
        block1:
            return v0
        block2:
            return v1
        }";
        let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        let mut rs = Ranges::new(&func, &cfg);
        let b0 = func.layout.entry_block().unwrap();
        let v0 = func.dfg.block_params(b0)[0];
        let b1 = func.layout.blocks().nth(1).unwrap();
        let r = rs.at(&func, &dt, v0, b1);
        assert_eq!(r.uhi, u64::MAX);
    }

    #[test]
    fn uext_ireduce_lt_bound_from_edge_fact() {
        let src = "function %f(i64, i64) -> i8 {
        block0(v0: i64, v1: i64):
            v2 = icmp ult v0, v1
            brif v2, block1, block2
        block1:
            v3 = ireduce.i32 v0
            v4 = uextend.i64 v3
            v5 = iconst.i64 0xffffffff
            v6 = band v0, v5
            return v2
        block2:
            v7 = iconst.i8 0
            return v7
        }";
        let func = cranelift_reader::parse_functions(src).unwrap().remove(0);
        let cfg = ControlFlowGraph::with_function(&func);
        let dt = DominatorTree::with_function(&func, &cfg);
        let mut rs = Ranges::new(&func, &cfg);
        let b0 = func.layout.entry_block().unwrap();
        let v0 = func.dfg.block_params(b0)[0];
        let v1 = func.dfg.block_params(b0)[1];
        let b1 = func.layout.blocks().nth(1).unwrap();
        let mut insts = func.layout.block_insts(b1);
        let _ireduce = insts.next().unwrap();
        let uext = func.dfg.first_result(insts.next().unwrap());
        let _c = insts.next().unwrap();
        let masked = func.dfg.first_result(insts.next().unwrap());
        // With `PLIRON_VRP_ULE=1`, `uext(ireduce(v0)) <=u v0 <u v1` proves ult=true / uge=false.
        // Without `PLIRON_VRP_ULE`, these return None.
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedLessThan, uext, v1, b1), Some(true));
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedGreaterThanOrEqual, uext, v1, b1), Some(false));
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedLessThan, masked, v1, b1), Some(true));
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedLessThanOrEqual, uext, v0, b1), Some(true));
        // Wrong direction: `v0 <u v1` does NOT prove `uext(ireduce(v1)) >u v0` or `uext(ireduce(v0)) >=u v1`.
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedGreaterThanOrEqual, uext, v1, b1), Some(false));
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedLessThan, uext, v0, b1), None);
        assert_eq!(rs.implied_ule_x(&func, &dt, IntCC::UnsignedGreaterThan, v1, uext, b1), None);
    }
}
