//! Fold `icmp CC (select c, K, x), K` through the select.
//!
//! rustc's `Option::is_some` niche test lowers to
//! `select c, 0, ptr; icmp eq _, 0` — the merge block then pays
//! `mov 0; cmp; csel; cmp` (plus a second `csel` for the payload
//! advance) where LLVM keeps one `cmp; b.eq`. When the live arm's
//! compare `x CC K` is provably constant — `x` non-null vs `K=0`, or
//! `x <u 0` / `x >=u 0` which need no proof — the whole compare
//! collapses to `c`, `!c`, or a constant and the select dies.
//!
//! `PLIRON_NFOLD=0` disables it. `run_with(.., plain)` also folds the bare
//! `icmp eq/ne p, 0` left once webmerge collapsed such a select to `p`
//! (step `nfold2`, `PLIRON_NFOLD2`).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::{CondCode, IntCC};
use cranelift_codegen::ir::{
    Function, Inst, InstBuilder, InstructionData, Opcode, Value, ValueDef,
};

use crate::jumpthread::NonNull;

fn const64(func: &Function, v: Value) -> Option<u64> {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.insts[func.dfg.value_def(v).inst()?] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(imm.bits() as u64),
        _ => None,
    }
}

fn sext(x: u64, bits: u32) -> i64 {
    let sh = 64 - bits.min(64);
    ((x << sh) as i64) >> sh
}

fn icmp_cc(cc: IntCC, a: u64, b: u64, bits: u32) -> bool {
    let m = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let (a, b) = (a & m, b & m);
    let (sa, sb) = (sext(a, bits), sext(b, bits));
    match cc {
        IntCC::Equal => a == b,
        IntCC::NotEqual => a != b,
        IntCC::SignedLessThan => sa < sb,
        IntCC::SignedGreaterThanOrEqual => sa >= sb,
        IntCC::SignedGreaterThan => sa > sb,
        IntCC::SignedLessThanOrEqual => sa <= sb,
        IntCC::UnsignedLessThan => a < b,
        IntCC::UnsignedGreaterThanOrEqual => a >= b,
        IntCC::UnsignedGreaterThan => a > b,
        IntCC::UnsignedLessThanOrEqual => a <= b,
    }
}

/// `x CC k` provably constant: unsigned bounds vs 0 need no proof;
/// `x != 0` for a non-null `x`.
fn provable_cmp(func: &Function, nn: &NonNull, cc: IntCC, x: Value, k: u64) -> Option<bool> {
    if k != 0 {
        return None;
    }
    match cc {
        IntCC::UnsignedLessThan => Some(false),
        IntCC::UnsignedGreaterThanOrEqual => Some(true),
        IntCC::Equal | IntCC::UnsignedLessThanOrEqual if nn.is(func, x) => Some(false),
        IntCC::NotEqual | IntCC::UnsignedGreaterThan if nn.is(func, x) => Some(true),
        _ => None,
    }
}

/// The folded result: replace with `c`, `!c`, a constant, or a direct raw compare.
enum Fold {
    C(Value),
    NotC(Value),
    K(u64),
    RawCmp {
        raw: Value,
        target: u64,
        cc: IntCC,
    },
}

fn mask64(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

fn peel_clif_sub_const(func: &Function, v: Value, bits: u32) -> (Value, u64, Value) {
    let v = func.dfg.resolve_aliases(v);
    if let Some(i) = func.dfg.value_def(v).inst() {
        match func.dfg.insts[i] {
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [a, b],
            } => {
                if let Some(k) = const64(func, b) {
                    return (func.dfg.resolve_aliases(a), k & mask64(bits), v);
                }
            }
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                if let Some(k) = const64(func, b) {
                    return (
                        func.dfg.resolve_aliases(a),
                        0u64.wrapping_sub(k) & mask64(bits),
                        v,
                    );
                }
                if let Some(k) = const64(func, a) {
                    return (
                        func.dfg.resolve_aliases(b),
                        0u64.wrapping_sub(k) & mask64(bits),
                        v,
                    );
                }
            }
            _ => {}
        }
    }
    (v, 0, v)
}

/// Match `select c, tagged, untagged` (or swapped) where `tagged = uextend?(raw - lo) + off`
/// and `c == niche_on_true` iff `(raw - lo) mod 2^w_raw <= r_max`, with `untagged`
/// strictly outside `[off, off + r_max]`.
fn fold_niche_range_clif(
    func: &Function,
    c: Value,
    niche_on_true: bool,
    tagged: Value,
    untagged: u64,
    w_discr: u32,
    cond: IntCC,
    k: u64,
) -> Option<Fold> {
    if !matches!(cond, IntCC::Equal | IntCC::NotEqual) || w_discr > 64 || w_discr == 0 {
        return None;
    }
    let m_discr = mask64(w_discr);
    let u_untagged = untagged & m_discr;
    let u_k = k & m_discr;

    // Peel outer `+ off` / `- (-off)` at `w_discr`.
    let tagged = func.dfg.resolve_aliases(tagged);
    let (mid, u_off) = if let Some(mi) = func.dfg.value_def(tagged).inst() {
        match func.dfg.insts[mi] {
            InstructionData::Binary {
                opcode: Opcode::Iadd,
                args: [a, b],
            } => {
                if let Some(off) = const64(func, b) {
                    (func.dfg.resolve_aliases(a), off & m_discr)
                } else if let Some(off) = const64(func, a) {
                    (func.dfg.resolve_aliases(b), off & m_discr)
                } else {
                    (tagged, 0)
                }
            }
            InstructionData::Binary {
                opcode: Opcode::Isub,
                args: [a, b],
            } => {
                if let Some(off) = const64(func, b) {
                    (
                        func.dfg.resolve_aliases(a),
                        0u64.wrapping_sub(off) & m_discr,
                    )
                } else {
                    (tagged, 0)
                }
            }
            _ => (tagged, 0),
        }
    } else {
        (tagged, 0)
    };

    let d_val = if let Some(zi) = func.dfg.value_def(mid).inst()
        && let InstructionData::Unary {
            opcode: Opcode::Uextend,
            arg,
        } = func.dfg.insts[zi]
    {
        func.dfg.resolve_aliases(arg)
    } else {
        mid
    };
    let d_ty = func.dfg.value_type(d_val);
    if !d_ty.is_int() {
        return None;
    }
    let w_raw = d_ty.bits();
    if w_raw == 0 || w_raw > w_discr {
        return None;
    }
    let (raw, u_lo, d_expr) = peel_clif_sub_const(func, d_val, w_raw);

    let ci = func.dfg.value_def(c).inst()?;
    let InstructionData::IntCompare {
        opcode: Opcode::Icmp,
        cond: mut cpred,
        args: [ca, cb],
    } = func.dfg.insts[ci]
    else {
        return None;
    };
    let (ca, cb) = (func.dfg.resolve_aliases(ca), func.dfg.resolve_aliases(cb));
    if func.dfg.value_type(ca).bits() != w_raw {
        return None;
    }
    if !niche_on_true {
        cpred = cpred.complement();
    }
    let m_raw = mask64(w_raw);
    let (lhs, u_c) = if let Some(kc) = const64(func, cb) {
        (ca, kc & m_raw)
    } else if let Some(kc) = const64(func, ca) {
        cpred = cpred.swap_args();
        (cb, kc & m_raw)
    } else {
        return None;
    };

    let same_d = lhs == d_expr || {
        let (r2, lo2, _) = peel_clif_sub_const(func, lhs, w_raw);
        r2 == raw && lo2 == u_lo
    };
    let u_r = if same_d {
        match cpred {
            IntCC::UnsignedLessThanOrEqual => u_c,
            IntCC::UnsignedLessThan if u_c > 0 => u_c - 1,
            IntCC::Equal if u_c == 0 => 0,
            _ => return None,
        }
    } else if lhs == raw {
        match cpred {
            IntCC::UnsignedGreaterThanOrEqual if u_c == u_lo && u_lo > 0 => m_raw - u_lo,
            IntCC::UnsignedGreaterThan if u_c < m_raw && u_c + 1 == u_lo => m_raw - u_lo,
            IntCC::UnsignedLessThanOrEqual if u_lo == 0 => u_c,
            IntCC::UnsignedLessThan if u_lo == 0 && u_c > 0 => u_c - 1,
            IntCC::Equal if u_c == u_lo => 0,
            IntCC::SignedLessThan if u_c == 0 && u_lo == (1u64 << (w_raw - 1)) => {
                (1u64 << (w_raw - 1)) - 1
            }
            _ => return None,
        }
    } else {
        return None;
    };

    let u_hi = u_off.checked_add(u_r)?;
    if u_hi > m_discr || (u_untagged >= u_off && u_untagged <= u_hi) {
        return None;
    }

    let is_eq = cond == IntCC::Equal;
    if u_k == u_untagged {
        let want_c_true = is_eq != niche_on_true;
        Some(if want_c_true { Fold::C(c) } else { Fold::NotC(c) })
    } else if u_k >= u_off && u_k <= u_hi {
        let target = u_lo.wrapping_add(u_k - u_off) & m_raw;
        Some(Fold::RawCmp {
            raw,
            target,
            cc: cond,
        })
    } else {
        Some(Fold::K(u64::from(!is_eq)))
    }
}

/// `v` already carries the icmp 0/1 convention, so it can stand in for a
/// compare result: icmp/fcmp results, `x & 1`, and select/const bools.
fn canonical_bool(func: &Function, v: Value) -> bool {
    let v = func.dfg.resolve_aliases(v);
    match func.dfg.value_def(v) {
        ValueDef::Result(i, _) => match func.dfg.insts[i] {
            InstructionData::IntCompare {
                opcode: Opcode::Icmp,
                ..
            }
            | InstructionData::FloatCompare { .. } => true,
            InstructionData::Binary {
                opcode: Opcode::Band,
                args,
            } => const64(func, args[0]) == Some(1) || const64(func, args[1]) == Some(1),
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => matches!(imm.bits() as u64, 0 | 1),
            InstructionData::Ternary {
                opcode: Opcode::Select,
                args,
            } => canonical_bool(func, args[1]) && canonical_bool(func, args[2]),
            _ => false,
        },
        _ => false,
    }
}

fn fold_of(func: &Function, nn: &NonNull, i: Inst, plain: bool, niche_discr: bool) -> Option<Fold> {
    let InstructionData::IntCompare { mut cond, args, .. } = func.dfg.insts[i] else {
        return None;
    };
    let (sv, k) = if let Some(k) = const64(func, args[1]) {
        (args[0], k)
    } else if niche_discr && let Some(k) = const64(func, args[0]) {
        cond = cond.swap_args();
        (args[1], k)
    } else {
        return None;
    };
    let bits = func.dfg.value_type(sv).bits();
    let sel = func.dfg.resolved_value_def(sv).inst().and_then(|si| match func.dfg.insts[si] {
        InstructionData::Ternary { opcode: Opcode::Select, args } => Some(args),
        _ => None,
    });
    let Some(sa) = sel else {
        // `plain`: the select already collapsed to its live arm (webmerge
        // folds `select c, p, 0` to `p` when `p` is 0 exactly on `!c`), so
        // the compare is the bare null test of a non-null pointer.
        if !plain || const64(func, sv).is_some() || !matches!(cond, IntCC::Equal | IntCC::NotEqual) {
            return None;
        }
        return provable_cmp(func, nn, cond, func.dfg.resolve_aliases(sv), k).map(|r| Fold::K(r as u64));
    };
    let (c, t, f) = (
        func.dfg.resolve_aliases(sa[0]),
        func.dfg.resolve_aliases(sa[1]),
        func.dfg.resolve_aliases(sa[2]),
    );
    let (x, const_res, const_is_t, ku) = match (const64(func, t), const64(func, f)) {
        (Some(kt), Some(kf)) if niche_discr => {
            let a = icmp_cc(cond, kt, k, bits);
            let b2 = icmp_cc(cond, kf, k, bits);
            return match (a, b2) {
                (true, false) => Some(Fold::C(c)),
                (false, true) => Some(Fold::NotC(c)),
                (true, true) => Some(Fold::K(1)),
                (false, false) => Some(Fold::K(0)),
            };
        }
        (Some(kt), None) => (f, icmp_cc(cond, kt, k, bits), true, kt),
        (None, Some(kf)) => (t, icmp_cc(cond, kf, k, bits), false, kf),
        _ => return None,
    };
    if niche_discr
        && let Some(rf) = fold_niche_range_clif(func, c, !const_is_t, x, ku, bits, cond, k)
    {
        return Some(rf);
    }
    let xcmp = provable_cmp(func, nn, cond, x, k);
    if xcmp.is_none()
        && pliron_cfg::tracing_on()
        && tracing::enabled!(target: "pliron::niche", tracing::Level::DEBUG)
    {
        if pliron_cfg::tracing_on() {
            tracing::debug!(target: "pliron::niche", "nfold reject i{i}: cond {cond:?} x {x} k {k}")
        };
        if let ValueDef::Param(pb, _) = func.dfg.value_def(x) {
            if pliron_cfg::tracing_on() {
                tracing::debug!(target: "pliron::niche", "  param-in-set={}", nn.params_debug(func, x))
            };
            for b in func.layout.blocks().collect::<Vec<_>>() {
                for i in func.layout.block_insts(b).collect::<Vec<_>>() {
                    for (ei, bc) in func.dfg.insts[i]
                        .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
                        .into_iter()
                        .enumerate()
                    {
                        if bc.block(&func.dfg.value_lists) == pb {
                            for a in bc.args(&func.dfg.value_lists) {
                                if pliron_cfg::tracing_on() {
                                    tracing::debug!(target: "pliron::niche", "  edge i{i} ei{ei} arg {a:?} nn={} en={}",
                                        a.as_value().is_some_and(|v| nn.is(func, v)),
                                        a.as_value().is_some_and(|v| nn.is_edge(func, i, ei, v)),
                                    )
                                };
                                if let Some(v) = a.as_value() {
                                    let mut w = func.dfg.resolve_aliases(v);
                                    for _ in 0..6 {
                                        match nn.derived_debug(func, w) {
                                            Some(bb) => {
                                                if pliron_cfg::tracing_on() {
                                                    tracing::debug!(target: "pliron::niche", "    derived[{w}] = {bb} real={}",
                                                        func.dfg.value_is_real(bb)
                                                    )
                                                };
                                                w = func.dfg.resolve_aliases(bb);
                                            }
                                            None => break,
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let xcmp = xcmp?;
    let (a, b2) = if const_is_t {
        (const_res, xcmp)
    } else {
        (xcmp, const_res)
    };
    match (a, b2) {
        (true, false) => Some(Fold::C(c)),
        (false, true) => Some(Fold::NotC(c)),
        (true, true) => Some(Fold::K(1)),
        (false, false) => Some(Fold::K(0)),
    }
}

pub fn run(func: &mut Function, nn: &NonNull) -> usize {
    run_with(func, nn, false)
}

/// `plain`: also fold `icmp eq/ne p, 0` of a non-null `p` with no select
/// in between (`PLIRON_NFOLD2`, after webmerge).
pub fn run_with(func: &mut Function, nn: &NonNull, plain: bool) -> usize {
    run_with_niche_discr(
        func,
        nn,
        plain,
        pliron_cfg::env_is("PLIRON_NICHE_DISCR", "1"),
    )
}

pub fn run_with_niche_discr(
    func: &mut Function,
    nn: &NonNull,
    plain: bool,
    niche_discr: bool,
) -> usize {
    let mut n = 0;
    let mut rewrites: Vec<(Inst, Fold)> = Vec::new();
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if let Some(f) = fold_of(func, nn, i, plain, niche_discr) {
                rewrites.push((i, f));
            }
        }
    }
    for (i, f) in rewrites {
        if matches!(f, Fold::RawCmp { .. }) && !pliron_cfg::bisect("niche_discr") {
            continue;
        }
        let res = func.dfg.first_result(i);
        if pliron_cfg::tracing_on()
            && tracing::enabled!(target: "pliron::niche", tracing::Level::DEBUG)
        {
            let t = match f {
                Fold::C(c) => format!("c {c}"),
                Fold::NotC(c) => format!("!c {c}"),
                Fold::K(k) => format!("k {k}"),
                Fold::RawCmp { raw, target, cc } => format!("raw {raw} {cc:?} {target}"),
            };
            tracing::debug!(target: "pliron::niche", "nfold fold i{i} -> {t}");
        }
        // `c` is a select condition — any nonzero truthy value, not the
        // 0/1 an icmp result must be — so canonicalize with a compare
        // rather than aliasing or `bnot` (which keeps `!1 = 0xFE` truthy
        // for a bit-flag cond). A canonical bool can be aliased directly,
        // which also keeps edge-cond folds (`selargs`) matching.
        match f {
            Fold::C(c)
                if canonical_bool(func, c)
                    && func.dfg.value_type(c) == func.dfg.value_type(res) =>
            {
                func.dfg.clear_results(i);
                func.layout.remove_inst(i);
                func.dfg.change_to_alias(res, c);
            }
            Fold::C(c) | Fold::NotC(c) => {
                let ty = func.dfg.value_type(c);
                let z = FuncCursor::new(&mut *func).at_inst(i).ins().iconst(ty, 0);
                func.dfg.insts[i] = InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: if matches!(f, Fold::C(_)) {
                        IntCC::NotEqual
                    } else {
                        IntCC::Equal
                    },
                    args: [c, z],
                };
            }
            Fold::K(k) => {
                func.dfg.insts[i] = InstructionData::UnaryImm {
                    opcode: Opcode::Iconst,
                    imm: (k as i64).into(),
                };
            }
            Fold::RawCmp { raw, target, cc } => {
                let rty = func.dfg.value_type(raw);
                // Cranelift `iconst_bounds` requires the immediate to fit in
                // the unsigned bit-mask of `rty` (zero-extended, not sign-extended).
                let imm = (target & mask64(rty.bits())) as i64;
                let kv = FuncCursor::new(&mut *func).at_inst(i).ins().iconst(rty, imm);
                func.dfg.insts[i] = InstructionData::IntCompare {
                    opcode: Opcode::Icmp,
                    cond: cc,
                    args: [raw, kv],
                };
            }
        }
        n += 1;
    }
    n
}
