//! Value-range propagation (`PLIRON_VRP=0` off): the first consumer of
//! [`crate::ranges`]. Folds what the ranges decide:
//!
//! - an `icmp` whose operands' ranges (at its block) settle it becomes a
//!   constant, and a `brif` on a constant becomes a `jump`;
//! - `band x, K` where `x`'s bits already lie within `K` is `x`;
//! - `uextend (ireduce x)` and `sextend (ireduce x)` back to the wide
//!   type are `x` when `x` fits the narrow type;
//! - `urem x, K` with `x < K` is `x`; `udiv x, K` with `x < K` is `0`;
//! - `uadd_overflow a, b` whose sum cannot wrap is `iadd` with a zero flag,
//!   and the hand-written carry test `icmp ult (iadd a, b), a` is `0`.
//!
//! Every fold is a value rewrite (`change_to_alias`) or a terminator
//! rewrite; unreachable code is left for the later steps. Returns the
//! number of folds. Ranges are rebuilt per run, so one pass over the
//! function; `PLIRON_VRP_STATS` is folded into `PLIRON_STATS`.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{Block, Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef};

use crate::pipeline::{Analysis, CfgDtLa};
use crate::ranges::{Range, Ranges, bits_of, decide};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Fix {
    /// Replace result `v` by `w`.
    Alias(Value, Value),
    /// Replace result `v` by constant `k` of its type.
    Const(Value, i64),
    /// `brif` at `inst` always takes arm `arm`.
    Jump(Inst, usize),
    /// `uadd_overflow` at `inst` never carries.
    NoCarry(Inst),
    /// `isub` at `inst` is `bxor` (all-ones minuend covers the subtrahend).
    ToBxor(Inst),
}

pub fn run(func: &mut Function, an: &mut Analysis) -> usize {
    run_with(func, an, &Default::default())
}

/// [`run`] with rustc's value facts (`crate::vfacts`).
pub fn run_with(func: &mut Function, an: &mut Analysis, facts: &crate::vfacts::VFacts) -> usize {
    run_with_opts(func, an, facts, false)
}

pub fn run_with_opts(
    func: &mut Function,
    an: &mut Analysis,
    facts: &crate::vfacts::VFacts,
    fold_brif_same_pass: bool,
) -> usize {
    let fixes = {
        let CfgDtLa { cfg, dt, .. } = an.cfg_dt_la(func);
        collect(func, cfg, dt, facts, fold_brif_same_pass)
    };
    apply(func, an, fixes)
}

/// [`run_with`] only in a function where `facts` decide something the
/// plain ranges do not (step `vrpf`, ahead of the pipeline: the facts name
/// values as lowered). Elsewhere nothing: folding that early what the
/// pipeline folds later anyway moves the later steps' choices (blind-sig's
/// `montgomery`, +11% instructions). Where it runs it makes every fold,
/// the plain ones too: a fact that decides `i < 3` takes away the branch
/// that decided the bounds test `i < 8` below it.
pub fn run_facts_only(func: &mut Function, an: &mut Analysis, facts: &crate::vfacts::VFacts) -> usize {
    if facts.is_empty() {
        return 0;
    }
    let fixes = {
        let CfgDtLa { cfg, dt, .. } = an.cfg_dt_la(func);
        let with = collect(func, cfg, dt, facts, false);
        if with.is_empty() {
            return 0;
        }
        let without: rustc_hash::FxHashSet<Fix> =
            collect(func, cfg, dt, &Default::default(), false).into_iter().collect();
        if with.iter().all(|f| without.contains(f)) {
            return 0;
        }
        with
    };
    apply(func, an, fixes)
}

// Knobs `collect` reads per instruction (`EnvMemo`: recorded as a read).
static UREMCMP: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_UREMCMP", "1"));
static SUBXOR: pliron_cfg::EnvMemo<bool> =
    pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SUBXOR", "1"));

fn collect(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    dt: &cranelift_codegen::dominator_tree::DominatorTree,
    facts: &crate::vfacts::VFacts,
    fold_brif_same_pass: bool,
) -> Vec<Fix> {
    let mut fixes: Vec<Fix> = Vec::new();
    let mut const_vals: rustc_hash::FxHashMap<Value, i64> = Default::default();
    let push_const = |fixes: &mut Vec<Fix>,
                      const_vals: &mut rustc_hash::FxHashMap<Value, i64>,
                      r: Value,
                      k: i64| {
        fixes.push(Fix::Const(r, k));
        if fold_brif_same_pass {
            const_vals.insert(func.dfg.resolve_aliases(r), k);
        }
    };
    let mut rs = Ranges::new(func, cfg)
        .with_facts(facts)
        .with_coupled_iv(func, cfg, dt);
    // Lazily built fact-free ranges for the `band` drop. A range narrowed
    // by rustc's `!range` load facts or by branch-edge compare facts is a
    // LOGICAL fact about the value; it says nothing about the physical
    // upper bits once loadfwd/slotprom rewrite the producer into
    // `ireduce(ushr wide)` extraction arithmetic — the same logical i8,
    // physically dirty. `band x, 1` on a bool is the only materialization
    // of the physical bit at an ABI boundary, so the fold may consult
    // only what the producing machine op itself guarantees (icmp/select/
    // band chains are compositionally machine-boolean; loads and
    // extractions never have narrow structural ranges). Facts/edge-narrowed
    // ranges dropping this mask was the booltrunc/stage2 `impl_is_of_trait`
    // miscompile one level down (docs/history/2026-11-28-grind.md).
    let mut rs_structural: Option<Ranges> = None;
    // Lazily built — only the `urem` compare fold consults it, and only
    // when the divisor's range does not already prove the trap dead.
    let mut uses: Option<crate::uses::Uses> = None;
        for b in func.layout.blocks() {
            if !dt.is_reachable(b) {
                continue;
            }
            for inst in func.layout.block_insts(b) {
                let data = func.dfg.insts[inst];
                match data {
                    InstructionData::IntCompare { opcode: Opcode::Icmp, cond, args: [x, y] } => {
                        let r = func.dfg.first_result(inst);
                        let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                        if bits_of(func.dfg.value_type(x)).is_none() {
                            continue;
                        }
                        let a = rs.at(func, dt, x, b);
                        let c = rs.at(func, dt, y, b);
                        if let Some(t) = decide(cond, &a, &c) {
                            push_const(&mut fixes, &mut const_vals, r, t as i64);
                            continue;
                        }
                        if let Some(t) = rs.implied(func, dt, cond, x, y, b) {
                            push_const(&mut fixes, &mut const_vals, r, t as i64);
                            continue;
                        }
                        // `icmp ult (iadd a, b), a`: carry test.
                        if cond == IntCC::UnsignedLessThan
                            && let ValueDef::Result(si, _) = func.dfg.value_def(x)
                            && let InstructionData::Binary { opcode: Opcode::Iadd, args: [p, q] } = func.dfg.insts[si]
                        {
                            let (p, q) = (func.dfg.resolve_aliases(p), func.dfg.resolve_aliases(q));
                            if p == y || q == y {
                                let ra = rs.at(func, dt, p, b);
                                let rb = rs.at(func, dt, q, b);
                                if no_carry(&ra, &rb) {
                                    push_const(&mut fixes, &mut const_vals, r, 0);
                                }
                            }
                        }
                        // `icmp ucc (urem a, y), y` and its mirror
                        // (PLIRON_UREMCMP=1, opt-in): a remainder is
                        // below its divisor — rustc's `h % sparse.len()`
                        // bounds-checks the index it just derived. Exact
                        // only where the `urem`'s int_divz trap can
                        // still fire or can never fire — the divisor
                        // known nonzero here, or the `urem` value read
                        // by another use: folding the compare must not
                        // dead-code the trap.
                        if *UREMCMP {
                            let urem_div = |v: Value| -> Option<Value> {
                                let ValueDef::Result(si, _) = func.dfg.value_def(v) else {
                                    return None;
                                };
                                match func.dfg.insts[si] {
                                    InstructionData::Binary {
                                        opcode: Opcode::Urem,
                                        args: [_, d],
                                    } => Some(func.dfg.resolve_aliases(d)),
                                    _ => None,
                                }
                            };
                            let (remv, divv, t) = if urem_div(x) == Some(y) {
                                let t = match cond {
                                    IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual => 1,
                                    IntCC::UnsignedGreaterThan
                                    | IntCC::UnsignedGreaterThanOrEqual => 0,
                                    IntCC::Equal => 0,
                                    IntCC::NotEqual => 1,
                                    _ => continue,
                                };
                                (x, y, t)
                            } else if urem_div(y) == Some(x) {
                                let t = match cond {
                                    IntCC::UnsignedLessThan | IntCC::UnsignedLessThanOrEqual => 0,
                                    IntCC::UnsignedGreaterThan
                                    | IntCC::UnsignedGreaterThanOrEqual => 1,
                                    IntCC::Equal => 0,
                                    IntCC::NotEqual => 1,
                                    _ => continue,
                                };
                                (y, x, t)
                            } else {
                                continue;
                            };
                            let rd = rs.at(func, dt, divv, b);
                            if rd.ulo > 0
                                || uses
                                    .get_or_insert_with(|| crate::uses::Uses::new(func))
                                    .sites(remv)
                                    .len()
                                    > 1
                            {
                                push_const(&mut fixes, &mut const_vals, r, t);
                            }
                        }
                    }
                    InstructionData::Brif { arg, blocks, .. } => {
                        let c = func.dfg.resolve_aliases(arg);
                        if blocks[0].block(&func.dfg.value_lists) == blocks[1].block(&func.dfg.value_lists) {
                            continue;
                        }
                        let k_opt = const_vals
                            .get(&c)
                            .copied()
                            .or_else(|| rs.at(func, dt, c, b).is_const().map(|u| u as i64));
                        if let Some(k) = k_opt {
                            fixes.push(Fix::Jump(inst, if k != 0 { 0 } else { 1 }));
                        }
                    }
                    InstructionData::Binary { opcode, args: [x, y] } => {
                        let (x, y) = (func.dfg.resolve_aliases(x), func.dfg.resolve_aliases(y));
                        let res = func.dfg.first_result(inst);
                        // Constants are stored sign-extended: mask to the width.
                        let Some(wb) = bits_of(func.dfg.value_type(x)) else { continue };
                        let wmask = if wb >= 64 { u64::MAX } else { (1u64 << wb) - 1 };
                        match opcode {
                            Opcode::Band => {
                                let (v, k) = match (crate::loopidiom::iconst(func, x), crate::loopidiom::iconst(func, y)) {
                                    (_, Some(k)) => (x, k as u64 & wmask),
                                    (Some(k), _) => (y, k as u64 & wmask),
                                    _ => continue,
                                };
                                let r = rs_structural
                                    .get_or_insert_with(|| Ranges::new(func, cfg))
                                    .def(func, v);
                                if cover(r.uhi) & !k == 0 {
                                    fixes.push(Fix::Alias(res, v));
                                }
                            }
                            Opcode::Urem | Opcode::Udiv => {
                                let Some(k) = crate::loopidiom::iconst(func, y) else { continue };
                                let k = k as u64 & wmask;
                                if k == 0 {
                                    continue;
                                }
                                let r = rs.at(func, dt, x, b);
                                if r.uhi < k {
                                    if opcode == Opcode::Urem {
                                        fixes.push(Fix::Alias(res, x));
                                    } else {
                                        fixes.push(Fix::Const(res, 0));
                                    }
                                }
                            }
                            Opcode::UaddOverflow => {
                                let ra = rs.at(func, dt, x, b);
                                let rb = rs.at(func, dt, y, b);
                                if no_carry(&ra, &rb) {
                                    fixes.push(Fix::NoCarry(inst));
                                }
                            }
                            // `M - t` with `M` an all-ones mask and
                            // `t <= M` is `t ^ M` (the borrow propagates
                            // through every set bit) — `63 - clz` for a
                            // `NonZero`'s `ilog2`, `eor` with the mask
                            // as an immediate instead of `movz` + `sub`.
                            Opcode::Isub if *SUBXOR => {
                                let Some(k) = crate::loopidiom::iconst(func, x) else { continue };
                                let k = k as u64 & wmask;
                                if k.count_ones() != k.trailing_ones() {
                                    continue;
                                }
                                let r = rs.at(func, dt, y, b);
                                if r.uhi <= k {
                                    fixes.push(Fix::ToBxor(inst));
                                }
                            }
                            _ => {}
                        }
                    }
                    InstructionData::Unary { opcode: op @ (Opcode::Uextend | Opcode::Sextend), arg } => {
                        // `uextend.T (ireduce.N x)` with x: T fitting N.
                        let a = func.dfg.resolve_aliases(arg);
                        let ValueDef::Result(ri, _) = func.dfg.value_def(a) else { continue };
                        let InstructionData::Unary { opcode: Opcode::Ireduce, arg: wide } = func.dfg.insts[ri] else { continue };
                        let wide = func.dfg.resolve_aliases(wide);
                        let res = func.dfg.first_result(inst);
                        if func.dfg.value_type(wide) != func.dfg.value_type(res) {
                            continue;
                        }
                        let Some(nb) = bits_of(func.dfg.value_type(a)) else { continue };
                        if nb >= 64 || bits_of(func.dfg.value_type(wide)).is_none() {
                            continue;
                        }
                        let r = rs.at(func, dt, wide, b);
                        let fits = match op {
                            Opcode::Uextend => r.uhi < (1u64 << nb),
                            _ => r.slo >= -(1i64 << (nb - 1)) && r.shi < (1i64 << (nb - 1)),
                        };
                        if fits {
                            fixes.push(Fix::Alias(res, wide));
                        }
                    }
                    _ => {}
                }
            }
        }
    if pliron_cfg::env_is("PLIRON_SUB_BOUND_FOLD", "1") {
        sub_bound_fixes(func, cfg, dt, fold_brif_same_pass, &mut fixes);
    }
    if pliron_cfg::env_is("PLIRON_VRP_BACKTRACK", "1") {
        backtrack_bound_fixes(func, cfg, dt, fold_brif_same_pass, &mut fixes);
    }
    fixes
}

/// Eliminate redundant `(base - 1) - i < limit` bounds checks in backward-scan
/// loops (`lz4_flex::backtrack_match`) when `i` is a 0-based unit-step loop
/// induction variable, `base <= limit` dominates the test, and a dominating
/// loop guard guarantees `i != base` or `x < base - i` (so `i` can never step
/// past `base`, proving `0 <= i < base <= limit` even in modular arithmetic).
/// `PLIRON_VRP_BACKTRACK=1` (default-off).
fn backtrack_bound_fixes(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    dt: &cranelift_codegen::dominator_tree::DominatorTree,
    fold_brif_same_pass: bool,
    fixes: &mut Vec<Fix>,
) {
    let iconst_of = |v: Value| -> Option<i64> {
        let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        match func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
            _ => None,
        }
    };
    // Identify `r = base - 1` (i32/i64).
    let sub1_base = |v: Value| -> Option<Value> {
        let v = func.dfg.resolve_aliases(v);
        let di = func.dfg.value_def(v).inst()?;
        let bits = bits_of(func.dfg.value_type(v))?;
        if bits != 32 && bits != 64 {
            return None;
        }
        match func.dfg.insts[di] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args,
            } => {
                let (a0, a1) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                if iconst_of(a1) == Some(-1) {
                    Some(a0)
                } else if iconst_of(a0) == Some(-1) {
                    Some(a1)
                } else {
                    None
                }
            }
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args,
            } => {
                let (a0, a1) = (
                    func.dfg.resolve_aliases(args[0]),
                    func.dfg.resolve_aliases(args[1]),
                );
                (iconst_of(a1) == Some(1)).then_some(a0)
            }
            _ => None,
        }
    };
    let is_add1_of = |v: Value, base: Value| -> bool {
        let Some(di) = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst() else {
            return false;
        };
        let InstructionData::Binary {
            opcode: Opcode::Iadd,
            args,
        } = func.dfg.insts[di]
        else {
            return false;
        };
        let (a0, a1) = (
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
        );
        (a0 == base && iconst_of(a1) == Some(1)) || (a1 == base && iconst_of(a0) == Some(1))
    };
    // Identify 0-based unit-step header block params: `(param -> header_block)`.
    let mut zero_ivs: rustc_hash::FxHashMap<Value, Block> = rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        let params: Vec<Value> = func.dfg.block_params(b).to_vec();
        if params.is_empty() {
            continue;
        }
        let preds: Vec<_> = cfg.pred_iter(b).collect();
        if preds.len() < 2 || preds.len() > 8 {
            continue;
        }
        for (k, &pv) in params.iter().enumerate() {
            let Some(bits) = bits_of(func.dfg.value_type(pv)) else { continue };
            if bits != 32 && bits != 64 {
                continue;
            }
            let mut n_zero = 0usize;
            let mut n_step = 0usize;
            let mut ok = true;
            for &pr in &preds {
                let mut dests = func.dfg.insts[pr.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .filter(|bc| bc.block(&func.dfg.value_lists) == b);
                let (Some(bc), None) = (dests.next(), dests.next()) else {
                    ok = false;
                    break;
                };
                let Some(av) = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value()) else {
                    ok = false;
                    break;
                };
                let av = func.dfg.resolve_aliases(av);
                if dt.dominates(b, pr.block, &func.layout) {
                    if is_add1_of(av, pv) {
                        n_step += 1;
                    } else {
                        ok = false;
                        break;
                    }
                } else if iconst_of(av) == Some(0) {
                    n_zero += 1;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && n_zero >= 1 && n_step >= 1 {
                zero_ivs.insert(pv, b);
            }
        }
    }
    if zero_ivs.is_empty() {
        return;
    }

    // Collect single-pred edge guards:
    // - `ne_guards[(a, b)]` => `a != b` dominates `g`
    // - `lt_sub_guards[(base, iv)]` => `x < base - iv` dominates `g`
    // - `le_val[(a, b)]` => `a <= b` dominates `g`
    // - `lt_val[(a, b)]` => `a < b` dominates `g`
    // - `add_k_of[v] = (base, k)` (`k >= 0`, small)
    // - `sub_k_of[v] = (base, k)` (`k >= 1`, small)
    let mut sub_k: rustc_hash::FxHashMap<Value, (Value, u64)> = rustc_hash::FxHashMap::default();
    let mut add_k: rustc_hash::FxHashMap<Value, (Value, u64)> = rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
                continue;
            };
            if !matches!(opcode, Opcode::Iadd | Opcode::Isub) {
                continue;
            }
            let r = func.dfg.first_result(i);
            let Some(bits) = bits_of(func.dfg.value_type(r)) else { continue };
            if bits != 32 && bits != 64 {
                continue;
            }
            let max_m = 1u64 << (bits - 2);
            let (a0, a1) = (
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
            );
            match opcode {
                Opcode::Iadd => {
                    if let Some(c) = iconst_of(a1) {
                        if c < 0 {
                            let m = (c as i128).unsigned_abs() as u64;
                            if (1..=max_m).contains(&m) {
                                sub_k.insert(r, (a0, m));
                            }
                        } else if (c as u64) <= max_m {
                            add_k.insert(r, (a0, c as u64));
                        }
                    } else if let Some(c) = iconst_of(a0) {
                        if c < 0 {
                            let m = (c as i128).unsigned_abs() as u64;
                            if (1..=max_m).contains(&m) {
                                sub_k.insert(r, (a1, m));
                            }
                        } else if (c as u64) <= max_m {
                            add_k.insert(r, (a1, c as u64));
                        }
                    }
                }
                Opcode::Isub => {
                    if let Some(c) = iconst_of(a1)
                        && (1..=(max_m)).contains(&(c as u64))
                    {
                        sub_k.insert(r, (a0, c as u64));
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    let mut ne_guards: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> =
        rustc_hash::FxHashMap::default();
    let mut lt_sub_guards: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> =
        rustc_hash::FxHashMap::default();
    let mut le_guards: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> =
        rustc_hash::FxHashMap::default();
    let mut lt_guards: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> =
        rustc_hash::FxHashMap::default();
    let mut ge_const_guards: rustc_hash::FxHashMap<Value, Vec<(Block, u64)>> =
        rustc_hash::FxHashMap::default();
    let mut ge_pending_sub: Vec<(Value, Value, Block, u64)> = Vec::new();
    for b in func.layout.blocks() {
        let mut preds = cfg.pred_iter(b);
        let (Some(pr), None) = (preds.next(), preds.next()) else { continue };
        let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[pr.inst] else {
            continue;
        };
        let b0 = blocks[0].block(&func.dfg.value_lists);
        let b1 = blocks[1].block(&func.dfg.value_lists);
        if b0 == b1 {
            continue;
        }
        let arm = if b0 == b { 0 } else if b1 == b { 1 } else { continue };
        let Some(ci) = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst() else {
            continue;
        };
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else {
            continue;
        };
        let cc = if arm == 0 { cond } else { cond.complement() };
        let (a0, a1) = (
            func.dfg.resolve_aliases(args[0]),
            func.dfg.resolve_aliases(args[1]),
        );
        match cc {
            IntCC::NotEqual => {
                ne_guards.entry((a0, a1)).or_default().push(b);
                ne_guards.entry((a1, a0)).or_default().push(b);
            }
            IntCC::UnsignedLessThanOrEqual => {
                le_guards.entry((a0, a1)).or_default().push(b);
            }
            IntCC::UnsignedGreaterThanOrEqual => {
                le_guards.entry((a1, a0)).or_default().push(b);
                if let Some(c) = iconst_of(a1) {
                    ge_const_guards.entry(a0).or_default().push((b, c as u64));
                    if let Some(xi) = func.dfg.value_def(a0).inst()
                        && let InstructionData::Binary {
                            opcode: Opcode::Isub,
                            args: sargs,
                        } = func.dfg.insts[xi]
                    {
                        ge_pending_sub.push((
                            func.dfg.resolve_aliases(sargs[0]),
                            func.dfg.resolve_aliases(sargs[1]),
                            b,
                            c as u64,
                        ));
                    }
                }
            }
            IntCC::UnsignedLessThan => {
                lt_guards.entry((a0, a1)).or_default().push(b);
                le_guards.entry((a0, a1)).or_default().push(b);
                if let Some(hi) = func.dfg.value_def(a1).inst()
                    && let InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: sargs,
                    } = func.dfg.insts[hi]
                {
                    lt_sub_guards
                        .entry((
                            func.dfg.resolve_aliases(sargs[0]),
                            func.dfg.resolve_aliases(sargs[1]),
                        ))
                        .or_default()
                        .push(b);
                }
            }
            IntCC::UnsignedGreaterThan => {
                lt_guards.entry((a1, a0)).or_default().push(b);
                le_guards.entry((a1, a0)).or_default().push(b);
                if let Some(hi) = func.dfg.value_def(a0).inst()
                    && let InstructionData::Binary {
                        opcode: Opcode::Isub,
                        args: sargs,
                    } = func.dfg.insts[hi]
                {
                    lt_sub_guards
                        .entry((
                            func.dfg.resolve_aliases(sargs[0]),
                            func.dfg.resolve_aliases(sargs[1]),
                        ))
                        .or_default()
                        .push(b);
                }
                if let Some(c) = iconst_of(a1)
                    && let Some(k) = (c as u64).checked_add(1)
                {
                    ge_const_guards.entry(a0).or_default().push((b, k));
                }
            }
            _ => {}
        }
    }
    for (base, sub, b, k) in ge_pending_sub {
        if le_guards
            .get(&(sub, base))
            .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, b, &func.layout)))
        {
            ge_const_guards.entry(base).or_default().push((b, k));
        }
    }

    // Check if `base <= limit` holds at `at`.
    let base_le_limit = |base: Value, limit: Value, at: Block| -> bool {
        if le_guards
            .get(&(base, limit))
            .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, at, &func.layout)))
        {
            return true;
        }
        // `base + k <= limit` with dominating `base <= base + k` (no wrap).
        for (&(lo, hi), gs) in &le_guards {
            if hi != limit || !gs.iter().any(|&g| dt.dominates(g, at, &func.layout)) {
                continue;
            }
            if let Some(&(ab, _)) = add_k.get(&lo)
                && ab == base
                && le_guards
                    .get(&(base, lo))
                    .is_some_and(|ngs| ngs.iter().any(|&g| dt.dominates(g, at, &func.layout)))
            {
                return true;
            }
        }
        // `base <= limit - m` with dominating `limit >= m` (no underflow).
        // Also handle a block param `p` whose every non-self incoming edge
        // proves `p <= limit - m` (e.g. `cur` in `lz4_flex`'s probe loop).
        let proves_sub_bound = |v: Value, at: Block| -> bool {
            for (&(lo, hi), gs) in &le_guards {
                if lo == v
                    && let Some(&(sb, m)) = sub_k.get(&hi)
                    && sb == limit
                    && ge_const_guards
                        .get(&limit)
                        .is_some_and(|ggs| ggs.iter().any(|&(g, k)| k >= m && dt.dominates(g, at, &func.layout)))
                    && gs.iter().any(|&g| dt.dominates(g, at, &func.layout))
                {
                    return true;
                }
            }
            false
        };
        if proves_sub_bound(base, at) {
            return true;
        }
        // One hop through a loop header param `base`: every incoming edge
        // passes `arg == base` or proves `arg <= limit - m`.
        if let ValueDef::Param(pb, k) = func.dfg.value_def(base) {
            let preds: Vec<_> = cfg.pred_iter(pb).collect();
            if !preds.is_empty() && preds.len() <= 16 {
                let mut ok = false;
                for &pr in &preds {
                    let mut dests = func.dfg.insts[pr.inst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .filter(|bc| bc.block(&func.dfg.value_lists) == pb);
                    let (Some(bc), None) = (dests.next(), dests.next()) else {
                        ok = false;
                        break;
                    };
                    let Some(av) = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value())
                    else {
                        ok = false;
                        break;
                    };
                    let av = func.dfg.resolve_aliases(av);
                    if av == base {
                        continue;
                    }
                    let mut edge_ok = proves_sub_bound(av, pr.block);
                    if !edge_ok
                        && let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[pr.inst]
                    {
                        let b0 = blocks[0].block(&func.dfg.value_lists);
                        let b1 = blocks[1].block(&func.dfg.value_lists);
                        if b0 != b1
                            && let Some(ci) =
                                func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()
                            && let InstructionData::IntCompare { cond, args, .. } =
                                func.dfg.insts[ci]
                        {
                            let arm = if b0 == pb { 0 } else { 1 };
                            let cc = if arm == 0 { cond } else { cond.complement() };
                            let (a0, a1) = (
                                func.dfg.resolve_aliases(args[0]),
                                func.dfg.resolve_aliases(args[1]),
                            );
                            let hi = match cc {
                                IntCC::UnsignedLessThanOrEqual if a0 == av => Some(a1),
                                IntCC::UnsignedGreaterThanOrEqual if a1 == av => Some(a0),
                                _ => None,
                            };
                            if let Some(hi) = hi
                                && let Some(&(sb, m)) = sub_k.get(&hi)
                                && sb == limit
                                && ge_const_guards.get(&limit).is_some_and(|ggs| {
                                    ggs.iter()
                                        .any(|&(g, gk)| gk >= m && dt.dominates(g, pb, &func.layout))
                                })
                            {
                                edge_ok = true;
                            }
                        }
                    }
                    if !edge_ok {
                        ok = false;
                        break;
                    }
                    ok = true;
                }
                if ok {
                    return true;
                }
            }
        }
        false
    };

    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
                continue;
            };
            let (a0, a1) = (
                func.dfg.resolve_aliases(args[0]),
                func.dfg.resolve_aliases(args[1]),
            );
            let (idx_expr, limit, cc) = match cond {
                IntCC::UnsignedLessThan | IntCC::UnsignedGreaterThanOrEqual => (a0, a1, cond),
                IntCC::UnsignedGreaterThan | IntCC::UnsignedLessThanOrEqual => {
                    (a1, a0, cond.swap_args())
                }
                _ => continue,
            };
            let Some(di) = func.dfg.value_def(idx_expr).inst() else { continue };
            let InstructionData::Binary {
                opcode: Opcode::Isub,
                args: sargs,
            } = func.dfg.insts[di]
            else {
                continue;
            };
            let Some(base) = sub1_base(sargs[0]) else { continue };
            let iv = func.dfg.resolve_aliases(sargs[1]);
            let Some(&hdr) = zero_ivs.get(&iv) else { continue };
            if !dt.dominates(hdr, b, &func.layout) {
                continue;
            }
            let guarded_ne = ne_guards
                .get(&(iv, base))
                .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, b, &func.layout)));
            let guarded_lt_sub = lt_sub_guards
                .get(&(base, iv))
                .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, b, &func.layout)));
            if !(guarded_ne || guarded_lt_sub) {
                continue;
            }
            if !base_le_limit(base, limit, b) {
                continue;
            }
            let tv = cc == IntCC::UnsignedLessThan;
            let r = func.dfg.first_result(i);
            let mut folded_brif = false;
            if fold_brif_same_pass
                && let Some(t) = func.layout.last_inst(b)
                && let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
                && func.dfg.resolve_aliases(arg) == r
            {
                fixes.push(Fix::Jump(t, usize::from(!tv)));
                folded_brif = true;
            }
            if !folded_brif {
                fixes.push(Fix::Const(r, i64::from(tv)));
            }
        }
    }
}

/// Eliminate redundant `v + K <= base` and `v + K` wraparound checks when
/// `v <= base - M` (`0 <= K <= M`) and `base >= M` dominates the test.
///
/// Matches safe-Rust bounded scan loops such as `lz4_flex::compress_internal`:
/// `len >= 13; end = len - 12; while cur <= end { get_u64(cur) }`. Even LLVM
/// leaves `cur + 8` overflow and `<= len` checks in the probe loop.
/// `PLIRON_SUB_BOUND_FOLD=1` (default-off).
fn sub_bound_fixes(
    func: &Function,
    cfg: &cranelift_codegen::flowgraph::ControlFlowGraph,
    dt: &cranelift_codegen::dominator_tree::DominatorTree,
    fold_brif_same_pass: bool,
    fixes: &mut Vec<Fix>,
) {
    let iconst_of = |v: Value| -> Option<i64> {
        let i = func.dfg.value_def(func.dfg.resolve_aliases(v)).inst()?;
        match func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits()),
            _ => None,
        }
    };
    // 1. Collect `bound = base - M` (1 <= M <= i64::MAX / 2, scalar i32/i64).
    let mut sub_bounds: rustc_hash::FxHashMap<Value, (Value, u64)> = rustc_hash::FxHashMap::default();
    let mut add_k: rustc_hash::FxHashMap<Value, (Value, u64)> = rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Binary { opcode, args } = func.dfg.insts[i] else {
                continue;
            };
            if !matches!(opcode, Opcode::Iadd | Opcode::Isub) {
                continue;
            }
            let r = func.dfg.first_result(i);
            let Some(bits) = bits_of(func.dfg.value_type(r)) else { continue };
            if bits != 32 && bits != 64 {
                continue;
            }
            let max_m = 1u64 << (bits - 2);
            let (a0, a1) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
            match opcode {
                Opcode::Iadd => {
                    if let Some(c) = iconst_of(a1) {
                        if c < 0 {
                            let m = (c as i128).unsigned_abs() as u64;
                            if (1..=max_m).contains(&m) {
                                sub_bounds.insert(r, (a0, m));
                            }
                        } else if (c as u64) <= max_m {
                            add_k.insert(r, (a0, c as u64));
                        }
                    } else if let Some(c) = iconst_of(a0) {
                        if c < 0 {
                            let m = (c as i128).unsigned_abs() as u64;
                            if (1..=max_m).contains(&m) {
                                sub_bounds.insert(r, (a1, m));
                            }
                        } else if (c as u64) <= max_m {
                            add_k.insert(r, (a1, c as u64));
                        }
                    }
                }
                Opcode::Isub => {
                    if let Some(c) = iconst_of(a1) {
                        let m = c as u64;
                        if (1..=max_m).contains(&m) {
                            sub_bounds.insert(r, (a0, m));
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    if sub_bounds.is_empty() {
        return;
    }

    // Parse an `icmp` into a `brif` arm's unsigned `base >= min_val` fact.
    let brif_ge_const = |term: Inst, arm: usize| -> Option<(Value, u64)> {
        let InstructionData::Brif { arg, .. } = func.dfg.insts[term] else { return None };
        let ci = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()?;
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else { return None };
        let cc = if arm == 0 { cond } else { cond.complement() };
        let (a0, a1) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        let (x, cc, k) = if let Some(c) = iconst_of(a1) {
            (a0, cc, c as u64)
        } else if let Some(c) = iconst_of(a0) {
            (a1, cc.swap_args(), c as u64)
        } else {
            return None;
        };
        match cc {
            IntCC::UnsignedGreaterThanOrEqual => Some((x, k)),
            IntCC::UnsignedGreaterThan => Some((x, k.checked_add(1)?)),
            _ => None,
        }
    };

    // Parse an `icmp` into a `brif` arm's unsigned `lhs <= rhs` fact.
    let brif_le_val = |term: Inst, arm: usize| -> Option<(Value, Value)> {
        let InstructionData::Brif { arg, .. } = func.dfg.insts[term] else { return None };
        let ci = func.dfg.value_def(func.dfg.resolve_aliases(arg)).inst()?;
        let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[ci] else { return None };
        let cc = if arm == 0 { cond } else { cond.complement() };
        let (a0, a1) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
        match cc {
            IntCC::UnsignedLessThanOrEqual => Some((a0, a1)),
            IntCC::UnsignedGreaterThanOrEqual => Some((a1, a0)),
            _ => None,
        }
    };

    // 2. Collect edge guards on single-predecessor blocks and per-edge facts.
    let mut ge_guards: rustc_hash::FxHashMap<Value, Vec<(Block, u64)>> = rustc_hash::FxHashMap::default();
    let mut le_guards: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> = rustc_hash::FxHashMap::default();
    let mut le_val_all: rustc_hash::FxHashMap<(Value, Value), Vec<Block>> = rustc_hash::FxHashMap::default();
    let mut ge_pending_sub: Vec<(Value, Value, Block, u64)> = Vec::new();
    for b in func.layout.blocks() {
        let mut preds = cfg.pred_iter(b);
        let (Some(pr), None) = (preds.next(), preds.next()) else { continue };
        let InstructionData::Brif { blocks, .. } = func.dfg.insts[pr.inst] else { continue };
        let b0 = blocks[0].block(&func.dfg.value_lists);
        let b1 = blocks[1].block(&func.dfg.value_lists);
        if b0 == b1 {
            continue;
        }
        let arm = if b0 == b { 0 } else if b1 == b { 1 } else { continue };
        if let Some((x, k)) = brif_ge_const(pr.inst, arm) {
            ge_guards.entry(x).or_default().push((b, k));
            if let Some(xi) = func.dfg.value_def(x).inst()
                && let InstructionData::Binary {
                    opcode: Opcode::Isub,
                    args,
                } = func.dfg.insts[xi]
            {
                let base = func.dfg.resolve_aliases(args[0]);
                let sub = func.dfg.resolve_aliases(args[1]);
                ge_pending_sub.push((base, sub, b, k));
            }
        }
        if let Some((lo, hi)) = brif_le_val(pr.inst, arm) {
            le_val_all.entry((lo, hi)).or_default().push(b);
            if sub_bounds.contains_key(&hi) {
                le_guards.entry((lo, hi)).or_default().push(b);
            }
        }
    }
    // If `diff = base - sub`, `sub <= base` dominates `b`, and `diff >= k` at `b`,
    // then `base - sub` cannot underflow so `base >= k` holds at `b`.
    for (base, sub, b, k) in ge_pending_sub {
        if le_val_all
            .get(&(sub, base))
            .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, b, &func.layout)))
        {
            ge_guards.entry(base).or_default().push((b, k));
        }
    }

    let edge_proves_le = |pred_b: Block, pred_t: Inst, target: Block, arg: Value, bound: Value| -> bool {
        if let InstructionData::Brif { blocks, .. } = func.dfg.insts[pred_t] {
            let b0 = blocks[0].block(&func.dfg.value_lists);
            let b1 = blocks[1].block(&func.dfg.value_lists);
            if b0 != b1 {
                let arm = if b0 == target { Some(0) } else if b1 == target { Some(1) } else { None };
                if let Some(arm) = arm
                    && brif_le_val(pred_t, arm) == Some((arg, bound))
                {
                    return true;
                }
            }
        }
        le_guards
            .get(&(arg, bound))
            .is_some_and(|gs| gs.iter().any(|&g| dt.dominates(g, pred_b, &func.layout)))
    };

    let base_ge_at = |base: Value, m: u64, at: Block| -> bool {
        ge_guards
            .get(&base)
            .is_some_and(|gs| gs.iter().any(|&(g, k)| k >= m && dt.dominates(g, at, &func.layout)))
    };

    // 3. Derive block-param `p <= bound` when every incoming edge proves it.
    let mut param_le: rustc_hash::FxHashMap<Value, Vec<(Block, Value, u64)>> = rustc_hash::FxHashMap::default();
    for b in func.layout.blocks() {
        let params: Vec<Value> = func.dfg.block_params(b).to_vec();
        if params.is_empty() {
            continue;
        }
        let preds: Vec<_> = cfg.pred_iter(b).collect();
        if preds.is_empty() || preds.len() > 16 {
            continue;
        }
        for (k, &pv) in params.iter().enumerate() {
            // Collect candidate `bound` from the first non-self predecessor edge.
            let mut cands: Vec<Value> = Vec::new();
            for &pr in &preds {
                let Some(bc) = func.dfg.insts[pr.inst]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                    .iter()
                    .find(|bc| bc.block(&func.dfg.value_lists) == b)
                else {
                    cands.clear();
                    break;
                };
                let Some(av) = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value()) else {
                    cands.clear();
                    break;
                };
                let av = func.dfg.resolve_aliases(av);
                if av == pv {
                    continue;
                }
                if let InstructionData::Brif { blocks, .. } = func.dfg.insts[pr.inst] {
                    let b0 = blocks[0].block(&func.dfg.value_lists);
                    let b1 = blocks[1].block(&func.dfg.value_lists);
                    if b0 != b1 {
                        let arm = if b0 == b { 0 } else { 1 };
                        if let Some((lo, hi)) = brif_le_val(pr.inst, arm)
                            && lo == av
                            && sub_bounds.contains_key(&hi)
                        {
                            cands.push(hi);
                            break;
                        }
                    }
                }
                if let Some((&(_, hi), _)) = le_guards.iter().find(|((lo, _), gs)| {
                    *lo == av && gs.iter().any(|&g| dt.dominates(g, pr.block, &func.layout))
                }) {
                    cands.push(hi);
                    break;
                }
            }
            for bound in cands {
                let Some(&(base, m)) = sub_bounds.get(&bound) else { continue };
                let Some(bound_i) = func.dfg.value_def(bound).inst() else { continue };
                let Some(bound_b) = func.layout.inst_block(bound_i) else { continue };
                if !dt.dominates(bound_b, b, &func.layout) || !base_ge_at(base, m, b) {
                    continue;
                }
                let all_ok = preds.iter().all(|&pr| {
                    let mut dests = func.dfg.insts[pr.inst]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .iter()
                        .filter(|bc| bc.block(&func.dfg.value_lists) == b);
                    let (Some(bc), None) = (dests.next(), dests.next()) else { return false };
                    let Some(av) = bc.args(&func.dfg.value_lists).nth(k).and_then(|a| a.as_value()) else {
                        return false;
                    };
                    let av = func.dfg.resolve_aliases(av);
                    av == pv || edge_proves_le(pr.block, pr.inst, b, av, bound)
                });
                if all_ok {
                    param_le.entry(pv).or_default().push((b, base, m));
                    break;
                }
            }
        }
    }

    let prove_le_sub = |v: Value, at: Block| -> Option<(Value, u64)> {
        if let Some(fs) = param_le.get(&v)
            && let Some(&(_, base, m)) = fs.iter().find(|&&(db, _, _)| dt.dominates(db, at, &func.layout))
        {
            return Some((base, m));
        }
        for (&(lo, bound), gs) in &le_guards {
            if lo == v
                && let Some(&(base, m)) = sub_bounds.get(&bound)
                && base_ge_at(base, m, at)
                && gs.iter().any(|&g| dt.dominates(g, at, &func.layout))
            {
                return Some((base, m));
            }
        }
        None
    };

    // 4. Fold `icmp`s settled by `v <= base - M` (base >= M).
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::IntCompare { cond, args, .. } = func.dfg.insts[i] else {
                continue;
            };
            let (a0, a1) = (func.dfg.resolve_aliases(args[0]), func.dfg.resolve_aliases(args[1]));
            let mut truth: Option<bool> = None;
            // Case A: overflow test between `v` and `v + K` (`0 <= K <= M`).
            for (s, v, cc) in [(a0, a1, cond), (a1, a0, cond.swap_args())] {
                if let Some(&(sv, k)) = add_k.get(&s)
                    && sv == v
                    && let Some((_, m)) = prove_le_sub(v, b)
                    && k <= m
                {
                    truth = match cc {
                        IntCC::UnsignedLessThan => Some(false),
                        IntCC::UnsignedGreaterThanOrEqual => Some(true),
                        _ => None,
                    };
                    if truth.is_some() {
                        break;
                    }
                }
            }
            // Case B: upper-bound test between `v + K` and `base` (`0 <= K <= M`).
            if truth.is_none() {
                for (s, base_cmp, cc) in [(a0, a1, cond), (a1, a0, cond.swap_args())] {
                    if let Some(&(v, k)) = add_k.get(&s)
                        && let Some((base, m)) = prove_le_sub(v, b)
                        && base == base_cmp
                        && k <= m
                    {
                        truth = match cc {
                            IntCC::UnsignedLessThanOrEqual => Some(true),
                            IntCC::UnsignedGreaterThan => Some(false),
                            IntCC::UnsignedLessThan if k < m => Some(true),
                            IntCC::UnsignedGreaterThanOrEqual if k < m => Some(false),
                            _ => None,
                        };
                        if truth.is_some() {
                            break;
                        }
                    }
                }
            }
            let Some(tv) = truth else { continue };
            let r = func.dfg.first_result(i);
            let mut folded_brif = false;
            if fold_brif_same_pass
                && let Some(t) = func.layout.last_inst(b)
                && let InstructionData::Brif { arg, .. } = func.dfg.insts[t]
                && func.dfg.resolve_aliases(arg) == r
            {
                fixes.push(Fix::Jump(t, usize::from(!tv)));
                folded_brif = true;
            }
            if !folded_brif {
                fixes.push(Fix::Const(r, i64::from(tv)));
            }
        }
    }
}

fn apply(func: &mut Function, an: &mut Analysis, fixes: Vec<Fix>) -> usize {
    if fixes.is_empty() {
        return 0;
    }
    let n = fixes.len();
    let mut cfg_changed = false;
    for f in fixes {
        match f {
            Fix::Alias(v, w) => {
                let Some(inst) = func.dfg.value_def(v).inst() else { continue };
                if v != w && func.dfg.inst_results(inst).len() == 1 {
                    func.dfg.clear_results(inst);
                    func.layout.remove_inst(inst);
                    func.dfg.change_to_alias(v, w);
                }
            }
            Fix::Const(v, k) => {
                let ty = func.dfg.value_type(v);
                let Some(inst) = func.dfg.value_def(v).inst() else { continue };
                if func.dfg.inst_results(inst).len() != 1 {
                    continue;
                }
                let mut pos = FuncCursor::new(func).at_inst(inst);
                let c = pos.ins().iconst(ty, k);
                func.dfg.clear_results(inst);
                func.layout.remove_inst(inst);
                func.dfg.change_to_alias(v, c);
            }
            Fix::Jump(inst, arm) => {
                let InstructionData::Brif { blocks, .. } = func.dfg.insts[inst] else { continue };
                let dest = blocks[arm];
                let block = dest.block(&func.dfg.value_lists);
                let args: Vec<cranelift_codegen::ir::BlockArg> = dest.args(&func.dfg.value_lists).collect();
                func.dfg.insts[inst] = InstructionData::Jump {
                    opcode: Opcode::Jump,
                    destination: cranelift_codegen::ir::BlockCall::new(block, args.iter().copied(), &mut func.dfg.value_lists),
                };
                cfg_changed = true;
            }
            Fix::ToBxor(inst) => {
                let InstructionData::Binary { opcode: Opcode::Isub, args } = func.dfg.insts[inst] else { continue };
                func.dfg.insts[inst] = InstructionData::Binary { opcode: Opcode::Bxor, args };
            }
            Fix::NoCarry(inst) => {
                let InstructionData::Binary { args: [x, y], .. } = func.dfg.insts[inst] else { continue };
                let results: Vec<Value> = func.dfg.inst_results(inst).to_vec();
                let [sum, flag] = results[..] else { continue };
                let ty = func.dfg.value_type(sum);
                let mut pos = FuncCursor::new(func).at_inst(inst);
                let s = pos.ins().iadd(x, y);
                let z = pos.ins().iconst(cranelift_codegen::ir::types::I8, 0);
                let _ = ty;
                func.dfg.clear_results(inst);
                func.layout.remove_inst(inst);
                func.dfg.change_to_alias(sum, s);
                func.dfg.change_to_alias(flag, z);
            }
        }
    }
    if cfg_changed {
        an.invalidate(func);
    }
    n
}

/// `a + b` cannot carry out of the width.
fn no_carry(a: &Range, b: &Range) -> bool {
    let m = if a.bits >= 64 { u64::MAX } else { (1u64 << a.bits) - 1 };
    a.uhi.checked_add(b.uhi).is_some_and(|s| s <= m)
}

/// Every bit a value `<= uhi` can have set: all bits up to `uhi`'s top
/// bit (`uhi = 0x100` allows `0xff`, so the bound alone says nothing about
/// the low bits).
fn cover(uhi: u64) -> u64 {
    if uhi == 0 { 0 } else { u64::MAX >> uhi.leading_zeros() }
}

#[allow(dead_code)]
fn block_of(func: &Function, inst: Inst) -> Option<Block> {
    func.layout.inst_block(inst)
}
