//! `PLIRON_SATCLAMP`: the clamps around a saturating float-to-int
//! conversion that the surrounding code already makes redundant.
//!
//! Rust's `f as u8` lowers to `ireduce.i8(umin(umax(fcvt_to_uint_sat.i32 f,
//! 0), 255))`. `umax v, 0` is `v` for any unsigned `v`. The `umin` with `K`
//! is the identity when every path to it passed an edge on which `f < C`
//! (or `f <= C'`) holds with `C <= K + 1` (`C' < K + 1`): the truncation is
//! then at most `K`, and NaN converts to 0. num-traits' `NumCast` checks
//! `f > -1.0 && f < 256.0` ahead of every `as u8`, so image's per-pixel
//! `FloatNearest` conversion paid `fcvtzu; cmp; csel; cmp; csel` where one
//! `fcvtzu` does.

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::ir::condcodes::{CondCode, FloatCC};
use cranelift_codegen::ir::{Block, Function, InstructionData, Opcode, Value, ValueDef};

/// Largest number of dominators walked for one clamp.
const MAX_WALK: usize = 64;

fn iconst(func: &Function, v: Value) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.try_value_def(v)? {
        ValueDef::Result(i, 0) => match func.dfg.insts[i] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => {
                let bits = func.dfg.value_type(v).bits();
                let m = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                Some((imm.bits() as u64) & m)
            }
            _ => None,
        },
        _ => None,
    }
}

fn fconst(func: &Function, v: Value) -> Option<f64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.try_value_def(v)? {
        ValueDef::Result(i, 0) => match func.dfg.insts[i] {
            InstructionData::UnaryIeee32 { opcode: Opcode::F32const, imm } => {
                Some(f64::from(f32::from_bits(imm.bits())))
            }
            InstructionData::UnaryIeee64 { opcode: Opcode::F64const, imm } => {
                Some(f64::from_bits(imm.bits()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// `cond` (true when `taken`) implies `x < bound` or `x` is NaN, where
/// `bound` is the returned constant; `strict` says `<` rather than `<=`.
fn upper_bound(func: &Function, cond: Value, taken: bool, x: Value) -> Option<(f64, bool)> {
    let cond = func.dfg.resolve_aliases(cond);
    let ValueDef::Result(ci, 0) = func.dfg.try_value_def(cond)? else { return None };
    let InstructionData::FloatCompare { opcode: Opcode::Fcmp, cond: cc, args: [a, b] } =
        func.dfg.insts[ci]
    else {
        return None;
    };
    let (a, b) = (func.dfg.resolve_aliases(a), func.dfg.resolve_aliases(b));
    // Normalize to `x cc C`.
    let (cc, c) = if a == x {
        (cc, fconst(func, b)?)
    } else if b == x {
        (cc.swap_args(), fconst(func, a)?)
    } else {
        return None;
    };
    let cc = if taken { cc } else { cc.complement() };
    // NaN converts to 0, so an unordered outcome never breaks the bound.
    match cc {
        FloatCC::LessThan | FloatCC::UnorderedOrLessThan => Some((c, true)),
        FloatCC::LessThanOrEqual | FloatCC::UnorderedOrLessThanOrEqual => Some((c, false)),
        _ => None,
    }
}

/// Some edge into a dominator of `b` (or `b` itself) is taken only when
/// `x < k + 1` (or `x` is NaN).
fn bounded(func: &Function, cfg: &ControlFlowGraph, dt: &DominatorTree, mut b: Block, x: Value, k: u64) -> bool {
    let lim = k as f64 + 1.0;
    for _ in 0..MAX_WALK {
        let mut preds = cfg.pred_iter(b);
        if let (Some(p), None) = (preds.next(), preds.next())
            && let InstructionData::Brif { arg, blocks, .. } = func.dfg.insts[p.inst]
        {
            let t = blocks[0].block(&func.dfg.value_lists);
            let e = blocks[1].block(&func.dfg.value_lists);
            if t != e {
                let taken = t == b;
                if let Some((c, strict)) = upper_bound(func, arg, taken, x)
                    && (if strict { c <= lim } else { c < lim })
                {
                    return true;
                }
            }
        }
        match dt.idom(b) {
            Some(d) => b = d,
            None => return false,
        }
    }
    false
}

fn vec_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SATCLAMP_VEC", "1"));
    *ON
}

fn x64_narrow_on() -> bool {
    static ON: pliron_cfg::EnvMemo<bool> =
        pliron_cfg::EnvMemo::new(|| pliron_cfg::env_is("PLIRON_SATCLAMP_X64_NARROW", "1"));
    *ON
}

/// A vector of zeros: `splat 0` or an all-zero `vconst`.
fn vzero(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    let Some(ValueDef::Result(i, 0)) = func.dfg.try_value_def(v) else { return false };
    match func.dfg.insts[i] {
        InstructionData::Unary { opcode: Opcode::Splat, arg } => iconst(func, arg) == Some(0),
        InstructionData::UnaryConst { opcode: Opcode::Vconst, constant_handle } => {
            func.dfg.constants.get(constant_handle).as_slice().iter().all(|&b| b == 0)
        }
        _ => false,
    }
}

/// On x86-64, `lower.isle` rules 4/5 fold
/// `ireduce.{i8,i16}(umin(umax(fcvt_to_uint_sat.i32 f, 0), 255|65535))` into
/// branchless `maxss 0; minss max; cvttss2si` (4 insns vs 9 branchy insns for
/// bare `fcvt_to_uint_sat.i32`). Collect those `(umax, umin)` pairs so
/// `satclamp` does not defeat them on x86-64.
fn collect_x64_narrow_clamps(
    func: &Function,
) -> rustc_hash::FxHashSet<cranelift_codegen::ir::Inst> {
    use cranelift_codegen::ir::types;
    let mut keep = rustc_hash::FxHashSet::default();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            let InstructionData::Unary { opcode: Opcode::Ireduce, arg } = func.dfg.insts[i]
            else {
                continue;
            };
            let max_k = match func.dfg.value_type(func.dfg.first_result(i)) {
                types::I8 => 0xff,
                types::I16 => 0xffff,
                _ => continue,
            };
            let umin_v = func.dfg.resolve_aliases(arg);
            let Some(ValueDef::Result(umin_i, 0)) = func.dfg.try_value_def(umin_v) else {
                continue;
            };
            let InstructionData::Binary { opcode: Opcode::Umin, args: [p, q] } =
                func.dfg.insts[umin_i]
            else {
                continue;
            };
            let umax_v = match (iconst(func, p), iconst(func, q)) {
                (_, Some(k)) if k == max_k => func.dfg.resolve_aliases(p),
                (Some(k), _) if k == max_k => func.dfg.resolve_aliases(q),
                _ => continue,
            };
            let Some(ValueDef::Result(umax_i, 0)) = func.dfg.try_value_def(umax_v) else {
                continue;
            };
            let InstructionData::Binary { opcode: Opcode::Umax, args: [a, c] } =
                func.dfg.insts[umax_i]
            else {
                continue;
            };
            let cvt_v = match (iconst(func, a), iconst(func, c)) {
                (_, Some(0)) => func.dfg.resolve_aliases(a),
                (Some(0), _) => func.dfg.resolve_aliases(c),
                _ => continue,
            };
            let Some(ValueDef::Result(cvt_i, 0)) = func.dfg.try_value_def(cvt_v) else {
                continue;
            };
            if matches!(
                func.dfg.insts[cvt_i],
                InstructionData::Unary { opcode: Opcode::FcvtToUintSat, .. }
            ) && func.dfg.value_type(cvt_v) == types::I32
            {
                keep.insert(umin_i);
                keep.insert(umax_i);
            }
        }
    }
    keep
}

pub fn run(func: &mut Function, cfg: &ControlFlowGraph, dt: &DominatorTree) -> usize {
    run_with(func, cfg, dt, &pliron_cfg::target::Target::host())
}

pub fn run_with(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    dt: &DominatorTree,
    target: &pliron_cfg::target::Target,
) -> usize {
    let keep_x64 = if target.is_x64() && x64_narrow_on() {
        collect_x64_narrow_clamps(func)
    } else {
        rustc_hash::FxHashSet::default()
    };
    let mut rewrites = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if keep_x64.contains(&i) {
                continue;
            }
            let InstructionData::Binary { opcode: op @ (Opcode::Umax | Opcode::Umin), args: [p, q] } =
                func.dfg.insts[i]
            else {
                continue;
            };
            let ty = func.dfg.value_type(func.dfg.first_result(i));
            if ty.is_vector() {
                // `PLIRON_SATCLAMP_VEC`: a vector `umax v, 0` is `v` (loopvec
                // runs ahead of this step and keeps the scalar clamp's
                // `umax`).
                if op == Opcode::Umax && vec_on() {
                    if vzero(func, q) {
                        rewrites.push((i, func.dfg.resolve_aliases(p)));
                    } else if vzero(func, p) {
                        rewrites.push((i, func.dfg.resolve_aliases(q)));
                    }
                }
                continue;
            }
            let (v, k) = match (iconst(func, p), iconst(func, q)) {
                (_, Some(k)) => (p, k),
                (Some(k), None) => (q, k),
                _ => continue,
            };
            let v = func.dfg.resolve_aliases(v);
            let keep = if op == Opcode::Umax {
                k == 0
            } else {
                // Through the `umax v, 0` ahead of it.
                let mut u = v;
                if let ValueDef::Result(mi, 0) = func.dfg.value_def(u)
                    && let InstructionData::Binary { opcode: Opcode::Umax, args: [a, c] } = func.dfg.insts[mi]
                {
                    if iconst(func, c) == Some(0) {
                        u = func.dfg.resolve_aliases(a);
                    } else if iconst(func, a) == Some(0) {
                        u = func.dfg.resolve_aliases(c);
                    }
                }
                let ValueDef::Result(ci, 0) = func.dfg.value_def(u) else { continue };
                let InstructionData::Unary { opcode: Opcode::FcvtToUintSat, arg: x } = func.dfg.insts[ci]
                else {
                    continue;
                };
                bounded(func, cfg, dt, b, func.dfg.resolve_aliases(x), k)
            };
            if keep {
                rewrites.push((i, v));
            }
        }
    }
    let n = rewrites.len();
    for (i, v) in rewrites {
        let r = func.dfg.first_result(i);
        func.layout.remove_inst(i);
        func.dfg.clear_results(i);
        func.dfg.change_to_alias(r, v);
    }
    n
}
