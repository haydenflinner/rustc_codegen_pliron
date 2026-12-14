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
use cranelift_codegen::ir::condcodes::IntCC;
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
    let mut rs = Ranges::new(func, cfg).with_facts(facts);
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
                        if pliron_cfg::env_is("PLIRON_UREMCMP", "1") {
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
                            Opcode::Isub if pliron_cfg::env_is("PLIRON_SUBXOR", "1") => {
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
    fixes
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
