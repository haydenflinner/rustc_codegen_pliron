//! Sparse Conditional Constant Propagation + correlated pure-phi-cond edge
//! threading (`PLIRON_IR_SCCP=1`, default-off).
//!
//! General Wegman & Zadeck SCCP over the pliron LLVM dialect, with:
//! - Integer constant folding for bitwise, shift, add/sub/mul, zext/sext/trunc,
//!   freeze, select, and all 10 `icmp` predicates (exact bit-width masking).
//! - Pointer null / non-null tracking (`Null`, `NonNull`, `NonZero` through
//!   non-truncating `ptrtoint`) and single-predecessor `CondBrOp` edge facts.
//! - Aggregate field tracking across `insertvalue` / `extractvalue` (and pure
//!   `llvm.{uadd,sadd,usub,ssub,umul,smul}.with.overflow` intrinsics).
//! - Pure-block edge threading: when a block contains only pure ops leading to
//!   a `CondBrOp` (no side effects, no op results used outside the block) and
//!   an incoming `BrOp`/`CondBrOp` edge determines the branch condition as
//!   true or false, redirect that edge directly to the taken target.
//!
//! Soundness invariants:
//! - Never folds across side-effecting ops or arbitrary calls (only the six
//!   pure `*.with.overflow` intrinsics).
//! - Never treats `llvm.undef` as a constant (`Overdef`).
//! - Never propagates `NonNull -> NonZero` across a truncating `ptrtoint`.
//! - Never modifies or redirects `st.invokes` unwind edges or landing-pad
//!   targets.
//! - Never threads an edge past a block whose internal op results are used
//!   outside that block.
//! - Strictly linear/bounded worklists with a small fixed outer-round cap.

use std::collections::VecDeque;

use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron::linked_list::ContainsLinkedList;
use pliron::op::{Op, OpId};
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::value::Value;
use pliron_llvm::attributes::ICmpPredicateAttr;
use pliron_llvm::ops::*;
use pliron_llvm::types::PointerType;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::domcheck::{self, Dom};
use crate::inline::{blocks, ops_into};
use crate::opt_body;
use crate::sroa::{gep_offset, mk_const};
use crate::state::{ConstVal, State};
use crate::types::{TyK, classify};

fn intrinsic<'a>(st: &'a State, op: Ptr<Operation>) -> Option<&'a str> {
    st.intrinsics.get(op).map(String::as_str)
}

const MAX_OUTER_ROUNDS: usize = 10;
const MAX_AGG_FIELDS: usize = 8;
const MAX_EDGE_FACT_USES: usize = 32;
const MAX_URANGE_WIDEN: u8 = 4;
const MAX_MEM_RESEEDS: u8 = 4;

/// Inclusive unsigned interval `[lo, hi]` for an integer value of width `w`.
type URange = (u128, u128);

fn urange_join(a: URange, b: URange) -> URange {
    (a.0.min(b.0), a.1.max(b.1))
}

fn urange_intersect(a: URange, b: URange) -> Option<URange> {
    let lo = a.0.max(b.0);
    let hi = a.1.min(b.1);
    (lo <= hi).then_some((lo, hi))
}

fn eval_icmp_urange(pred: ICmpPredicateAttr, a: URange, b: URange) -> Option<bool> {
    match pred {
        ICmpPredicateAttr::EQ => {
            if a.0 == a.1 && b.0 == b.1 && a.0 == b.0 {
                Some(true)
            } else if a.1 < b.0 || b.1 < a.0 {
                Some(false)
            } else {
                None
            }
        }
        ICmpPredicateAttr::NE => {
            if a.1 < b.0 || b.1 < a.0 {
                Some(true)
            } else if a.0 == a.1 && b.0 == b.1 && a.0 == b.0 {
                Some(false)
            } else {
                None
            }
        }
        ICmpPredicateAttr::ULT => {
            if a.1 < b.0 {
                Some(true)
            } else if a.0 >= b.1 {
                Some(false)
            } else {
                None
            }
        }
        ICmpPredicateAttr::ULE => {
            if a.1 <= b.0 {
                Some(true)
            } else if a.0 > b.1 {
                Some(false)
            } else {
                None
            }
        }
        ICmpPredicateAttr::UGT => {
            if a.0 > b.1 {
                Some(true)
            } else if a.1 <= b.0 {
                Some(false)
            } else {
                None
            }
        }
        ICmpPredicateAttr::UGE => {
            if a.0 >= b.1 {
                Some(true)
            } else if a.1 < b.0 {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Refine `a` and `b` under the assumption that `icmp pred a, b` evaluates to `is_true`.
/// Returns `(refined_a, refined_b)` (each `None` if no tightening applies).
fn refine_icmp_urange(
    pred: ICmpPredicateAttr,
    is_true: bool,
    a: URange,
    b: URange,
) -> (Option<URange>, Option<URange>) {
    let p = if is_true {
        pred
    } else {
        match pred {
            ICmpPredicateAttr::EQ => ICmpPredicateAttr::NE,
            ICmpPredicateAttr::NE => ICmpPredicateAttr::EQ,
            ICmpPredicateAttr::ULT => ICmpPredicateAttr::UGE,
            ICmpPredicateAttr::ULE => ICmpPredicateAttr::UGT,
            ICmpPredicateAttr::UGT => ICmpPredicateAttr::ULE,
            ICmpPredicateAttr::UGE => ICmpPredicateAttr::ULT,
            _ => return (None, None),
        }
    };
    match p {
        ICmpPredicateAttr::EQ => {
            let m = urange_intersect(a, b);
            (m, m)
        }
        ICmpPredicateAttr::ULT => {
            let ra = b.1.checked_sub(1).and_then(|hi| urange_intersect(a, (a.0, hi)));
            let rb = a.0.checked_add(1).and_then(|lo| urange_intersect(b, (lo, b.1)));
            (ra, rb)
        }
        ICmpPredicateAttr::ULE => {
            let ra = urange_intersect(a, (a.0, b.1));
            let rb = urange_intersect(b, (a.0, b.1));
            (ra, rb)
        }
        ICmpPredicateAttr::UGT => {
            let ra = b.0.checked_add(1).and_then(|lo| urange_intersect(a, (lo, a.1)));
            let rb = a.1.checked_sub(1).and_then(|hi| urange_intersect(b, (b.0, hi)));
            (ra, rb)
        }
        ICmpPredicateAttr::UGE => {
            let ra = urange_intersect(a, (b.0, a.1));
            let rb = urange_intersect(b, (b.0, a.1));
            (ra, rb)
        }
        _ => (None, None),
    }
}

/// Constant byte offset `a - b` when `a` is derived from `b` via constant-offset
/// `gep` / `bitcast` / `freeze` operations.
fn rel_const_off(ctx: &Context, st: &State, a: Value, b: Value) -> Option<i64> {
    let mut cur = a;
    let mut off = 0i64;
    for _ in 0..8 {
        if cur == b {
            return Some(off);
        }
        let d = cur.defining_op()?;
        if Operation::is_op::<GetElementPtrOp>(d, ctx) {
            let d_off = gep_offset(ctx, st, d)?;
            off = off.checked_add(d_off)?;
            cur = d.deref(ctx).get_operand(ctx, 0);
        } else if Operation::is_op::<BitcastOp>(d, ctx) || Operation::is_op::<FreezeOp>(d, ctx) {
            cur = d.deref(ctx).get_operand(ctx, 0);
        } else {
            return None;
        }
    }
    if cur == b { Some(off) } else { None }
}

/// Match `v = add(p, k)` or `add(k, p)` returning `(p, k mod 2^w)` for constant `k`.
fn match_add_const(ctx: &Context, st: &State, v: Value, w: u32) -> Option<(Value, u128)> {
    let d = v.defining_op()?;
    if !Operation::is_op::<AddOp>(d, ctx) || d.deref(ctx).get_num_operands() != 2 {
        return None;
    }
    let a = d.deref(ctx).get_operand(ctx, 0);
    let b = d.deref(ctx).get_operand(ctx, 1);
    if let Some(Lat::Const(k)) = const_lat(ctx, st, b) {
        return Some((a, k & mask(w)));
    }
    if let Some(Lat::Const(k)) = const_lat(ctx, st, a) {
        return Some((b, k & mask(w)));
    }
    None
}

fn eval_urange(
    ctx: &Context,
    op: Ptr<Operation>,
    get_u: &dyn Fn(Value) -> Option<URange>,
) -> Option<URange> {
    if op.deref(ctx).get_num_results() != 1 {
        return None;
    }
    let r = op.deref(ctx).get_result(ctx, 0);
    let rw = val_width(ctx, r)?;
    let m = mask(rw);
    let ops = op.deref(ctx).get_num_operands();
    if Operation::is_op::<FreezeOp>(op, ctx) && ops == 1 {
        return get_u(op.deref(ctx).get_operand(ctx, 0));
    }
    if Operation::is_op::<ZExtOp>(op, ctx) && ops == 1 {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let aw = val_width(ctx, a)?;
        let (lo, hi) = get_u(a)?;
        return Some((lo & mask(aw), hi & mask(aw)));
    }
    if Operation::is_op::<TruncOp>(op, ctx) && ops == 1 {
        let (lo, hi) = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        return if hi <= m { Some((lo, hi)) } else { Some((0, m)) };
    }
    if Operation::is_op::<AddOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        let hi = a.1.checked_add(b.1)?;
        return if hi <= m {
            Some((a.0 + b.0, hi))
        } else {
            Some((0, m))
        };
    }
    if Operation::is_op::<SubOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        return if a.0 >= b.1 {
            Some((a.0 - b.1, a.1 - b.0))
        } else {
            Some((0, m))
        };
    }
    if Operation::is_op::<AndOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        return Some((0, a.1.min(b.1) & m));
    }
    if Operation::is_op::<LShrOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        if b.0 == b.1 {
            let sh = b.0;
            return if sh >= rw as u128 {
                Some((0, 0))
            } else {
                Some((a.0 >> sh, a.1 >> sh))
            };
        }
        return Some((0, a.1));
    }
    if Operation::is_op::<UDivOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        if b.0 > 0 {
            return Some((a.0 / b.1, a.1 / b.0));
        }
        return Some((0, m));
    }
    if Operation::is_op::<URemOp>(op, ctx) && ops == 2 {
        let a = get_u(op.deref(ctx).get_operand(ctx, 0))?;
        let b = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        if b.0 > 0 {
            return Some((0, a.1.min(b.1 - 1)));
        }
        return Some((0, m));
    }
    if Operation::is_op::<SelectOp>(op, ctx) && ops == 3 {
        let tv = get_u(op.deref(ctx).get_operand(ctx, 1))?;
        let fv = get_u(op.deref(ctx).get_operand(ctx, 2))?;
        return Some(urange_join(tv, fv));
    }
    if Operation::is_op::<ICmpOp>(op, ctx) && rw == 1 {
        return Some((0, 1));
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Lat {
    Top,
    /// Known integer constant, masked to the value's bit width.
    Const(u128),
    /// Known non-zero integer value (e.g. from `ptrtoint(NonNull)`).
    NonZero,
    /// Known null pointer.
    Null,
    /// Known non-null pointer.
    NonNull,
    /// Aggregate with known field lattices keyed by sorted index path.
    /// Absent paths are conservatively `Overdef`.
    Agg(Vec<(Vec<u32>, Lat)>),
    Overdef,
}

impl Lat {
    fn is_overdef(&self) -> bool {
        matches!(self, Lat::Overdef)
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Lat::Const(b) => Some((b & 1) != 0),
            Lat::NonZero => Some(true),
            _ => None,
        }
    }
}

fn width_of(ctx: &Context, ty: TypeHandle) -> Option<u32> {
    match classify(ctx, ty) {
        TyK::Int(w) if (1..=128).contains(&w) => Some(w),
        _ => None,
    }
}

fn val_width(ctx: &Context, v: Value) -> Option<u32> {
    width_of(ctx, v.get_type(ctx))
}

fn is_ptr(ctx: &Context, v: Value) -> bool {
    v.get_type(ctx).deref(ctx).is::<PointerType>()
}

fn mask(w: u32) -> u128 {
    if w >= 128 {
        u128::MAX
    } else {
        (1u128 << w) - 1
    }
}

fn sext(b: u128, w: u32) -> i128 {
    let b = b & mask(w);
    if w >= 128 {
        b as i128
    } else {
        ((b << (128 - w)) as i128) >> (128 - w)
    }
}

fn paths_overlap(a: &[u32], b: &[u32]) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn agg_insert(mut fields: Vec<(Vec<u32>, Lat)>, path: Vec<u32>, v: Lat) -> Lat {
    fields.retain(|(p, _)| !paths_overlap(p, &path));
    if v.is_overdef() {
        return if fields.is_empty() {
            Lat::Overdef
        } else {
            Lat::Agg(fields)
        };
    }
    if fields.len() >= MAX_AGG_FIELDS {
        return if fields.is_empty() {
            Lat::Overdef
        } else {
            Lat::Agg(fields)
        };
    }
    match fields.binary_search_by(|(p, _)| p.cmp(&path)) {
        Ok(i) => fields[i].1 = v,
        Err(i) => fields.insert(i, (path, v)),
    }
    Lat::Agg(fields)
}

fn agg_get(fields: &[(Vec<u32>, Lat)], path: &[u32]) -> Lat {
    for (p, v) in fields {
        if p.as_slice() == path {
            return v.clone();
        }
        if paths_overlap(p, path) {
            return Lat::Overdef;
        }
    }
    Lat::Overdef
}

fn meet(a: &Lat, b: &Lat) -> Lat {
    if a == b {
        return a.clone();
    }
    match (a, b) {
        (Lat::Top, x) | (x, Lat::Top) => x.clone(),
        (Lat::Overdef, _) | (_, Lat::Overdef) => Lat::Overdef,
        (Lat::Const(k), Lat::NonZero) | (Lat::NonZero, Lat::Const(k)) => {
            if *k != 0 {
                Lat::NonZero
            } else {
                Lat::Overdef
            }
        }
        (Lat::Agg(fa), Lat::Agg(fb)) => {
            let mut out = Vec::new();
            let (mut i, mut j) = (0usize, 0usize);
            while i < fa.len() && j < fb.len() {
                match fa[i].0.cmp(&fb[j].0) {
                    std::cmp::Ordering::Less => i += 1,
                    std::cmp::Ordering::Greater => j += 1,
                    std::cmp::Ordering::Equal => {
                        let m = meet(&fa[i].1, &fb[j].1);
                        if !m.is_overdef() {
                            out.push((fa[i].0.clone(), m));
                        }
                        i += 1;
                        j += 1;
                    }
                }
            }
            if out.is_empty() {
                Lat::Overdef
            } else {
                Lat::Agg(out)
            }
        }
        _ => Lat::Overdef,
    }
}

fn is_overflow_intrinsic(name: &str) -> bool {
    matches!(
        name,
        "llvm.uadd.with.overflow"
            | "llvm.sadd.with.overflow"
            | "llvm.usub.with.overflow"
            | "llvm.ssub.with.overflow"
            | "llvm.umul.with.overflow"
            | "llvm.smul.with.overflow"
    )
}

fn eval_overflow(name: &str, w: u32, x: u128, y: u128) -> (u128, bool) {
    let m = mask(w);
    let (ux, uy) = (x & m, y & m);
    let (sx, sy) = (sext(ux, w), sext(uy, w));
    let (res, ov) = match name {
        "llvm.uadd.with.overflow" => {
            let r = ux.wrapping_add(uy) & m;
            (r, r < ux)
        }
        "llvm.usub.with.overflow" => {
            let r = ux.wrapping_sub(uy) & m;
            (r, ux < uy)
        }
        "llvm.umul.with.overflow" => {
            let r = ux.wrapping_mul(uy) & m;
            let ov = ux != 0 && uy != 0 && {
                let (full, full_ov) = ux.overflowing_mul(uy);
                full_ov || full > m
            };
            (r, ov)
        }
        "llvm.sadd.with.overflow" => {
            let (full, full_ov) = sx.overflowing_add(sy);
            let r = (full as u128) & m;
            let ov = full_ov || sext(r, w) != full;
            (r, ov)
        }
        "llvm.ssub.with.overflow" => {
            let (full, full_ov) = sx.overflowing_sub(sy);
            let r = (full as u128) & m;
            let ov = full_ov || sext(r, w) != full;
            (r, ov)
        }
        "llvm.smul.with.overflow" => {
            let (full, full_ov) = sx.overflowing_mul(sy);
            let r = (full as u128) & m;
            let ov = full_ov || sext(r, w) != full;
            (r, ov)
        }
        _ => unreachable!(),
    };
    (res, ov)
}

fn eval_icmp(pred: ICmpPredicateAttr, w: u32, x: u128, y: u128) -> bool {
    let (ux, uy) = (x & mask(w), y & mask(w));
    let (sx, sy) = (sext(ux, w), sext(uy, w));
    match pred {
        ICmpPredicateAttr::EQ => ux == uy,
        ICmpPredicateAttr::NE => ux != uy,
        ICmpPredicateAttr::ULT => ux < uy,
        ICmpPredicateAttr::ULE => ux <= uy,
        ICmpPredicateAttr::UGT => ux > uy,
        ICmpPredicateAttr::UGE => ux >= uy,
        ICmpPredicateAttr::SLT => sx < sy,
        ICmpPredicateAttr::SLE => sx <= sy,
        ICmpPredicateAttr::SGT => sx > sy,
        ICmpPredicateAttr::SGE => sx >= sy,
    }
}

fn is_pure_thread_op(ctx: &Context, st: &State, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    let pure_ids = PureOps::new();
    if pure_ids.is_pure(&id)
        || id == ConstantOp::get_opid_static()
        || id == ZeroOp::get_opid_static()
        || id == UndefOp::get_opid_static()
    {
        return true;
    }
    if Operation::is_op::<CallIntrinsicOp>(op, ctx)
        && let Some(name) = intrinsic(st, op)
    {
        return is_overflow_intrinsic(name);
    }
    false
}

struct PureOps {
    ids: [OpId; 20],
}

impl PureOps {
    fn new() -> Self {
        Self {
            ids: [
                AddOp::get_opid_static(),
                SubOp::get_opid_static(),
                MulOp::get_opid_static(),
                AndOp::get_opid_static(),
                OrOp::get_opid_static(),
                XorOp::get_opid_static(),
                ShlOp::get_opid_static(),
                LShrOp::get_opid_static(),
                AShrOp::get_opid_static(),
                ZExtOp::get_opid_static(),
                SExtOp::get_opid_static(),
                TruncOp::get_opid_static(),
                FreezeOp::get_opid_static(),
                BitcastOp::get_opid_static(),
                PtrToIntOp::get_opid_static(),
                IntToPtrOp::get_opid_static(),
                ICmpOp::get_opid_static(),
                SelectOp::get_opid_static(),
                InsertValueOp::get_opid_static(),
                ExtractValueOp::get_opid_static(),
            ],
        }
    }

    fn is_pure(&self, id: &OpId) -> bool {
        self.ids.contains(id)
    }
}

fn const_lat(ctx: &Context, st: &State, v: Value) -> Option<Lat> {
    let cv = st.consts.get(v)?;
    match cv {
        ConstVal::Bits(b) => {
            if let Some(w) = val_width(ctx, v) {
                Some(Lat::Const(b & mask(w)))
            } else if is_ptr(ctx, v) {
                if *b == 0 {
                    Some(Lat::Null)
                } else {
                    Some(Lat::NonNull)
                }
            } else {
                None
            }
        }
        ConstVal::Zero => {
            if val_width(ctx, v).is_some() {
                Some(Lat::Const(0))
            } else if is_ptr(ctx, v) {
                Some(Lat::Null)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Evaluate a pure op given an arbitrary value-lookup closure.
fn eval_op(
    ctx: &Context,
    st: &State,
    op: Ptr<Operation>,
    ptr_bits: u32,
    get: &dyn Fn(Value) -> Lat,
) -> Lat {
    if op.deref(ctx).get_num_results() != 1 {
        return Lat::Overdef;
    }
    let r = op.deref(ctx).get_result(ctx, 0);
    let rty = r.get_type(ctx);
    let rw = width_of(ctx, rty);
    let ops = op.deref(ctx).get_num_operands();

    if Operation::is_op::<UndefOp>(op, ctx) {
        return Lat::Overdef;
    }
    if let Some(cl) = const_lat(ctx, st, r) {
        return cl;
    }

    if let Some(name) = Operation::is_op::<CallIntrinsicOp>(op, ctx)
        .then(|| intrinsic(st, op))
        .flatten()
        && is_overflow_intrinsic(name)
        && ops == 2
    {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let b = op.deref(ctx).get_operand(ctx, 1);
        let Some(w) = val_width(ctx, a) else {
            return Lat::Overdef;
        };
        let (la, lb) = (get(a), get(b));
        return match (la, lb) {
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            (Lat::Const(x), Lat::Const(y)) => {
                let (res, ov) = eval_overflow(name, w, x, y);
                Lat::Agg(vec![
                    (vec![0], Lat::Const(res)),
                    (vec![1], Lat::Const(u128::from(ov))),
                ])
            }
            _ => Lat::Overdef,
        };
    }

    if Operation::is_op::<AddOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) => Lat::Const(x.wrapping_add(y) & mask(w)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<SubOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let b = op.deref(ctx).get_operand(ctx, 1);
        if w <= ptr_bits
            && let (Some(ad), Some(bd)) = (a.defining_op(), b.defining_op())
            && Operation::is_op::<PtrToIntOp>(ad, ctx)
            && Operation::is_op::<PtrToIntOp>(bd, ctx)
            && ad.deref(ctx).get_num_operands() == 1
            && bd.deref(ctx).get_num_operands() == 1
        {
            let pa = ad.deref(ctx).get_operand(ctx, 0);
            let pb = bd.deref(ctx).get_operand(ctx, 0);
            if let Some(off) = rel_const_off(ctx, st, pa, pb) {
                return Lat::Const((off as i128 as u128) & mask(w));
            }
            if let Some(off) = rel_const_off(ctx, st, pb, pa) {
                return Lat::Const((-(off as i128) as u128) & mask(w));
            }
        }
        return match (get(a), get(b)) {
            (Lat::Const(x), Lat::Const(y)) => Lat::Const(x.wrapping_sub(y) & mask(w)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<UDivOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let m = mask(w);
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) if (y & m) != 0 => Lat::Const((x & m) / (y & m)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<URemOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let m = mask(w);
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) if (y & m) != 0 => Lat::Const((x & m) % (y & m)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<SDivOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let m = mask(w);
        let smin = 1u128 << (w - 1);
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) if (y & m) != 0 => {
                let (ux, uy) = (x & m, y & m);
                if ux == smin && uy == m {
                    Lat::Overdef
                } else {
                    Lat::Const((sext(ux, w) / sext(uy, w)) as u128 & m)
                }
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<SRemOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let m = mask(w);
        let smin = 1u128 << (w - 1);
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) if (y & m) != 0 => {
                let (ux, uy) = (x & m, y & m);
                if ux == smin && uy == m {
                    Lat::Overdef
                } else {
                    Lat::Const((sext(ux, w) % sext(uy, w)) as u128 & m)
                }
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<MulOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let la = get(op.deref(ctx).get_operand(ctx, 0));
        let lb = get(op.deref(ctx).get_operand(ctx, 1));
        return match (la, lb) {
            (Lat::Const(0), _) | (_, Lat::Const(0)) => Lat::Const(0),
            (Lat::Const(x), Lat::Const(y)) => Lat::Const(x.wrapping_mul(y) & mask(w)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<AndOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let la = get(op.deref(ctx).get_operand(ctx, 0));
        let lb = get(op.deref(ctx).get_operand(ctx, 1));
        return match (la, lb) {
            (Lat::Const(0), _) | (_, Lat::Const(0)) => Lat::Const(0),
            (Lat::Const(x), Lat::Const(y)) => Lat::Const((x & y) & mask(w)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<OrOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        let m = mask(w);
        let la = get(op.deref(ctx).get_operand(ctx, 0));
        let lb = get(op.deref(ctx).get_operand(ctx, 1));
        return match (la, lb) {
            (Lat::Const(x), _) if (x & m) == m => Lat::Const(m),
            (_, Lat::Const(y)) if (y & m) == m => Lat::Const(m),
            (Lat::Const(x), Lat::Const(y)) => Lat::Const((x | y) & m),
            (Lat::NonZero, _) | (_, Lat::NonZero) => Lat::NonZero,
            (Lat::Const(x), Lat::Overdef) | (Lat::Overdef, Lat::Const(x)) if (x & m) != 0 => {
                Lat::NonZero
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<XorOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) => Lat::Const((x ^ y) & mask(w)),
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<ShlOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) => {
                if y >= w as u128 {
                    Lat::Const(0)
                } else {
                    Lat::Const((x << y) & mask(w))
                }
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<LShrOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) => {
                if y >= w as u128 {
                    Lat::Const(0)
                } else {
                    Lat::Const((x & mask(w)) >> y)
                }
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<AShrOp>(op, ctx) && ops == 2 && let Some(w) = rw {
        return match (get(op.deref(ctx).get_operand(ctx, 0)), get(op.deref(ctx).get_operand(ctx, 1))) {
            (Lat::Const(x), Lat::Const(y)) => {
                let sh = y.min(127) as u32;
                let s = sext(x, w);
                if sh >= w {
                    Lat::Const(if s < 0 { mask(w) } else { 0 })
                } else {
                    Lat::Const(((s >> sh) as u128) & mask(w))
                }
            }
            (Lat::Top, _) | (_, Lat::Top) => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<ZExtOp>(op, ctx) && ops == 1 && let Some(w) = rw {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let Some(aw) = val_width(ctx, a) else {
            return Lat::Overdef;
        };
        return match get(a) {
            Lat::Const(x) => Lat::Const((x & mask(aw)) & mask(w)),
            Lat::NonZero => Lat::NonZero,
            Lat::Top => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<SExtOp>(op, ctx) && ops == 1 && let Some(w) = rw {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let Some(aw) = val_width(ctx, a) else {
            return Lat::Overdef;
        };
        return match get(a) {
            Lat::Const(x) => Lat::Const((sext(x, aw) as u128) & mask(w)),
            Lat::NonZero => Lat::NonZero,
            Lat::Top => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<TruncOp>(op, ctx) && ops == 1 && let Some(w) = rw {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let Some(aw) = val_width(ctx, a) else {
            return Lat::Overdef;
        };
        return match get(a) {
            Lat::Const(x) => Lat::Const((x & mask(aw)) & mask(w)),
            Lat::Top => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<FreezeOp>(op, ctx) && ops == 1 {
        let a = op.deref(ctx).get_operand(ctx, 0);
        return get(a);
    }
    if Operation::is_op::<PtrToIntOp>(op, ctx) && ops == 1 && let Some(w) = rw {
        let p = op.deref(ctx).get_operand(ctx, 0);
        return match get(p) {
            Lat::Null => Lat::Const(0),
            // Only preserve non-zero when no high bits are truncated.
            Lat::NonNull if w >= ptr_bits => Lat::NonZero,
            Lat::Top => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<IntToPtrOp>(op, ctx) && ops == 1 && is_ptr(ctx, r) {
        let a = op.deref(ctx).get_operand(ctx, 0);
        let Some(aw) = val_width(ctx, a) else {
            return Lat::Overdef;
        };
        return match get(a) {
            Lat::Const(x) => {
                if ((x & mask(aw)) & mask(ptr_bits)) == 0 {
                    Lat::Null
                } else {
                    Lat::NonNull
                }
            }
            Lat::NonZero if aw <= ptr_bits => Lat::NonNull,
            Lat::Top => Lat::Top,
            _ => Lat::Overdef,
        };
    }
    if Operation::is_op::<BitcastOp>(op, ctx) && ops == 1 && is_ptr(ctx, r) {
        let a = op.deref(ctx).get_operand(ctx, 0);
        if is_ptr(ctx, a) {
            return get(a);
        }
    }
    if let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx)
        && ops == 2
        && rw == Some(1)
    {
        let pred = ic.predicate(ctx);
        let a = op.deref(ctx).get_operand(ctx, 0);
        let b = op.deref(ctx).get_operand(ctx, 1);
        let (la, lb) = (get(a), get(b));
        if matches!(la, Lat::Top) || matches!(lb, Lat::Top) {
            return Lat::Top;
        }
        if let Some(aw) = val_width(ctx, a) {
            return match (la, lb) {
                (Lat::Const(x), Lat::Const(y)) => Lat::Const(u128::from(eval_icmp(pred, aw, x, y))),
                (Lat::NonZero, Lat::Const(0)) | (Lat::Const(0), Lat::NonZero) => match pred {
                    ICmpPredicateAttr::EQ => Lat::Const(0),
                    ICmpPredicateAttr::NE => Lat::Const(1),
                    _ => Lat::Overdef,
                },
                _ => Lat::Overdef,
            };
        }
        if is_ptr(ctx, a) {
            return match (la, lb) {
                (Lat::Null, Lat::Null) => match pred {
                    ICmpPredicateAttr::EQ | ICmpPredicateAttr::ULE | ICmpPredicateAttr::UGE
                    | ICmpPredicateAttr::SLE | ICmpPredicateAttr::SGE => Lat::Const(1),
                    _ => Lat::Const(0),
                },
                (Lat::NonNull, Lat::Null) | (Lat::Null, Lat::NonNull) => match pred {
                    ICmpPredicateAttr::EQ => Lat::Const(0),
                    ICmpPredicateAttr::NE => Lat::Const(1),
                    _ => Lat::Overdef,
                },
                _ => Lat::Overdef,
            };
        }
        return Lat::Overdef;
    }
    if Operation::is_op::<SelectOp>(op, ctx) && ops == 3 {
        let c = get(op.deref(ctx).get_operand(ctx, 0));
        let tv = get(op.deref(ctx).get_operand(ctx, 1));
        let fv = get(op.deref(ctx).get_operand(ctx, 2));
        return match c.as_bool() {
            Some(true) => tv,
            Some(false) => fv,
            None if matches!(c, Lat::Top) => Lat::Top,
            None => meet(&tv, &fv),
        };
    }
    if let Some(ins) = Operation::get_op::<InsertValueOp>(op, ctx) && ops == 2 {
        let base = get(op.deref(ctx).get_operand(ctx, 0));
        let val = get(op.deref(ctx).get_operand(ctx, 1));
        let path: Vec<u32> = ins.indices(ctx).into_iter().collect();
        let fields = match base {
            Lat::Agg(fs) => fs,
            _ => Vec::new(),
        };
        return agg_insert(fields, path, val);
    }
    if let Some(ex) = Operation::get_op::<ExtractValueOp>(op, ctx) && ops == 1 {
        let agg = op.deref(ctx).get_operand(ctx, 0);
        if matches!(st.consts.get(agg), Some(ConstVal::Zero)) {
            if rw.is_some() {
                return Lat::Const(0);
            }
            if is_ptr(ctx, r) {
                return Lat::Null;
            }
            return Lat::Overdef;
        }
        let path: Vec<u32> = ex.indices(ctx).into_iter().collect();
        return match get(agg) {
            Lat::Top => Lat::Top,
            Lat::Agg(fs) => agg_get(&fs, &path),
            _ => Lat::Overdef,
        };
    }
    Lat::Overdef
}

struct FnCfg {
    blocks: Vec<Ptr<BasicBlock>>,
    blk_idx: FxHashMap<Ptr<BasicBlock>, usize>,
    dom: Dom,
    blk_ops: Vec<Vec<Ptr<Operation>>>,
    op_blk: FxHashMap<Ptr<Operation>, usize>,
    preds: Vec<Vec<usize>>,
    invoke_targets: FxHashSet<usize>,
    /// Values refined by a unique-predecessor `CondBrOp` edge entering block `bi`.
    edge_facts: Vec<FxHashMap<Value, Lat>>,
    /// Symbolic unsigned/equality `ICmpOp` constraints `(pred, lhs, rhs, is_true_arm)`
    /// holding at block `bi` (from dominating sole-predecessor `CondBrOp` edges).
    edge_cmps: Vec<Vec<(ICmpPredicateAttr, Value, Value, bool)>>,
    /// Maps a value appearing in `edge_cmps` to blocks whose `edge_cmps` mention it.
    edge_cmp_users: FxHashMap<Value, Vec<usize>>,
    /// Block params proven identically equal to sibling params on the same block
    /// (same initial value(s) on all non-self edges and same `+k` on all self edges).
    lockstep: FxHashMap<Value, Vec<Value>>,
    /// Block index -> incoming non-invoke edges `(pred_bi, term, succ_slot)`.
    term_preds: Vec<Vec<(usize, Ptr<Operation>, usize)>>,
}

impl FnCfg {
    fn build(ctx: &Context, st: &State, f: Ptr<Operation>) -> Option<Self> {
        let dom = Dom::new(ctx, st, f)?;
        let bs = blocks(ctx, f);
        let n = bs.len();
        if n == 0 {
            return None;
        }
        let mut blk_idx = FxHashMap::default();
        for (i, &b) in bs.iter().enumerate() {
            blk_idx.insert(b, i);
        }
        let mut blk_ops = vec![Vec::new(); n];
        let mut op_blk = FxHashMap::default();
        let mut preds = vec![Vec::new(); n];
        let mut invoke_targets = FxHashSet::default();
        let mut term_preds = vec![Vec::new(); n];
        for (bi, &b) in bs.iter().enumerate() {
            ops_into(ctx, b, &mut blk_ops[bi]);
            for &op in &blk_ops[bi] {
                op_blk.insert(op, bi);
                if let Some(&(lpad, _)) = st.invokes.get(op)
                    && let Some(&li) = blk_idx.get(&lpad)
                {
                    invoke_targets.insert(li);
                    preds[li].push(bi);
                }
            }
            if let Some(term) = b.deref(ctx).get_tail() {
                for (slot, s) in term.deref(ctx).successors(ctx).enumerate() {
                    if let Some(&si) = blk_idx.get(&s) {
                        preds[si].push(bi);
                        term_preds[si].push((bi, term, slot));
                    }
                }
            }
        }
        for p in &mut preds {
            p.sort_unstable();
            p.dedup();
        }
        Some(Self {
            blocks: bs,
            blk_idx,
            dom,
            blk_ops,
            op_blk,
            preds,
            invoke_targets,
            edge_facts: vec![FxHashMap::default(); n],
            edge_cmps: vec![Vec::new(); n],
            edge_cmp_users: FxHashMap::default(),
            lockstep: FxHashMap::default(),
            term_preds,
        })
    }

    fn populate_lockstep(&mut self, ctx: &Context, st: &State) {
        for (hi, &hb) in self.blocks.iter().enumerate() {
            if hi == 0 || self.invoke_targets.contains(&hi) || self.preds[hi].len() < 2 {
                continue;
            }
            let params: Vec<Value> = hb.deref(ctx).arguments(ctx).collect();
            if params.len() < 2 || params.len() > 64 {
                continue;
            }
            // Collect incoming argument vectors from every terminator targeting `hb`.
            let mut edge_args: Vec<(usize, Vec<Value>)> = Vec::new();
            let mut ok = true;
            for &(pi, term, slot) in &self.term_preds[hi] {
                let args = if Operation::is_op::<BrOp>(term, ctx) && slot == 0 {
                    term.deref(ctx).operands(ctx).collect::<Vec<_>>()
                } else if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
                    if slot == 0 {
                        cb.get_true_dest_operands(ctx)
                    } else if slot == 1 {
                        cb.get_false_dest_operands(ctx)
                    } else {
                        ok = false;
                        break;
                    }
                } else {
                    ok = false;
                    break;
                };
                if args.len() != params.len() {
                    ok = false;
                    break;
                }
                edge_args.push((pi, args));
            }
            if !ok || edge_args.is_empty() {
                continue;
            }
            // Ensure every pred in `self.preds[hi]` is accounted for in `edge_args`.
            let mut seen_preds: FxHashSet<usize> = FxHashSet::default();
            for &(pi, _) in &edge_args {
                seen_preds.insert(pi);
            }
            if seen_preds.len() != self.preds[hi].len() {
                continue;
            }
            for i in 0..params.len() {
                let pi = params[i];
                let Some(wi) = val_width(ctx, pi) else {
                    continue;
                };
                for j in (i + 1)..params.len() {
                    let pj = params[j];
                    if val_width(ctx, pj) != Some(wi) {
                        continue;
                    }
                    let mut same_ind = true;
                    for (_, args) in &edge_args {
                        let (ai, aj) = (args[i], args[j]);
                        if ai == aj {
                            continue;
                        }
                        if let (Some(Lat::Const(ci)), Some(Lat::Const(cj))) =
                            (const_lat(ctx, st, ai), const_lat(ctx, st, aj))
                            && (ci & mask(wi)) == (cj & mask(wi))
                        {
                            continue;
                        }
                        if let (Some((bi, ki)), Some((bj, kj))) =
                            (match_add_const(ctx, st, ai, wi), match_add_const(ctx, st, aj, wi))
                            && bi == pi
                            && bj == pj
                            && ki == kj
                        {
                            continue;
                        }
                        same_ind = false;
                        break;
                    }
                    if same_ind {
                        self.lockstep.entry(pi).or_default().push(pj);
                        self.lockstep.entry(pj).or_default().push(pi);
                    }
                }
            }
        }
    }

    /// True if `v` is strictly invariant relative to block `h` (a constant, an
    /// entry-block parameter, or defined in a block that strictly dominates `h`).
    fn invariant_before(&self, ctx: &Context, st: &State, h: Ptr<BasicBlock>, v: Value) -> bool {
        if const_lat(ctx, st, v).is_some() {
            return true;
        }
        if let Some(def_op) = v.defining_op() {
            if let Some(&bi) = self.op_blk.get(&def_op) {
                let db = self.blocks[bi];
                return db != h && self.dom.dominates(db, h);
            }
            return true;
        }
        if self.blocks[0].deref(ctx).arguments(ctx).any(|a| a == v) {
            return true;
        }
        for (bi, &b) in self.blocks.iter().enumerate() {
            if b != h && self.dom.dominates(b, h) && b.deref(ctx).arguments(ctx).any(|a| a == v) {
                let _ = bi;
                return true;
            }
        }
        false
    }

    fn populate_edge_facts(&mut self, ctx: &Context, st: &State) {
        let mut nfacts = 0usize;
        for (bi, &b) in self.blocks.iter().enumerate() {
            if !self.dom.contains(b) {
                continue;
            }
            let Some(term) = b.deref(ctx).get_tail() else {
                continue;
            };
            let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) else {
                continue;
            };
            let cond = term.deref(ctx).get_operand(ctx, 0);
            let Some(cond_op) = cond.defining_op() else {
                continue;
            };
            let Some(ic) = Operation::get_op::<ICmpOp>(cond_op, ctx) else {
                continue;
            };
            let pred = ic.predicate(ctx);
            let a = cond_op.deref(ctx).get_operand(ctx, 0);
            let c = cond_op.deref(ctx).get_operand(ctx, 1);
            // Record symbolic unsigned/equality edge constraints for `urange_at`.
            if matches!(
                pred,
                ICmpPredicateAttr::EQ
                    | ICmpPredicateAttr::NE
                    | ICmpPredicateAttr::ULT
                    | ICmpPredicateAttr::ULE
                    | ICmpPredicateAttr::UGT
                    | ICmpPredicateAttr::UGE
            ) && val_width(ctx, a).is_some()
                && val_width(ctx, c) == val_width(ctx, a)
            {
                let t_dst = term.deref(ctx).get_successor(ctx, 0);
                let f_dst = term.deref(ctx).get_successor(ctx, 1);
                if t_dst != f_dst {
                    for (dst, is_true) in [(t_dst, true), (f_dst, false)] {
                        let Some(&di) = self.blk_idx.get(&dst) else {
                            continue;
                        };
                        if self.preds[di].len() != 1
                            || self.preds[di][0] != bi
                            || self.invoke_targets.contains(&di)
                        {
                            continue;
                        }
                        if self.edge_cmps[di].len() < 16 {
                            self.edge_cmps[di].push((pred.clone(), a, c, is_true));
                            self.edge_cmp_users.entry(a).or_default().push(di);
                            self.edge_cmp_users.entry(c).or_default().push(di);
                        }
                    }
                }
            }
            if !matches!(pred, ICmpPredicateAttr::EQ | ICmpPredicateAttr::NE) {
                continue;
            }
            let mut refined: Vec<(Value, Lat, Lat)> = Vec::new();
            for (var, kv) in [(a, c), (c, a)] {
                let Some(kl) = const_lat(ctx, st, kv) else {
                    continue;
                };
                match kl {
                    Lat::Null => {
                        let (t_f, f_f) = if pred == ICmpPredicateAttr::EQ {
                            (Lat::Null, Lat::NonNull)
                        } else {
                            (Lat::NonNull, Lat::Null)
                        };
                        refined.push((var, t_f, f_f));
                        break;
                    }
                    Lat::Const(k) => {
                        let (t_f, f_f) = if pred == ICmpPredicateAttr::EQ {
                            (
                                Lat::Const(k),
                                if k == 0 { Lat::NonZero } else { Lat::Overdef },
                            )
                        } else {
                            (
                                if k == 0 { Lat::NonZero } else { Lat::Overdef },
                                Lat::Const(k),
                            )
                        };
                        refined.push((var, t_f, f_f));
                        // Also unwrap non-truncating `ptrtoint(p) == 0` / `!= 0`.
                        if k == 0
                            && let Some(pd) = var.defining_op()
                            && Operation::is_op::<PtrToIntOp>(pd, ctx)
                            && val_width(ctx, var).is_some_and(|w| w >= st.target.ptr_bits)
                        {
                            let p = pd.deref(ctx).get_operand(ctx, 0);
                            if is_ptr(ctx, p) {
                                let (pt, pf) = if pred == ICmpPredicateAttr::EQ {
                                    (Lat::Null, Lat::NonNull)
                                } else {
                                    (Lat::NonNull, Lat::Null)
                                };
                                refined.push((p, pt, pf));
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
            if refined.is_empty() {
                continue;
            }
            let _ = cb;
            let t_dst = term.deref(ctx).get_successor(ctx, 0);
            let f_dst = term.deref(ctx).get_successor(ctx, 1);
            if t_dst == f_dst {
                continue;
            }
            for (var, t_fact, f_fact) in refined {
                for (dst, fact) in [(t_dst, t_fact), (f_dst, f_fact)] {
                    if fact.is_overdef() {
                        continue;
                    }
                    let Some(&di) = self.blk_idx.get(&dst) else {
                        continue;
                    };
                    // Only apply when `b` is the sole predecessor of `dst` (so `b -> dst`
                    // strictly dominates `dst` and every use in `dst`).
                    if self.preds[di].len() != 1 || self.preds[di][0] != bi {
                        continue;
                    }
                    if self.invoke_targets.contains(&di) {
                        continue;
                    }
                    let prev = self.edge_facts[di].get(&var).cloned().unwrap_or(Lat::Top);
                    self.edge_facts[di].insert(var, meet(&prev, &fact));
                    nfacts += 1;
                    // Propagate to uses strictly dominated by `dst`
                    // (bounded so giant functions stay strictly linear).
                    if nfacts < 2048 && var.uses_iter(ctx).count() <= MAX_EDGE_FACT_USES {
                        let targets: Vec<usize> = var
                            .uses_iter(ctx)
                            .filter_map(|u| self.op_blk.get(&u.user_op()).copied())
                            .collect();
                        for ti in targets {
                            if ti == di || self.invoke_targets.contains(&ti) {
                                continue;
                            }
                            if self.dom.dominates(dst, self.blocks[ti]) {
                                let prev =
                                    self.edge_facts[ti].get(&var).cloned().unwrap_or(Lat::Top);
                                self.edge_facts[ti].insert(var, meet(&prev, &fact));
                            }
                        }
                    }
                }
            }
        }
    }
}

struct SccpState {
    vals: FxHashMap<Value, Lat>,
    /// Sound unsigned interval over-approximations for integer values.
    uranges: FxHashMap<Value, URange>,
    /// Number of times a block param's `urange` widened (caps iterations -> full).
    urange_changes: FxHashMap<Value, u8>,
    exec_blks: Vec<bool>,
    exec_edges: FxHashSet<(usize, usize)>,
    blk_work: VecDeque<usize>,
    ssa_work: VecDeque<Value>,
    in_ssa_work: FxHashSet<Value>,
    /// Per-block outgoing exact-alloca store facts `(alloca_val, off) -> (ty, lat)`
    /// for blocks whose stores are unambiguous.
    mem_out: Vec<FxHashMap<(Value, u64), (TypeHandle, Lat)>>,
    /// Per-block outgoing exact-alloca slots known to hold a pointer derived
    /// from `__rust_alloc` / `__rust_alloc_zeroed` (strictly disjoint from all
    /// stack allocas).
    alloc_slot_out: Vec<FxHashMap<(Value, u64), Value>>,
    /// Whether `mem_out[bi]` / `alloc_slot_out[bi]` has been computed at least once.
    mem_computed: Vec<bool>,
    /// Number of memory re-seeds performed on block `bi`.
    mem_reseeds: Vec<u8>,
    /// Values proven directly derived from `__rust_alloc` / `__rust_alloc_zeroed`
    /// (never revoked during the fixpoint).
    fresh_direct: FxHashSet<Value>,
    /// Values proven to be derived from `__rust_alloc` / `__rust_alloc_zeroed`
    /// (populated from `fresh_direct` plus post-fixpoint converged `alloc_slot_out`).
    fresh_alloc: FxHashSet<Value>,
    /// Aggregate field paths holding a `fresh_alloc` pointer.
    fresh_alloc_agg: FxHashMap<Value, Vec<Vec<u32>>>,
}

impl SccpState {
    fn new(nblks: usize) -> Self {
        Self {
            vals: FxHashMap::default(),
            uranges: FxHashMap::default(),
            urange_changes: FxHashMap::default(),
            exec_blks: vec![false; nblks],
            exec_edges: FxHashSet::default(),
            blk_work: VecDeque::new(),
            ssa_work: VecDeque::new(),
            in_ssa_work: FxHashSet::default(),
            mem_out: vec![FxHashMap::default(); nblks],
            alloc_slot_out: vec![FxHashMap::default(); nblks],
            mem_computed: vec![false; nblks],
            mem_reseeds: vec![0; nblks],
            fresh_direct: FxHashSet::default(),
            fresh_alloc: FxHashSet::default(),
            fresh_alloc_agg: FxHashMap::default(),
        }
    }

    fn get_urange(&self, ctx: &Context, st: &State, v: Value) -> Option<URange> {
        let w = val_width(ctx, v)?;
        if let Some(Lat::Const(k)) = self.vals.get(&v) {
            let kk = *k & mask(w);
            return Some((kk, kk));
        }
        if let Some(Lat::Const(k)) = const_lat(ctx, st, v) {
            let kk = k & mask(w);
            return Some((kk, kk));
        }
        if let Some(&r) = self.uranges.get(&v) {
            return Some(r);
        }
        if let Some(Lat::NonZero) = self.vals.get(&v) {
            return Some((1, mask(w)));
        }
        if matches!(self.vals.get(&v), Some(Lat::Overdef)) {
            return Some((0, mask(w)));
        }
        None
    }

    /// Interval of `v` refined by `edge_cmps` on `bi` and its dominators
    /// (plus lockstep sibling parameters).
    fn urange_at(&self, ctx: &Context, st: &State, cfg: &FnCfg, bi: usize, v: Value) -> Option<URange> {
        let w = val_width(ctx, v)?;
        let full = (0u128, mask(w));
        let mut cur = self.get_urange(ctx, st, v).unwrap_or(full);
        let apply_cmps = |var: Value, cur: &mut URange| {
            let mut bcur = cfg.blocks[bi];
            for _ in 0..16 {
                let Some(&ci) = cfg.blk_idx.get(&bcur) else {
                    break;
                };
                for &(ref pred, a, c, is_true) in &cfg.edge_cmps[ci] {
                    if a != var && c != var {
                        continue;
                    }
                    let ra = self.get_urange(ctx, st, a).unwrap_or(full);
                    let rc = self.get_urange(ctx, st, c).unwrap_or(full);
                    let (na, nc) = refine_icmp_urange(pred.clone(), is_true, ra, rc);
                    if a == var
                        && let Some(r) = na
                        && let Some(m) = urange_intersect(*cur, r)
                    {
                        *cur = m;
                    }
                    if c == var
                        && let Some(r) = nc
                        && let Some(m) = urange_intersect(*cur, r)
                    {
                        *cur = m;
                    }
                }
                let Some(next) = cfg.dom.idom(bcur) else {
                    break;
                };
                if next == bcur {
                    break;
                }
                bcur = next;
            }
        };
        apply_cmps(v, &mut cur);
        if let Some(sibs) = cfg.lockstep.get(&v) {
            for &sib in sibs {
                if let Some(sr) = self.get_urange(ctx, st, sib)
                    && let Some(m) = urange_intersect(cur, sr)
                {
                    cur = m;
                }
                apply_cmps(sib, &mut cur);
            }
        }
        Some(cur)
    }

    fn set_urange(&mut self, ctx: &Context, cfg: &FnCfg, v: Value, next: URange, is_param: bool) -> bool {
        let Some(w) = val_width(ctx, v) else {
            return false;
        };
        let full = (0u128, mask(w));
        let next = (next.0 & mask(w), next.1 & mask(w));
        if next.0 > next.1 {
            return false;
        }
        let prev = self.uranges.get(&v).copied();
        let mut merged = match prev {
            Some(p) => urange_join(p, next),
            None => next,
        };
        if is_param && prev.is_some() && prev != Some(merged) && merged != full {
            let cnt = self.urange_changes.entry(v).or_insert(0);
            *cnt = cnt.saturating_add(1);
            if *cnt >= MAX_URANGE_WIDEN {
                merged = full;
            }
        }
        if prev != Some(merged) {
            self.uranges.insert(v, merged);
            if self.in_ssa_work.insert(v) {
                self.ssa_work.push_back(v);
            }
            if let Some(blks) = cfg.edge_cmp_users.get(&v) {
                for &bi in blks {
                    if self.exec_blks[bi] && !self.blk_work.contains(&bi) {
                        self.blk_work.push_back(bi);
                    }
                }
            }
            true
        } else {
            false
        }
    }

    fn get_global(&self, ctx: &Context, st: &State, cfg: &FnCfg, v: Value) -> Lat {
        if let Some(l) = self.vals.get(&v) {
            return l.clone();
        }
        if let Some(cl) = const_lat(ctx, st, v) {
            return cl;
        }
        // Only values defined inside an unexecuted block (or non-entry block
        // parameters waiting for an executable incoming edge) may be `Top`.
        // Module-level globals, `AddressOfOp`s, or any external/untracked value
        // MUST conservatively be `Overdef`, never `Top` (otherwise
        // `meet(Null, global) == Null` deletes live branches!).
        if let Some(def_op) = v.defining_op() {
            if let Some(&bi) = cfg.op_blk.get(&def_op)
                && !self.exec_blks[bi]
            {
                return Lat::Top;
            }
            return Lat::Overdef;
        }
        // Block parameter: `Top` only for non-entry blocks in this function.
        if cfg.blocks[0].deref(ctx).arguments(ctx).any(|a| a == v) {
            Lat::Overdef
        } else {
            Lat::Top
        }
    }

    fn get_at(&self, ctx: &Context, st: &State, cfg: &FnCfg, bi: usize, v: Value) -> Lat {
        let g = self.get_global(ctx, st, cfg, v);
        if let Some(ef) = cfg.edge_facts[bi].get(&v) {
            // Intersect global fact with edge-dominating refinement:
            // keep whichever is strictly more precise unless contradictory.
            match (&g, ef) {
                (Lat::Top, _) => g,
                (Lat::Overdef, f) => f.clone(),
                (Lat::NonZero, Lat::Const(k)) if *k != 0 => Lat::Const(*k),
                (Lat::Const(k), Lat::NonZero) if *k != 0 => Lat::Const(*k),
                (Lat::NonNull, Lat::NonNull) | (Lat::Null, Lat::Null) => g,
                (Lat::Const(_), Lat::Const(_)) => g,
                _ => g,
            }
        } else {
            g
        }
    }

    fn set_val(&mut self, v: Value, next: Lat) {
        let prev = self.vals.get(&v).cloned().unwrap_or(Lat::Top);
        let merged = meet(&prev, &next);
        if merged != prev {
            self.vals.insert(v, merged);
            if self.in_ssa_work.insert(v) {
                self.ssa_work.push_back(v);
            }
        }
    }

    fn mark_edge(&mut self, from: usize, to: usize) -> bool {
        if self.exec_edges.insert((from, to)) {
            if !self.exec_blks[to] {
                self.exec_blks[to] = true;
            }
            self.blk_work.push_back(to);
            true
        } else {
            false
        }
    }
}

fn solve_sccp(ctx: &Context, st: &State, cfg: &FnCfg, ptr_bits: u32) -> SccpState {
    let mut s = SccpState::new(cfg.blocks.len());
    // Entry block arguments are function parameters -> Overdef (full urange).
    for arg in cfg.blocks[0].deref(ctx).arguments(ctx) {
        s.vals.insert(arg, Lat::Overdef);
        if let Some(w) = val_width(ctx, arg) {
            s.uranges.insert(arg, (0, mask(w)));
        }
    }
    s.exec_blks[0] = true;
    s.blk_work.push_back(0);

    // Check if block param `p` of block `hi` has an inductive unsigned upper bound
    // `[init_lo, hi_bound + 1]` proven by a strictly loop-invariant `edge_cmps`
    // condition on every backedge targeting `hi`.
    let try_inductive_urange = |ctx: &Context,
                                st: &State,
                                s: &SccpState,
                                hi: usize,
                                p: Value,
                                init_r: URange|
     -> Option<URange> {
        let w = val_width(ctx, p)?;
        let m = mask(w);
        let hb = cfg.blocks[hi];
        if cfg.invoke_targets.contains(&hi) || cfg.preds[hi].len() < 2 {
            return None;
        }
        let params: Vec<Value> = hb.deref(ctx).arguments(ctx).collect();
        let pidx = params.iter().position(|&x| x == p)?;
        let mut back_hi: Option<u128> = None;
        let mut nback = 0usize;
        for &(pi, term, slot) in &cfg.term_preds[hi] {
            let pb = cfg.blocks[pi];
            if !cfg.dom.dominates(hb, pb) {
                continue;
            }
            nback += 1;
            let args = if Operation::is_op::<BrOp>(term, ctx) && slot == 0 {
                term.deref(ctx).operands(ctx).collect::<Vec<_>>()
            } else if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
                if slot == 0 {
                    cb.get_true_dest_operands(ctx)
                } else if slot == 1 {
                    cb.get_false_dest_operands(ctx)
                } else {
                    return None;
                }
            } else {
                return None;
            };
            let arg = *args.get(pidx)?;
            let (base, step) = match_add_const(ctx, st, arg, w)?;
            if base != p || step != 1 {
                return None;
            }
            // Look for an edge_cmp on `pi` proving `p <=u ub` against a strictly
            // loop-invariant value `u` (defined strictly before `hb`).
            let mut this_ub: Option<u128> = None;
            let check_var = |v: Value, this_ub: &mut Option<u128>| {
                let mut bcur = pb;
                for _ in 0..16 {
                    if bcur == hb {
                        break;
                    }
                    let Some(&ci) = cfg.blk_idx.get(&bcur) else {
                        break;
                    };
                    for &(ref pred, a, c, is_true) in &cfg.edge_cmps[ci] {
                        let (cmp_p, u_val, is_lhs) = if a == v {
                            (pred.clone(), c, true)
                        } else if c == v {
                            (pred.clone(), a, false)
                        } else {
                            continue;
                        };
                        if !cfg.invariant_before(ctx, st, hb, u_val) {
                            continue;
                        }
                        let Some(ur) = s.get_urange(ctx, st, u_val) else {
                            continue;
                        };
                        let eff = if is_true {
                            cmp_p
                        } else {
                            match cmp_p {
                                ICmpPredicateAttr::EQ => ICmpPredicateAttr::NE,
                                ICmpPredicateAttr::NE => ICmpPredicateAttr::EQ,
                                ICmpPredicateAttr::ULT => ICmpPredicateAttr::UGE,
                                ICmpPredicateAttr::ULE => ICmpPredicateAttr::UGT,
                                ICmpPredicateAttr::UGT => ICmpPredicateAttr::ULE,
                                ICmpPredicateAttr::UGE => ICmpPredicateAttr::ULT,
                                _ => continue,
                            }
                        };
                        // Normalize to `v <eff> u`.
                        let norm = if is_lhs {
                            eff
                        } else {
                            match eff {
                                ICmpPredicateAttr::ULT => ICmpPredicateAttr::UGT,
                                ICmpPredicateAttr::ULE => ICmpPredicateAttr::UGE,
                                ICmpPredicateAttr::UGT => ICmpPredicateAttr::ULT,
                                ICmpPredicateAttr::UGE => ICmpPredicateAttr::ULE,
                                x => x,
                            }
                        };
                        let cand = match norm {
                            ICmpPredicateAttr::ULT => ur.1.checked_sub(1),
                            ICmpPredicateAttr::ULE => (ur.1 < m).then_some(ur.1),
                            ICmpPredicateAttr::NE if init_r.1 <= ur.0 => ur.1.checked_sub(1),
                            _ => None,
                        };
                        if let Some(ub) = cand {
                            *this_ub = Some(this_ub.map_or(ub, |prev| prev.min(ub)));
                        }
                    }
                    let Some(next) = cfg.dom.idom(bcur) else {
                        break;
                    };
                    if next == bcur {
                        break;
                    }
                    bcur = next;
                }
            };
            check_var(p, &mut this_ub);
            if let Some(sibs) = cfg.lockstep.get(&p) {
                for &sib in sibs {
                    check_var(sib, &mut this_ub);
                }
            }
            let ub = this_ub?;
            back_hi = Some(back_hi.map_or(ub, |prev| prev.max(ub)));
        }
        if nback == 0 {
            return None;
        }
        let ub = back_hi?;
        let post_hi = ub.checked_add(1).filter(|&x| x <= m)?;
        if init_r.1 <= post_hi {
            Some((init_r.0, post_hi))
        } else {
            None
        }
    };

    let pass_edge_param = |ctx: &Context,
                           st: &State,
                           s: &mut SccpState,
                           bi: usize,
                           di: usize,
                           p: Value,
                           a: Value,
                           sole_pred: bool| {
        let lv = s.get_at(ctx, st, cfg, bi, a);
        s.set_val(p, lv);
        if let Some(ur) = s.urange_at(ctx, st, cfg, bi, a) {
            let is_back = cfg.dom.dominates(cfg.blocks[di], cfg.blocks[bi]);
            if is_back {
                if let Some(init_r) = s.uranges.get(&p).copied()
                    && let Some(ind) = try_inductive_urange(ctx, st, s, di, p, init_r)
                {
                    s.set_urange(ctx, cfg, p, ind, false);
                    return;
                }
            }
            s.set_urange(ctx, cfg, p, ur, true);
        }
        if sole_pred {
            if let Some(paths) = s.fresh_alloc_agg.get(&a).cloned() {
                s.fresh_alloc_agg.insert(p, paths);
            }
            if s.fresh_direct.contains(&a) {
                s.fresh_direct.insert(p);
            }
        }
    };

    let eval_term = |ctx: &Context, st: &State, s: &mut SccpState, bi: usize, b: Ptr<BasicBlock>| {
        let Some(term) = b.deref(ctx).get_tail() else {
            return;
        };
        if Operation::is_op::<BrOp>(term, ctx) {
            let dst = term.deref(ctx).get_successor(ctx, 0);
            let Some(&di) = cfg.blk_idx.get(&dst) else {
                return;
            };
            s.mark_edge(bi, di);
            let args: Vec<Value> = term.deref(ctx).operands(ctx).collect();
            let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
            let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
            for (p, a) in params.into_iter().zip(args) {
                pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
            }
        } else if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
            let cond_val = term.deref(ctx).get_operand(ctx, 0);
            let cond = s.get_at(ctx, st, cfg, bi, cond_val);
            let take_t = cond.as_bool().unwrap_or(true);
            let take_f = match cond.as_bool() {
                Some(b) => !b,
                None => true,
            };
            if take_t {
                let dst = term.deref(ctx).get_successor(ctx, 0);
                if let Some(&di) = cfg.blk_idx.get(&dst) {
                    s.mark_edge(bi, di);
                    let args = cb.get_true_dest_operands(ctx);
                    let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                    let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                    for (p, a) in params.into_iter().zip(args) {
                        pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                    }
                }
            }
            if take_f {
                let dst = term.deref(ctx).get_successor(ctx, 1);
                if let Some(&di) = cfg.blk_idx.get(&dst) {
                    s.mark_edge(bi, di);
                    let args = cb.get_false_dest_operands(ctx);
                    let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                    let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                    for (p, a) in params.into_iter().zip(args) {
                        pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                    }
                }
            }
        } else if let Some(sw) = Operation::get_op::<SwitchOp>(term, ctx) {
            let cval = term.deref(ctx).get_operand(ctx, 0);
            let clat = s.get_at(ctx, st, cfg, bi, cval);
            let cw = val_width(ctx, cval);
            let cases = sw.cases(ctx);
            if let (Lat::Const(k), Some(w)) = (clat, cw) {
                let m = mask(w);
                if let Some(case) = cases.iter().find(|x| (x.value.value().to_u128() & m) == (k & m)) {
                    if let Some(&di) = cfg.blk_idx.get(&case.dest) {
                        s.mark_edge(bi, di);
                        let params: Vec<Value> = case.dest.deref(ctx).arguments(ctx).collect();
                        let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                        for (p, a) in params.into_iter().zip(case.dest_opds.iter().copied()) {
                            pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                        }
                    }
                } else {
                    let dst = sw.default_dest(ctx);
                    if let Some(&di) = cfg.blk_idx.get(&dst) {
                        s.mark_edge(bi, di);
                        let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                        let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                        for (p, a) in params.into_iter().zip(sw.default_dest_operands(ctx)) {
                            pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                        }
                    }
                }
            } else {
                for case in &cases {
                    if let Some(&di) = cfg.blk_idx.get(&case.dest) {
                        s.mark_edge(bi, di);
                        let params: Vec<Value> = case.dest.deref(ctx).arguments(ctx).collect();
                        let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                        for (p, a) in params.into_iter().zip(case.dest_opds.iter().copied()) {
                            pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                        }
                    }
                }
                let dst = sw.default_dest(ctx);
                if let Some(&di) = cfg.blk_idx.get(&dst) {
                    s.mark_edge(bi, di);
                    let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                    let sole_pred = cfg.preds[di].len() == 1 && cfg.preds[di][0] == bi;
                    for (p, a) in params.into_iter().zip(sw.default_dest_operands(ctx)) {
                        pass_edge_param(ctx, st, s, bi, di, p, a, sole_pred);
                    }
                }
            }
        } else {
            // Unknown/indirect terminator: conservatively mark all successors executable.
            for (slot, dst) in term.deref(ctx).successors(ctx).enumerate() {
                if let Some(&di) = cfg.blk_idx.get(&dst) {
                    s.mark_edge(bi, di);
                    let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                    let _ = slot;
                    for p in params {
                        s.set_val(p, Lat::Overdef);
                        if let Some(w) = val_width(ctx, p) {
                            s.set_urange(ctx, cfg, p, (0, mask(w)), false);
                        }
                    }
                }
            }
        }
    };

    let is_alloc_sym = |sym: &str| {
        let base = |n: &str| sym == n || sym.strip_suffix(n).is_some_and(|p| p.ends_with('_'));
        base("__rust_alloc") || base("__rust_alloc_zeroed")
    };

    let mem_slot = |ctx: &Context, st: &State, addr: Value| -> Option<(Value, u64)> {
        let mut cur = addr;
        let mut off = 0u64;
        for _ in 0..8 {
            if st.allocas.contains(cur) {
                return Some((cur, off));
            }
            let d = cur.defining_op()?;
            if Operation::is_op::<GetElementPtrOp>(d, ctx) {
                let d_off = gep_offset(ctx, st, d)?;
                if d_off < 0 {
                    return None;
                }
                off = off.checked_add(d_off as u64)?;
                cur = d.deref(ctx).get_operand(ctx, 0);
            } else if Operation::is_op::<BitcastOp>(d, ctx) {
                cur = d.deref(ctx).get_operand(ctx, 0);
            } else {
                return None;
            }
        }
        None
    };

    let is_fresh_alloc_addr = |ctx: &Context, s: &SccpState, local_fresh: &FxHashSet<Value>, addr: Value| -> bool {
        let mut cur = addr;
        for _ in 0..8 {
            if s.fresh_direct.contains(&cur) || local_fresh.contains(&cur) {
                return true;
            }
            let Some(d) = cur.defining_op() else {
                return false;
            };
            if Operation::is_op::<GetElementPtrOp>(d, ctx)
                || Operation::is_op::<BitcastOp>(d, ctx)
                || Operation::is_op::<FreezeOp>(d, ctx)
            {
                cur = d.deref(ctx).get_operand(ctx, 0);
            } else {
                return false;
            }
        }
        false
    };

    let eval_blk_mem = |ctx: &Context,
                        st: &State,
                        s: &mut SccpState,
                        bi: usize,
                        mem: &mut FxHashMap<(Value, u64), (TypeHandle, Lat)>,
                        aslots: &mut FxHashMap<(Value, u64), Value>,
                        local_fresh: &FxHashSet<Value>,
                        op: Ptr<Operation>| {
        if st.volatile.contains(op) || st.rmw.contains(op) {
            mem.clear();
            aslots.clear();
            return;
        }
        if Operation::is_op::<StoreOp>(op, ctx) {
            let val = op.deref(ctx).get_operand(ctx, 0);
            let addr = op.deref(ctx).get_operand(ctx, 1);
            let Some((base, off)) = mem_slot(ctx, st, addr) else {
                // Storing through a pointer derived from a fresh heap allocation
                // cannot alias any stack alloca.
                if !is_fresh_alloc_addr(ctx, s, local_fresh, addr) {
                    mem.clear();
                    aslots.clear();
                }
                return;
            };
            let vty = val.get_type(ctx);
            let vsz = match classify(ctx, vty) {
                TyK::Int(w) if (1..=128).contains(&w) => Some(((w + 7) / 8) as u64),
                TyK::Ptr => Some(st.target.ptr_bytes()),
                _ => None,
            };
            // Drop only overlapping byte ranges of the same alloca (disjoint struct
            // fields like `cap` at +0 and `ptr` at +8 must not clobber each other).
            mem.retain(|&(b, o), &mut (oty, _)| {
                if b != base {
                    return true;
                }
                let osz = match classify(ctx, oty) {
                    TyK::Int(w) if (1..=128).contains(&w) => Some(((w + 7) / 8) as u64),
                    TyK::Ptr => Some(st.target.ptr_bytes()),
                    _ => None,
                };
                match (vsz, osz) {
                    (Some(vs), Some(os)) => {
                        off.saturating_add(vs) <= o || o.saturating_add(os) <= off
                    }
                    _ => false,
                }
            });
            aslots.retain(|&(b, o), _| {
                if b != base {
                    return true;
                }
                let ps = st.target.ptr_bytes();
                match vsz {
                    Some(vs) => off.saturating_add(vs) <= o || o.saturating_add(ps) <= off,
                    None => false,
                }
            });
            if is_fresh_alloc_addr(ctx, s, local_fresh, val) && is_ptr(ctx, val) {
                aslots.insert((base, off), val);
            }
            let lv = s.get_at(ctx, st, cfg, bi, val);
            if lv.is_overdef() || matches!(lv, Lat::Top) {
                mem.remove(&(base, off));
            } else {
                mem.insert((base, off), (vty, lv));
            }
            return;
        }
        if Operation::is_op::<CallOp>(op, ctx) {
            if op.deref(ctx).get_num_results() == 1
                && let Some(sym) = crate::inline::direct_callee(ctx, st, op)
                && is_alloc_sym(sym)
            {
                s.fresh_direct.insert(op.deref(ctx).get_result(ctx, 0));
            }
            mem.clear();
            aslots.clear();
            return;
        }
        if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
            let name = intrinsic(st, op);
            if matches!(name, Some("llvm.lifetime.start" | "llvm.lifetime.end")) {
                if op.deref(ctx).get_num_operands() >= 2
                    && let Some((base, _)) = mem_slot(ctx, st, op.deref(ctx).get_operand(ctx, 1))
                {
                    mem.retain(|&(b, _), _| b != base);
                    aslots.retain(|&(b, _), _| b != base);
                } else {
                    mem.clear();
                    aslots.clear();
                }
            } else if !name.is_some_and(is_overflow_intrinsic) {
                mem.clear();
                aslots.clear();
            }
        }
    };

    let eval_op_in_blk = |ctx: &Context,
                          st: &State,
                          s: &mut SccpState,
                          bi: usize,
                          mem: &mut FxHashMap<(Value, u64), (TypeHandle, Lat)>,
                          aslots: &mut FxHashMap<(Value, u64), Value>,
                          local_fresh: &mut FxHashSet<Value>,
                          op: Ptr<Operation>| {
        if let Some(&(lpad, _)) = st.invokes.get(op)
            && let Some(&li) = cfg.blk_idx.get(&lpad)
        {
            s.mark_edge(bi, li);
            for p in lpad.deref(ctx).arguments(ctx) {
                s.set_val(p, Lat::Overdef);
            }
        }
        if Operation::is_op::<LoadOp>(op, ctx)
            && !st.volatile.contains(op)
            && !st.rmw.contains(op)
            && op.deref(ctx).get_num_results() == 1
        {
            let r = op.deref(ctx).get_result(ctx, 0);
            let addr = op.deref(ctx).get_operand(ctx, 0);
            if let Some((base, off)) = mem_slot(ctx, st, addr) {
                if is_ptr(ctx, r) && aslots.contains_key(&(base, off)) {
                    local_fresh.insert(r);
                }
                if let Some((sty, sl)) = mem.get(&(base, off))
                    && *sty == r.get_type(ctx)
                {
                    s.set_val(r, sl.clone());
                } else {
                    s.set_val(r, Lat::Overdef);
                }
            } else {
                s.set_val(r, Lat::Overdef);
            }
            return;
        }
        eval_blk_mem(ctx, st, s, bi, mem, aslots, local_fresh, op);
        if op.deref(ctx).get_num_results() != 1 {
            return;
        }
        let r = op.deref(ctx).get_result(ctx, 0);
        if Operation::is_op::<BrOp>(op, ctx)
            || Operation::is_op::<CondBrOp>(op, ctx)
            || Operation::is_op::<SwitchOp>(op, ctx)
        {
            return;
        }
        if (Operation::is_op::<GetElementPtrOp>(op, ctx)
            || Operation::is_op::<BitcastOp>(op, ctx)
            || Operation::is_op::<FreezeOp>(op, ctx))
            && is_fresh_alloc_addr(ctx, s, local_fresh, op.deref(ctx).get_operand(ctx, 0))
        {
            local_fresh.insert(r);
        }
        if let Some(ins) = Operation::get_op::<InsertValueOp>(op, ctx)
            && op.deref(ctx).get_num_operands() == 2
        {
            let base = op.deref(ctx).get_operand(ctx, 0);
            let fv = op.deref(ctx).get_operand(ctx, 1);
            let path: Vec<u32> = ins.indices(ctx).into_iter().collect();
            let mut paths = s.fresh_alloc_agg.get(&base).cloned().unwrap_or_default();
            paths.retain(|p| !paths_overlap(p, &path));
            if is_fresh_alloc_addr(ctx, s, local_fresh, fv) && is_ptr(ctx, fv) {
                paths.push(path);
            }
            if !paths.is_empty() {
                s.fresh_alloc_agg.insert(r, paths);
            } else {
                s.fresh_alloc_agg.remove(&r);
            }
        } else if let Some(ex) = Operation::get_op::<ExtractValueOp>(op, ctx)
            && op.deref(ctx).get_num_operands() == 1
        {
            let agg = op.deref(ctx).get_operand(ctx, 0);
            let path: Vec<u32> = ex.indices(ctx).into_iter().collect();
            if is_ptr(ctx, r)
                && s.fresh_alloc_agg
                    .get(&agg)
                    .is_some_and(|ps| ps.iter().any(|p| p.as_slice() == path.as_slice()))
            {
                local_fresh.insert(r);
            }
        }
        let mut v = eval_op(ctx, st, op, ptr_bits, &|ov| s.get_at(ctx, st, cfg, bi, ov));
        if v.is_overdef()
            && let Some(ic) = Operation::get_op::<ICmpOp>(op, ctx)
            && op.deref(ctx).get_num_operands() == 2
        {
            let a = op.deref(ctx).get_operand(ctx, 0);
            let b = op.deref(ctx).get_operand(ctx, 1);
            if let (Some(ra), Some(rb)) = (
                s.urange_at(ctx, st, cfg, bi, a),
                s.urange_at(ctx, st, cfg, bi, b),
            ) && let Some(bit) = eval_icmp_urange(ic.predicate(ctx), ra, rb)
            {
                v = Lat::Const(u128::from(bit));
            }
        }
        s.set_val(r, v);
        if let Some(ur) = eval_urange(ctx, op, &|ov| s.urange_at(ctx, st, cfg, bi, ov)) {
            s.set_urange(ctx, cfg, r, ur, false);
        }
    };

    let blk_mem_seed = |s: &SccpState, bi: usize| -> (
        FxHashMap<(Value, u64), (TypeHandle, Lat)>,
        FxHashMap<(Value, u64), Value>,
    ) {
        if cfg.invoke_targets.contains(&bi) || s.mem_reseeds[bi] >= MAX_MEM_RESEEDS {
            return (FxHashMap::default(), FxHashMap::default());
        }
        let mut first = true;
        let mut mem = FxHashMap::default();
        let mut aslots = FxHashMap::default();
        for &p in &cfg.preds[bi] {
            if p == bi || !s.exec_edges.contains(&(p, bi)) || !s.mem_computed[p] {
                continue;
            }
            if first {
                mem = s.mem_out[p].clone();
                aslots = s.alloc_slot_out[p].clone();
                first = false;
            } else {
                mem.retain(|k, v| s.mem_out[p].get(k) == Some(v));
                aslots.retain(|k, v| s.alloc_slot_out[p].get(k) == Some(v));
            }
        }
        (mem, aslots)
    };

    let mut blk_seen_mem_changed: VecDeque<usize> = VecDeque::new();
    while !s.blk_work.is_empty() || !s.ssa_work.is_empty() || !blk_seen_mem_changed.is_empty() {
        while let Some(bi) = s.blk_work.pop_front().or_else(|| blk_seen_mem_changed.pop_front()) {
            let (mut mem, mut aslots) = blk_mem_seed(&s, bi);
            let mut local_fresh: FxHashSet<Value> = FxHashSet::default();
            for &op in &cfg.blk_ops[bi] {
                eval_op_in_blk(ctx, st, &mut s, bi, &mut mem, &mut aslots, &mut local_fresh, op);
            }
            let changed = !s.mem_computed[bi] || mem != s.mem_out[bi] || aslots != s.alloc_slot_out[bi];
            if changed {
                if s.mem_computed[bi] {
                    s.mem_reseeds[bi] = s.mem_reseeds[bi].saturating_add(1);
                }
                s.mem_computed[bi] = true;
                s.mem_out[bi] = mem;
                s.alloc_slot_out[bi] = aslots;
                if let Some(term) = cfg.blocks[bi].deref(ctx).get_tail() {
                    for dst in term.deref(ctx).successors(ctx) {
                        if let Some(&di) = cfg.blk_idx.get(&dst)
                            && s.exec_blks[di]
                            && s.mem_reseeds[di] < MAX_MEM_RESEEDS
                            && !blk_seen_mem_changed.contains(&di)
                        {
                            blk_seen_mem_changed.push_back(di);
                        }
                    }
                }
            }
            eval_term(ctx, st, &mut s, bi, cfg.blocks[bi]);
        }
        while let Some(v) = s.ssa_work.pop_front() {
            s.in_ssa_work.remove(&v);
            let users: Vec<Ptr<Operation>> = v.uses_iter(ctx).map(|u| u.user_op()).collect();
            for u in users {
                let Some(&bi) = cfg.op_blk.get(&u) else {
                    continue;
                };
                if !s.exec_blks[bi] {
                    continue;
                }
                if Operation::is_op::<BrOp>(u, ctx)
                    || Operation::is_op::<CondBrOp>(u, ctx)
                    || Operation::is_op::<SwitchOp>(u, ctx)
                {
                    eval_term(ctx, st, &mut s, bi, cfg.blocks[bi]);
                } else if Operation::is_op::<StoreOp>(u, ctx) || Operation::is_op::<LoadOp>(u, ctx) {
                    if !s.blk_work.contains(&bi) {
                        s.blk_work.push_back(bi);
                    }
                } else {
                    let mut dummy = FxHashMap::default();
                    let mut dummy_a = FxHashMap::default();
                    let mut dummy_f = FxHashSet::default();
                    eval_op_in_blk(ctx, st, &mut s, bi, &mut dummy, &mut dummy_a, &mut dummy_f, u);
                }
            }
        }
    }
    // Post-fixpoint sound commit of `fresh_alloc` from converged `alloc_slot_out`.
    s.fresh_alloc = s.fresh_direct.clone();
    for (bi, ops) in cfg.blk_ops.iter().enumerate() {
        if !s.exec_blks[bi] {
            continue;
        }
        let (_, aslots) = blk_mem_seed(&s, bi);
        if aslots.is_empty() {
            continue;
        }
        let mut cur = aslots;
        for &op in ops {
            if st.volatile.contains(op) || st.rmw.contains(op) {
                cur.clear();
                continue;
            }
            if Operation::is_op::<LoadOp>(op, ctx) && op.deref(ctx).get_num_results() == 1 {
                let r = op.deref(ctx).get_result(ctx, 0);
                let addr = op.deref(ctx).get_operand(ctx, 0);
                if is_ptr(ctx, r)
                    && let Some((base, off)) = mem_slot(ctx, st, addr)
                    && cur.contains_key(&(base, off))
                {
                    s.fresh_alloc.insert(r);
                }
            } else if Operation::is_op::<StoreOp>(op, ctx) {
                let addr = op.deref(ctx).get_operand(ctx, 1);
                if let Some((base, off)) = mem_slot(ctx, st, addr) {
                    cur.retain(|&(b, o), _| b != base || o != off);
                } else if !is_fresh_alloc_addr(ctx, &s, &s.fresh_alloc, addr) {
                    cur.clear();
                }
            } else if Operation::is_op::<CallOp>(op, ctx) {
                cur.clear();
            } else if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
                let name = intrinsic(st, op);
                if matches!(name, Some("llvm.lifetime.start" | "llvm.lifetime.end")) {
                    if op.deref(ctx).get_num_operands() >= 2
                        && let Some((base, _)) = mem_slot(ctx, st, op.deref(ctx).get_operand(ctx, 1))
                    {
                        cur.retain(|&(b, _), _| b != base);
                    } else {
                        cur.clear();
                    }
                } else if !name.is_some_and(is_overflow_intrinsic) {
                    cur.clear();
                }
            }
        }
    }
    s
}

/// Replace pure ops (and block params) whose lattice converged to a scalar constant.
fn materialize_consts(
    ctx: &mut Context,
    st: &mut State,
    cfg: &FnCfg,
    s: &SccpState,
    erased: &FxHashSet<Ptr<Operation>>,
) -> usize {
    let pure = PureOps::new();
    let mut n = 0usize;
    let mut to_erase = Vec::new();
    for (bi, &b) in cfg.blocks.iter().enumerate() {
        if !s.exec_blks[bi] {
            continue;
        }
        // Block parameters with proven constant value.
        let params: Vec<Value> = b.deref(ctx).arguments(ctx).collect();
        for p in params {
            if !p.is_used(ctx) {
                continue;
            }
            let Some(cv) = lat_to_const(ctx, p.get_type(ctx), s.vals.get(&p)) else {
                continue;
            };
            let kv = mk_const(ctx, st, p.get_type(ctx), cv);
            p.replace_all_uses_with(ctx, &kv);
            n += 1;
        }
        for &op in &cfg.blk_ops[bi] {
            if erased.contains(&op) || op.deref(ctx).get_num_results() != 1 {
                continue;
            }
            let r = op.deref(ctx).get_result(ctx, 0);
            if st.consts.contains(r) {
                continue;
            }
            let id = Operation::get_opid(op, ctx);
            let erasable = pure.is_pure(&id)
                || Operation::is_op::<UDivOp>(op, ctx)
                || Operation::is_op::<URemOp>(op, ctx)
                || Operation::is_op::<SDivOp>(op, ctx)
                || Operation::is_op::<SRemOp>(op, ctx)
                || (Operation::is_op::<CallIntrinsicOp>(op, ctx)
                    && intrinsic(st, op).is_some_and(is_overflow_intrinsic));
            if !erasable {
                continue;
            }
            let Some(cv) = lat_to_const(ctx, r.get_type(ctx), s.vals.get(&r)) else {
                continue;
            };
            let kv = mk_const(ctx, st, r.get_type(ctx), cv);
            r.replace_all_uses_with(ctx, &kv);
            to_erase.push(op);
            n += 1;
        }
    }
    for op in to_erase {
        Operation::erase(op, ctx);
    }
    n
}

fn lat_to_const(ctx: &Context, ty: TypeHandle, lat: Option<&Lat>) -> Option<ConstVal> {
    match lat? {
        Lat::Const(k) => {
            let w = width_of(ctx, ty)?;
            let v = k & mask(w);
            Some(if v == 0 {
                ConstVal::Zero
            } else {
                ConstVal::Bits(v)
            })
        }
        Lat::Null if ty.deref(ctx).is::<PointerType>() => Some(ConstVal::Zero),
        _ => None,
    }
}

/// Fold `CondBrOp` / `SwitchOp` whose condition is constant under SCCP, and
/// remove unreachable blocks.
fn fold_dead_terms(ctx: &mut Context, st: &mut State, cfg: &FnCfg, s: &SccpState) -> usize {
    let mut folds: Vec<(Ptr<Operation>, Ptr<BasicBlock>, Vec<Value>)> = Vec::new();
    for (bi, &b) in cfg.blocks.iter().enumerate() {
        if !s.exec_blks[bi] {
            continue;
        }
        let Some(term) = b.deref(ctx).get_tail() else {
            continue;
        };
        if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
            let cond = s.get_at(ctx, st, cfg, bi, term.deref(ctx).get_operand(ctx, 0));
            let Some(bit) = cond.as_bool() else {
                continue;
            };
            let (slot, args) = if bit {
                (0, cb.get_true_dest_operands(ctx))
            } else {
                (1, cb.get_false_dest_operands(ctx))
            };
            folds.push((term, term.deref(ctx).get_successor(ctx, slot), args));
        } else if let Some(sw) = Operation::get_op::<SwitchOp>(term, ctx) {
            let cval = term.deref(ctx).get_operand(ctx, 0);
            let clat = s.get_at(ctx, st, cfg, bi, cval);
            let Some(w) = val_width(ctx, cval) else {
                continue;
            };
            let Lat::Const(k) = clat else {
                continue;
            };
            let m = mask(w);
            let cases = sw.cases(ctx);
            if let Some(case) = cases.iter().find(|x| (x.value.value().to_u128() & m) == (k & m)) {
                folds.push((term, case.dest, case.dest_opds.clone()));
            } else {
                folds.push((term, sw.default_dest(ctx), sw.default_dest_operands(ctx)));
            }
        }
    }
    let n = folds.len();
    for (term, dst, args) in folds {
        let br = BrOp::new(ctx, dst, args).get_operation();
        br.insert_before(ctx, term);
        Operation::erase(term, ctx);
    }
    n
}

/// Correlated jump-threading over pure blocks ending in `CondBrOp`:
/// when incoming edge `P -> B` determines `B`'s branch condition via `B`'s
/// block parameters (and `P`'s lattice values / edge facts), redirect that
/// edge directly to the taken target of `B`.
fn thread_pure_cond_blocks(
    ctx: &mut Context,
    st: &mut State,
    cfg: &FnCfg,
    s: &SccpState,
    ptr_bits: u32,
) -> usize {
    struct Rewrite {
        term: Ptr<Operation>,
        is_cond: bool,
        slot: usize,
        new_dst: Ptr<BasicBlock>,
        new_args: Vec<Value>,
    }
    let mut rewrites: Vec<Rewrite> = Vec::new();
    let mut touched_terms: FxHashSet<Ptr<Operation>> = FxHashSet::default();

    for (bi, &b) in cfg.blocks.iter().enumerate() {
        if bi == 0 || !s.exec_blks[bi] || cfg.invoke_targets.contains(&bi) {
            continue;
        }
        // Walk up to 4 pure single-`BrOp` forwarding hops to reach a `CondBrOp`
        // (handles region-tagged empty trampoline blocks `^190 -> ^177 -> ^101`).
        let mut chain: Vec<usize> = vec![bi];
        let mut cur_bi = bi;
        let mut hops = 0usize;
        let target_cb = loop {
            let cur_b = cfg.blocks[cur_bi];
            let Some(term) = cur_b.deref(ctx).get_tail() else {
                break None;
            };
            let ops = &cfg.blk_ops[cur_bi];
            if ops.is_empty() {
                break None;
            }
            // Every non-terminator op in `cur_bi` must be pure.
            if !ops[..ops.len() - 1]
                .iter()
                .all(|&op| is_pure_thread_op(ctx, st, op))
            {
                break None;
            }
            if let Some(cb) = Operation::get_op::<CondBrOp>(term, ctx) {
                break Some((cur_bi, term, cb));
            }
            if Operation::is_op::<BrOp>(term, ctx) && hops < 4 {
                let nxt = term.deref(ctx).get_successor(ctx, 0);
                let Some(&ni) = cfg.blk_idx.get(&nxt) else {
                    break None;
                };
                if ni == 0
                    || !s.exec_blks[ni]
                    || cfg.invoke_targets.contains(&ni)
                    || chain.contains(&ni)
                    || cfg.preds[ni].len() != 1
                    || cfg.preds[ni][0] != cur_bi
                {
                    break None;
                }
                chain.push(ni);
                cur_bi = ni;
                hops += 1;
            } else {
                break None;
            }
        };
        let Some((end_bi, term, cb)) = target_cb else {
            continue;
        };
        let end_b = cfg.blocks[end_bi];
        let t_dst = term.deref(ctx).get_successor(ctx, 0);
        let f_dst = term.deref(ctx).get_successor(ctx, 1);
        if t_dst == f_dst || chain.iter().any(|&ci| cfg.blocks[ci] == t_dst || cfg.blocks[ci] == f_dst) {
            continue;
        }
        let chain_set: FxHashSet<usize> = chain.iter().copied().collect();
        // Collect any op results defined in `chain` that are used outside `chain`.
        // We allow them only when ALL executable incoming edges to `chain[0]`
        // thread, and each outside-used result aliases an entry param (through
        // `insert_value`/`extract_value` chains) that dominates every outside use
        // reachable from the edge targeting that branch.
        let mut outside_used: Vec<Value> = Vec::new();
        for &ci in &chain {
            for p in cfg.blocks[ci].deref(ctx).arguments(ctx) {
                if p.uses_iter(ctx).any(|u| {
                    !cfg.op_blk
                        .get(&u.user_op())
                        .is_some_and(|ub| chain_set.contains(ub))
                }) {
                    outside_used.push(p);
                }
            }
            let ops = &cfg.blk_ops[ci];
            for &op in &ops[..ops.len() - 1] {
                for ri in 0..op.deref(ctx).get_num_results() {
                    let r = op.deref(ctx).get_result(ctx, ri);
                    if r.uses_iter(ctx).any(|u| {
                        !cfg.op_blk
                            .get(&u.user_op())
                            .is_some_and(|ub| chain_set.contains(ub))
                    }) {
                        outside_used.push(r);
                    }
                }
            }
        }
        let _ = end_b;
        let entry_params: Vec<Value> = b.deref(ctx).arguments(ctx).collect();
        let entry_param_idx: FxHashMap<Value, usize> =
            entry_params.iter().enumerate().map(|(i, &p)| (p, i)).collect();
        let cond_val = term.deref(ctx).get_operand(ctx, 0);
        let t_args = cb.get_true_dest_operands(ctx);
        let f_args = cb.get_false_dest_operands(ctx);

        // If `outside_used` is non-empty, require every executable edge into
        // `chain[0]` to thread, and each outside-used value to be uniquely
        // determined by a single threaded edge into its target arm.
        let mut pending: Vec<(Rewrite, bool, FxHashMap<Value, Value>)> = Vec::new();
        let mut all_preds_threaded = true;
        let mut pred_seen = 0usize;
        for &(pi, pterm, slot) in &cfg.term_preds[bi] {
            if chain_set.contains(&pi) || !s.exec_blks[pi] {
                continue;
            }
            pred_seen += 1;
            if touched_terms.contains(&pterm) {
                all_preds_threaded = false;
                continue;
            }
            let edge_args: Vec<Value> = if Operation::is_op::<BrOp>(pterm, ctx) {
                if slot != 0 {
                    all_preds_threaded = false;
                    continue;
                }
                pterm.deref(ctx).operands(ctx).collect()
            } else if let Some(pcb) = Operation::get_op::<CondBrOp>(pterm, ctx) {
                if slot == 0 {
                    pcb.get_true_dest_operands(ctx)
                } else {
                    pcb.get_false_dest_operands(ctx)
                }
            } else {
                all_preds_threaded = false;
                continue;
            };
            let void_only_mismatch = edge_args.is_empty()
                && entry_params
                    .iter()
                    .all(|&p| matches!(classify(ctx, p.get_type(ctx)), TyK::Void));
            if edge_args.len() != entry_params.len() && !void_only_mismatch {
                all_preds_threaded = false;
                continue;
            }
            // Simulate all pure ops along `chain` using `P`'s lattice values,
            // plus aggregate field aliasing (`insert_value` -> `extract_value`).
            let mut env: FxHashMap<Value, Lat> = FxHashMap::default();
            let mut val_alias: FxHashMap<Value, Value> = FxHashMap::default();
            let mut agg_alias: FxHashMap<Value, Vec<(Vec<u32>, Value)>> = FxHashMap::default();
            if !void_only_mismatch {
                for (&p, &a) in entry_params.iter().zip(edge_args.iter()) {
                    env.insert(p, s.get_at(ctx, st, cfg, pi, a));
                    val_alias.insert(p, a);
                }
            }
            for (ci_pos, &ci) in chain.iter().enumerate() {
                let ops = &cfg.blk_ops[ci];
                for &op in &ops[..ops.len() - 1] {
                    if op.deref(ctx).get_num_results() != 1 {
                        continue;
                    }
                    let r = op.deref(ctx).get_result(ctx, 0);
                    let v = eval_op(ctx, st, op, ptr_bits, &|ov| {
                        if let Some(l) = env.get(&ov) {
                            l.clone()
                        } else {
                            s.get_at(ctx, st, cfg, pi, ov)
                        }
                    });
                    env.insert(r, v);
                    if let Some(ins) = Operation::get_op::<InsertValueOp>(op, ctx)
                        && op.deref(ctx).get_num_operands() == 2
                    {
                        let base = op.deref(ctx).get_operand(ctx, 0);
                        let fv = op.deref(ctx).get_operand(ctx, 1);
                        let resolved = val_alias.get(&fv).copied().unwrap_or(fv);
                        let path: Vec<u32> = ins.indices(ctx).into_iter().collect();
                        let mut fs = agg_alias.get(&base).cloned().unwrap_or_default();
                        fs.retain(|(p, _)| !paths_overlap(p, &path));
                        if fs.len() < MAX_AGG_FIELDS {
                            fs.push((path, resolved));
                        }
                        agg_alias.insert(r, fs);
                    } else if let Some(ex) = Operation::get_op::<ExtractValueOp>(op, ctx)
                        && op.deref(ctx).get_num_operands() == 1
                    {
                        let agg = op.deref(ctx).get_operand(ctx, 0);
                        let path: Vec<u32> = ex.indices(ctx).into_iter().collect();
                        if let Some(fs) = agg_alias.get(&agg)
                            && let Some((_, src)) = fs.iter().find(|(p, _)| p.as_slice() == path.as_slice())
                        {
                            val_alias.insert(r, *src);
                        }
                    } else if Operation::is_op::<FreezeOp>(op, ctx)
                        && op.deref(ctx).get_num_operands() == 1
                    {
                        let a = op.deref(ctx).get_operand(ctx, 0);
                        if let Some(&src) = val_alias.get(&a) {
                            val_alias.insert(r, src);
                        }
                    }
                }
                if ci_pos + 1 < chain.len() {
                    let nxt_b = cfg.blocks[chain[ci_pos + 1]];
                    let br_term = ops[ops.len() - 1];
                    let nxt_args: Vec<Value> = br_term.deref(ctx).operands(ctx).collect();
                    let nxt_params: Vec<Value> = nxt_b.deref(ctx).arguments(ctx).collect();
                    let nxt_void = nxt_args.is_empty()
                        && nxt_params
                            .iter()
                            .all(|&p| matches!(classify(ctx, p.get_type(ctx)), TyK::Void));
                    if nxt_args.len() != nxt_params.len() && !nxt_void {
                        env.clear();
                        break;
                    }
                    if !nxt_void {
                        for (np, na) in nxt_params.into_iter().zip(nxt_args) {
                            let lv = env
                                .get(&na)
                                .cloned()
                                .unwrap_or_else(|| s.get_at(ctx, st, cfg, pi, na));
                            env.insert(np, lv);
                            if let Some(&src) = val_alias.get(&na) {
                                val_alias.insert(np, src);
                            } else {
                                val_alias.insert(np, na);
                            }
                            if let Some(fs) = agg_alias.get(&na).cloned() {
                                agg_alias.insert(np, fs);
                            }
                        }
                    }
                }
            }
            let cond_lat = env
                .get(&cond_val)
                .cloned()
                .unwrap_or_else(|| s.get_at(ctx, st, cfg, pi, cond_val));
            let Some(taken) = cond_lat.as_bool() else {
                all_preds_threaded = false;
                continue;
            };
            let (new_dst, raw_args) = if taken {
                (t_dst, &t_args)
            } else {
                (f_dst, &f_args)
            };
            let mut new_args = Vec::with_capacity(raw_args.len());
            let mut args_ok = true;
            for &a in raw_args {
                if let Some(&idx) = entry_param_idx.get(&a) {
                    if idx < edge_args.len() {
                        new_args.push(edge_args[idx]);
                    } else {
                        args_ok = false;
                        break;
                    }
                } else if let Some(&aliased) = val_alias.get(&a)
                    && (st.consts.contains(aliased)
                        || aliased.defining_op().is_some_and(|d| {
                            cfg.op_blk.get(&d).is_some_and(|&dbi| {
                                !chain_set.contains(&dbi)
                                    && cfg.dom.dominates(cfg.blocks[dbi], cfg.blocks[pi])
                            })
                        }))
                {
                    new_args.push(aliased);
                } else if st.consts.contains(a) {
                    new_args.push(a);
                } else if let Some(def_op) = a.defining_op()
                    && let Some(&dbi) = cfg.op_blk.get(&def_op)
                    && !chain_set.contains(&dbi)
                    && cfg.dom.dominates(cfg.blocks[dbi], cfg.blocks[pi])
                {
                    new_args.push(a);
                } else {
                    args_ok = false;
                    break;
                }
            }
            if !args_ok {
                all_preds_threaded = false;
                continue;
            }
            pending.push((
                Rewrite {
                    term: pterm,
                    is_cond: Operation::is_op::<CondBrOp>(pterm, ctx),
                    slot,
                    new_dst,
                    new_args,
                },
                taken,
                val_alias,
            ));
        }

        if pending.is_empty() {
            continue;
        }
        // Validate any outside-used values in `chain` before committing rewrites.
        let mut outside_repls: Vec<(Value, Value)> = Vec::new();
        if !outside_used.is_empty() {
            if !all_preds_threaded || pred_seen == 0 {
                continue;
            }
            // Only support when each target arm (`t_dst` / `f_dst`) receives at most
            // one threaded edge (so no new block param is needed on the target).
            let n_true = pending.iter().filter(|(_, t, _)| *t).count();
            let n_false = pending.iter().filter(|(_, t, _)| !*t).count();
            if n_true > 1 || n_false > 1 {
                continue;
            }
            let mut ok = true;
            for &rv in &outside_used {
                // Every outside use must be in a block strictly dominated by either
                // `t_dst` or `f_dst` (and NOT both — disjoint arm), and the unique
                // threaded edge to that arm must alias `rv` to a value dominating it.
                let mut target_arm: Option<bool> = None;
                for u in rv.uses_iter(ctx) {
                    let Some(&ub) = cfg.op_blk.get(&u.user_op()) else {
                        ok = false;
                        break;
                    };
                    if chain_set.contains(&ub) {
                        continue;
                    }
                    let ublk = cfg.blocks[ub];
                    let in_t = cfg.dom.dominates(t_dst, ublk) && !cfg.dom.dominates(f_dst, ublk);
                    let in_f = cfg.dom.dominates(f_dst, ublk) && !cfg.dom.dominates(t_dst, ublk);
                    // Wait: verify `t_dst` isn't reachable from `f_dst` without passing `ub`
                    // (for `vec_cap4`, `^block117` has only 1 pred: `^block251`).
                    let arm = if in_t && cfg.preds[cfg.blk_idx[&t_dst]].len() == 1 {
                        true
                    } else if in_f && cfg.preds[cfg.blk_idx[&f_dst]].len() == 1 {
                        false
                    } else {
                        ok = false;
                        break;
                    };
                    if target_arm.is_some_and(|prev| prev != arm) {
                        ok = false;
                        break;
                    }
                    target_arm = Some(arm);
                }
                if !ok {
                    break;
                }
                let Some(arm) = target_arm else {
                    continue;
                };
                let Some((rw, _, aliases)) = pending.iter().find(|(_, t, _)| *t == arm) else {
                    // Arm has no incoming threaded edge -> becomes unreachable.
                    continue;
                };
                let Some(&src) = aliases.get(&rv) else {
                    ok = false;
                    break;
                };
                let src_ok = st.consts.contains(src)
                    || src.defining_op().is_some_and(|d| {
                        cfg.op_blk.get(&d).is_some_and(|&dbi| {
                            !chain_set.contains(&dbi)
                                && cfg.dom.dominates(cfg.blocks[dbi], cfg.blocks[cfg.op_blk[&rw.term]])
                        })
                    })
                    || cfg.blocks[0]
                        .deref(ctx)
                        .arguments(ctx)
                        .any(|a| a == src);
                if !src_ok {
                    ok = false;
                    break;
                }
                outside_repls.push((rv, src));
            }
            if !ok {
                continue;
            }
        }
        for (rv, src) in outside_repls {
            rv.replace_all_uses_with(ctx, &src);
        }
        for (rw, _, _) in pending {
            touched_terms.insert(rw.term);
            rewrites.push(rw);
        }
    }

    let n = rewrites.len();
    for rw in rewrites {
        let new_term = if !rw.is_cond {
            BrOp::new(ctx, rw.new_dst, rw.new_args).get_operation()
        } else {
            let cb = Operation::get_op::<CondBrOp>(rw.term, ctx).unwrap();
            let cond = rw.term.deref(ctx).get_operand(ctx, 0);
            let t_dst = rw.term.deref(ctx).get_successor(ctx, 0);
            let f_dst = rw.term.deref(ctx).get_successor(ctx, 1);
            let t_args = cb.get_true_dest_operands(ctx);
            let f_args = cb.get_false_dest_operands(ctx);
            if rw.slot == 0 {
                CondBrOp::new(ctx, cond, rw.new_dst, rw.new_args, f_dst, f_args).get_operation()
            } else {
                CondBrOp::new(ctx, cond, t_dst, t_args, rw.new_dst, rw.new_args).get_operation()
            }
        };
        new_term.insert_before(ctx, rw.term);
        Operation::erase(rw.term, ctx);
    }
    n
}

fn val_dominates(ctx: &Context, cfg: &FnCfg, v: Value, use_bi: usize) -> bool {
    if let Some(d) = v.defining_op() {
        cfg.op_blk
            .get(&d)
            .is_some_and(|&dbi| cfg.dom.dominates(cfg.blocks[dbi], cfg.blocks[use_bi]))
    } else {
        cfg.blocks[0].deref(ctx).arguments(ctx).any(|a| a == v)
    }
}

/// Forward `fresh_alloc` pointers out of exact-alloca slots and matching
/// `insert_value`/`extract_value` chains (including sole-pred `BrOp` params)
/// so `h2s` sees the direct `__rust_alloc` -> `__rust_dealloc` value flow.
fn forward_fresh_allocs(
    ctx: &mut Context,
    st: &State,
    cfg: &FnCfg,
    s: &SccpState,
) -> FxHashSet<Ptr<Operation>> {
    let is_alloc_sym = |sym: &str| {
        let base = |n: &str| sym == n || sym.strip_suffix(n).is_some_and(|p| p.ends_with('_'));
        base("__rust_alloc") || base("__rust_alloc_zeroed")
    };
    let mem_slot = |ctx: &Context, addr: Value| -> Option<(Value, u64)> {
        let mut cur = addr;
        let mut off = 0u64;
        for _ in 0..8 {
            if st.allocas.contains(cur) {
                return Some((cur, off));
            }
            let d = cur.defining_op()?;
            if Operation::is_op::<GetElementPtrOp>(d, ctx) {
                let d_off = gep_offset(ctx, st, d)?;
                if d_off < 0 {
                    return None;
                }
                off = off.checked_add(d_off as u64)?;
                cur = d.deref(ctx).get_operand(ctx, 0);
            } else if Operation::is_op::<BitcastOp>(d, ctx) {
                cur = d.deref(ctx).get_operand(ctx, 0);
            } else {
                return None;
            }
        }
        None
    };

    // Walk blocks in dominator-tree BFS order (starting from entry) so
    // `alias` and `agg_alias` are always populated before uses.
    let mut order = Vec::with_capacity(cfg.blocks.len());
    let mut q = VecDeque::new();
    q.push_back(0usize);
    let mut seen = vec![false; cfg.blocks.len()];
    seen[0] = true;
    while let Some(bi) = q.pop_front() {
        if !s.exec_blks[bi] {
            continue;
        }
        order.push(bi);
        if let Some(term) = cfg.blocks[bi].deref(ctx).get_tail() {
            for dst in term.deref(ctx).successors(ctx) {
                if let Some(&di) = cfg.blk_idx.get(&dst)
                    && !seen[di]
                    && s.exec_blks[di]
                {
                    seen[di] = true;
                    q.push_back(di);
                }
            }
        }
    }

    let mut alias: FxHashMap<Value, Value> = FxHashMap::default();
    let mut agg_alias: FxHashMap<Value, Vec<(Vec<u32>, Value)>> = FxHashMap::default();
    let mut aslots_out: Vec<FxHashMap<(Value, u64), Value>> =
        vec![FxHashMap::default(); cfg.blocks.len()];
    let mut repls: Vec<(Ptr<Operation>, Value, Value)> = Vec::new();
    let resolve = |alias: &FxHashMap<Value, Value>, mut v: Value| -> Value {
        for _ in 0..8 {
            if let Some(&nxt) = alias.get(&v) {
                v = nxt;
            } else {
                break;
            }
        }
        v
    };

    for bi in order {
        let mut aslots = if cfg.invoke_targets.contains(&bi) {
            FxHashMap::default()
        } else {
            let mut first = true;
            let mut acc = FxHashMap::default();
            let mut ok = true;
            for &p in &cfg.preds[bi] {
                if p == bi || !s.exec_edges.contains(&(p, bi)) {
                    continue;
                }
                if !s.mem_computed[p] {
                    ok = false;
                    break;
                }
                if first {
                    acc = s.alloc_slot_out[p].clone();
                    first = false;
                } else {
                    acc.retain(|k, v| s.alloc_slot_out[p].get(k) == Some(v));
                }
            }
            if ok && !first { acc } else { FxHashMap::default() }
        };
        // Only keep forwarded values whose definitions dominate `bi` (guards
        // against non-dominating SSA replacements when a loop backedge meets
        // an entry edge).
        let bi_blk = cfg.blocks[bi];
        aslots.retain(|_, &mut val| {
            if let Some(def_op) = val.defining_op() {
                cfg.op_blk
                    .get(&def_op)
                    .is_some_and(|&dbi| cfg.dom.dominates(cfg.blocks[dbi], bi_blk))
            } else {
                false
            }
        });
        for &op in &cfg.blk_ops[bi] {
            if st.volatile.contains(op) || st.rmw.contains(op) {
                aslots.clear();
                continue;
            }
            if Operation::is_op::<StoreOp>(op, ctx) {
                let raw_val = op.deref(ctx).get_operand(ctx, 0);
                let val = resolve(&alias, raw_val);
                let addr = op.deref(ctx).get_operand(ctx, 1);
                let Some((base, off)) = mem_slot(ctx, addr) else {
                    if !s.fresh_alloc.contains(&addr)
                        && !addr.defining_op().is_some_and(|d| {
                            Operation::is_op::<GetElementPtrOp>(d, ctx)
                                && s.fresh_alloc.contains(&d.deref(ctx).get_operand(ctx, 0))
                        })
                    {
                        aslots.clear();
                    }
                    continue;
                };
                let vsz = match classify(ctx, val.get_type(ctx)) {
                    TyK::Int(w) if (1..=128).contains(&w) => Some(((w + 7) / 8) as u64),
                    TyK::Ptr => Some(st.target.ptr_bytes()),
                    _ => None,
                };
                aslots.retain(|&(b, o), _| {
                    if b != base {
                        return true;
                    }
                    let ps = st.target.ptr_bytes();
                    match vsz {
                        Some(vs) => off.saturating_add(vs) <= o || o.saturating_add(ps) <= off,
                        None => false,
                    }
                });
                if is_ptr(ctx, val) && s.fresh_alloc.contains(&val) {
                    aslots.insert((base, off), val);
                }
                continue;
            }
            if Operation::is_op::<CallOp>(op, ctx) {
                aslots.clear();
                if op.deref(ctx).get_num_results() == 1
                    && crate::inline::direct_callee(ctx, st, op).is_some_and(|s| is_alloc_sym(s))
                {
                    let r = op.deref(ctx).get_result(ctx, 0);
                    alias.insert(r, r);
                }
                continue;
            }
            if Operation::is_op::<CallIntrinsicOp>(op, ctx) {
                let name = intrinsic(st, op);
                if matches!(name, Some("llvm.lifetime.start" | "llvm.lifetime.end")) {
                    if op.deref(ctx).get_num_operands() >= 2
                        && let Some((base, _)) = mem_slot(ctx, op.deref(ctx).get_operand(ctx, 1))
                    {
                        aslots.retain(|&(b, _), _| b != base);
                    } else {
                        aslots.clear();
                    }
                } else if !name.is_some_and(is_overflow_intrinsic) {
                    aslots.clear();
                }
                continue;
            }
            if Operation::is_op::<LoadOp>(op, ctx) && op.deref(ctx).get_num_results() == 1 {
                let r = op.deref(ctx).get_result(ctx, 0);
                let addr = op.deref(ctx).get_operand(ctx, 0);
                if is_ptr(ctx, r)
                    && let Some((base, off)) = mem_slot(ctx, addr)
                    && let Some(&src) = aslots.get(&(base, off))
                {
                    let root = resolve(&alias, src);
                    if root != r
                        && root.get_type(ctx) == r.get_type(ctx)
                        && val_dominates(ctx, cfg, root, bi)
                    {
                        alias.insert(r, root);
                        repls.push((op, r, root));
                    }
                }
                continue;
            }
            if let Some(ins) = Operation::get_op::<InsertValueOp>(op, ctx)
                && op.deref(ctx).get_num_operands() == 2
                && op.deref(ctx).get_num_results() == 1
            {
                let base = op.deref(ctx).get_operand(ctx, 0);
                let fv = resolve(&alias, op.deref(ctx).get_operand(ctx, 1));
                let path: Vec<u32> = ins.indices(ctx).into_iter().collect();
                let mut fs = agg_alias.get(&base).cloned().unwrap_or_default();
                fs.retain(|(p, _)| !paths_overlap(p, &path));
                if is_ptr(ctx, fv) && s.fresh_alloc.contains(&fv) && fs.len() < MAX_AGG_FIELDS {
                    fs.push((path, fv));
                }
                if !fs.is_empty() {
                    agg_alias.insert(op.deref(ctx).get_result(ctx, 0), fs);
                }
                continue;
            }
            if let Some(ex) = Operation::get_op::<ExtractValueOp>(op, ctx)
                && op.deref(ctx).get_num_operands() == 1
                && op.deref(ctx).get_num_results() == 1
            {
                let r = op.deref(ctx).get_result(ctx, 0);
                let agg = op.deref(ctx).get_operand(ctx, 0);
                let path: Vec<u32> = ex.indices(ctx).into_iter().collect();
                if is_ptr(ctx, r)
                    && let Some(fs) = agg_alias.get(&agg)
                    && let Some((_, src)) = fs.iter().find(|(p, _)| p.as_slice() == path.as_slice())
                {
                    let root = resolve(&alias, *src);
                    if root != r
                        && root.get_type(ctx) == r.get_type(ctx)
                        && val_dominates(ctx, cfg, root, bi)
                    {
                        alias.insert(r, root);
                        repls.push((op, r, root));
                    }
                }
                continue;
            }
        }
        // Propagate aggregate aliases across sole-pred `BrOp`.
        if let Some(term) = cfg.blocks[bi].deref(ctx).get_tail()
            && Operation::is_op::<BrOp>(term, ctx)
        {
            let dst = term.deref(ctx).get_successor(ctx, 0);
            if let Some(&di) = cfg.blk_idx.get(&dst)
                && cfg.preds[di].len() == 1
                && cfg.preds[di][0] == bi
            {
                let args: Vec<Value> = term.deref(ctx).operands(ctx).collect();
                let params: Vec<Value> = dst.deref(ctx).arguments(ctx).collect();
                for (p, a) in params.into_iter().zip(args) {
                    if let Some(fs) = agg_alias.get(&a).cloned() {
                        agg_alias.insert(p, fs);
                    }
                    if let Some(&src) = alias.get(&a) {
                        alias.insert(p, src);
                    }
                }
            }
        }
        aslots_out[bi] = aslots;
    }

    let mut erased = FxHashSet::default();
    for (op, r, root) in repls {
        r.replace_all_uses_with(ctx, &root);
        Operation::erase(op, ctx);
        erased.insert(op);
    }
    erased
}

/// Erase dead `StoreOp`s into non-escaping local allocas when no reachable
/// `LoadOp` from the same alloca can observe the stored value.
/// (Turns write-only carrier slots left behind by SCCP/forwarding — e.g.
/// `Vec.ptr` or `Result::Ok` payload — into dead code so `h2s` no longer sees
/// a stored-pointer escape.)
fn erase_dead_alloca_stores(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    let alloca_ops = crate::sroa::allocas(ctx, f);
    if alloca_ops.is_empty() {
        return 0;
    }
    let bs = blocks(ctx, f);
    let mut blk_idx = FxHashMap::default();
    let mut op_blk = FxHashMap::default();
    let mut succs = vec![Vec::new(); bs.len()];
    let mut buf = Vec::new();
    for (bi, &b) in bs.iter().enumerate() {
        blk_idx.insert(b, bi);
        ops_into(ctx, b, &mut buf);
        for &op in &buf {
            op_blk.insert(op, bi);
            if let Some(&(lpad, _)) = st.invokes.get(op) {
                succs[bi].push(lpad);
            }
        }
        if let Some(term) = b.deref(ctx).get_tail() {
            for s in term.deref(ctx).successors(ctx) {
                succs[bi].push(s);
            }
        }
    }
    let mut succ_idx = vec![Vec::new(); bs.len()];
    for (bi, ss) in succs.into_iter().enumerate() {
        for s in ss {
            if let Some(&si) = blk_idx.get(&s) {
                succ_idx[bi].push(si);
            }
        }
    }

    let mut to_erase: Vec<Ptr<Operation>> = Vec::new();
    for aop in alloca_ops {
        let slot = aop.deref(ctx).get_result(ctx, 0);
        if !st.allocas.contains(slot) {
            continue;
        }
        let slot_sz = st.allocas.get(slot).map(|&(sz, _)| sz);
        let val_byte_sz = |ctx: &Context, ty: TypeHandle| -> Option<u64> {
            match classify(ctx, ty) {
                TyK::Int(w) if (1..=128).contains(&w) => Some(((w + 7) / 8) as u64),
                TyK::Ptr => Some(st.target.ptr_bytes()),
                _ => None,
            }
        };
        let ranges_overlap = |a: (u64, u64), b: (u64, u64)| -> bool {
            a.0 < b.0.saturating_add(b.1) && b.0 < a.0.saturating_add(a.1)
        };
        // Collect transitive zero/const-offset GEPs and verify no escapes.
        let mut addrs: Vec<(Value, Option<u64>)> = vec![(slot, Some(0))];
        let mut addr_off: FxHashMap<Value, Option<u64>> = FxHashMap::default();
        addr_off.insert(slot, Some(0));
        let mut stores: Vec<(Ptr<Operation>, usize, Option<(u64, u64)>)> = Vec::new();
        let mut loads: Vec<(Ptr<Operation>, usize, Option<(u64, u64)>)> = Vec::new();
        let mut load_blks: FxHashSet<usize> = FxHashSet::default();
        let mut life_ops: FxHashMap<usize, FxHashSet<Ptr<Operation>>> = FxHashMap::default();
        let mut ok = true;
        while let Some((v, voff)) = addrs.pop() {
            for u in v.uses_iter(ctx) {
                let uo = u.user_op();
                let uidx = u.find_index(ctx);
                let Some(&ubi) = op_blk.get(&uo) else {
                    ok = false;
                    break;
                };
                if st.volatile.contains(uo) || st.rmw.contains(uo) {
                    ok = false;
                    break;
                }
                if Operation::is_op::<GetElementPtrOp>(uo, ctx) && uidx == 0 {
                    let r = uo.deref(ctx).get_result(ctx, 0);
                    let roff = voff
                        .zip(gep_offset(ctx, st, uo))
                        .and_then(|(b, d)| if d >= 0 { b.checked_add(d as u64) } else { None });
                    if let std::collections::hash_map::Entry::Vacant(e) = addr_off.entry(r) {
                        e.insert(roff);
                        addrs.push((r, roff));
                    }
                } else if Operation::is_op::<StoreOp>(uo, ctx) && uidx == 1 {
                    let rng = voff.zip(val_byte_sz(ctx, uo.deref(ctx).get_operand(ctx, 0).get_type(ctx)));
                    stores.push((uo, ubi, rng));
                } else if Operation::is_op::<LoadOp>(uo, ctx) && uidx == 0 {
                    let rng = voff.zip(val_byte_sz(ctx, uo.deref(ctx).get_result(ctx, 0).get_type(ctx)));
                    loads.push((uo, ubi, rng));
                    load_blks.insert(ubi);
                } else if Operation::is_op::<CallIntrinsicOp>(uo, ctx)
                    && matches!(
                        intrinsic(st, uo),
                        Some("llvm.lifetime.start" | "llvm.lifetime.end")
                    )
                    && uidx == 1
                {
                    if v == slot {
                        life_ops.entry(ubi).or_default().insert(uo);
                    }
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
        }
        if !ok || stores.is_empty() {
            continue;
        }
        if loads.is_empty() {
            for (sop, _, _) in stores {
                to_erase.push(sop);
            }
            continue;
        }
        // Check exact per-byte-range deadness first (disjoint struct fields):
        // if no load in the entire function overlaps a store's byte range,
        // the store is dead regardless of CFG size.
        let mut live_stores: Vec<(Ptr<Operation>, usize, Option<(u64, u64)>)> = Vec::new();
        for (sop, sbi, srng) in stores {
            let any_overlap = match srng {
                Some(sr) => loads.iter().any(|&(_, _, lrng)| match lrng {
                    Some(lr) => ranges_overlap(sr, lr),
                    None => true,
                }),
                None => true,
            };
            if !any_overlap {
                to_erase.push(sop);
            } else {
                live_stores.push((sop, sbi, srng));
            }
        }
        if live_stores.is_empty() {
            continue;
        }
        // Only check cross-block reachability when there are few loads/blocks
        // to stay strictly linear on giant functions.
        if bs.len() > 256 || live_stores.len() > 32 {
            continue;
        }
        let load_map: FxHashMap<Ptr<Operation>, Option<(u64, u64)>> =
            loads.iter().map(|&(op, _, r)| (op, r)).collect();
        let store_map: FxHashMap<Ptr<Operation>, Option<(u64, u64)>> =
            live_stores.iter().map(|&(op, _, r)| (op, r)).collect();
        for (sop, sbi, srng) in live_stores {
            let is_overlapping_load = |op: Ptr<Operation>| -> bool {
                let Some(&lrng) = load_map.get(&op) else {
                    return false;
                };
                match (srng, lrng) {
                    (Some(sr), Some(lr)) => ranges_overlap(sr, lr),
                    _ => true,
                }
            };
            let is_killing_op = |op: Ptr<Operation>, bi: usize| -> bool {
                if life_ops.get(&bi).is_some_and(|ls| ls.contains(&op)) {
                    return true;
                }
                if let Some(&krng) = store_map.get(&op) {
                    if let (Some(sr), Some(kr)) = (srng, krng) {
                        return kr.0 <= sr.0 && sr.0.saturating_add(sr.1) <= kr.0.saturating_add(kr.1);
                    }
                    if srng.is_none()
                        && let Some(ssz) = slot_sz
                        && ssz > 0
                        && krng == Some((0, ssz))
                    {
                        return true;
                    }
                }
                false
            };
            // Scan ops strictly after `sop` in `sbi`.
            let mut can_load = false;
            let mut killed_in_blk = false;
            if load_blks.contains(&sbi) || life_ops.contains_key(&sbi) || store_map.len() > 1 {
                let mut ops = Vec::new();
                ops_into(ctx, bs[sbi], &mut ops);
                let mut after = false;
                for op in ops {
                    if op == sop {
                        after = true;
                        continue;
                    }
                    if !after {
                        continue;
                    }
                    if is_overlapping_load(op) {
                        can_load = true;
                        break;
                    }
                    if is_killing_op(op, sbi) {
                        killed_in_blk = true;
                        break;
                    }
                }
            }
            if can_load {
                continue;
            }
            if killed_in_blk {
                to_erase.push(sop);
                continue;
            }
            let mut visited = FxHashSet::default();
            let mut stack = succ_idx[sbi].clone();
            while let Some(bi) = stack.pop() {
                if !visited.insert(bi) {
                    continue;
                }
                let mut ops = Vec::new();
                ops_into(ctx, bs[bi], &mut ops);
                let mut killed = false;
                for op in ops {
                    if is_overlapping_load(op) {
                        can_load = true;
                        break;
                    }
                    if is_killing_op(op, bi) {
                        killed = true;
                        break;
                    }
                }
                if can_load {
                    break;
                }
                if killed {
                    continue;
                }
                stack.extend_from_slice(&succ_idx[bi]);
            }
            if !can_load {
                to_erase.push(sop);
            }
        }
    }
    let n = to_erase.len();
    for op in to_erase {
        Operation::erase(op, ctx);
    }
    n
}

/// Run SCCP + correlated pure-phi-cond edge threading on a single function.
/// Returns the number of rewrites (constants materialized, branches folded,
/// edges threaded).
pub fn run_fn(ctx: &mut Context, st: &mut State, f: Ptr<Operation>) -> usize {
    let ptr_bits = st.target.ptr_bits;
    let pure = crate::cleanup::Pure::new();
    let mut total = 0usize;
    for round_idx in 0..MAX_OUTER_ROUNDS {
        if round_idx == 0 && st.dbg.is_none() {
            let cleaned = crate::cleanup::clean_fn(ctx, st, &pure, f);
            total += cleaned.blocks;
        }
        let Some(mut cfg) = FnCfg::build(ctx, st, f) else {
            break;
        };
        cfg.populate_edge_facts(ctx, st);
        cfg.populate_lockstep(ctx, st);
        let s = solve_sccp(ctx, st, &cfg, ptr_bits);
        let mut round = 0usize;
        let erased = forward_fresh_allocs(ctx, st, &cfg, &s);
        round += erased.len();
        let mat = materialize_consts(ctx, st, &cfg, &s, &erased);
        round += mat;
        let folded = fold_dead_terms(ctx, st, &cfg, &s);
        round += folded;
        let threaded = if round == 0 {
            thread_pure_cond_blocks(ctx, st, &cfg, &s, ptr_bits)
        } else {
            0
        };
        round += threaded;
        if folded > 0 || threaded > 0 || s.exec_blks.iter().any(|&e| !e) {
            let bs = blocks(ctx, f);
            let before = bs.len();
            let om: FxHashMap<_, _> =
                bs.iter().map(|&b| (b, b.deref(ctx).collect_vec(ctx))).collect();
            crate::helpers::erase_unreachable(ctx, st, &bs, &|b| om[&b].clone());
            let after = blocks(ctx, f).len();
            if after < before {
                round += before - after;
            }
            if folded > 0 || threaded > 0 {
                let cleaned = crate::cleanup::clean_fn(ctx, st, &pure, f);
                round += cleaned.blocks;
            }
        }
        total += round;
        if round == 0 {
            break;
        }
    }
    if total > 0 && st.dbg.is_none() {
        let dse = erase_dead_alloca_stores(ctx, st, f);
        if dse > 0 {
            total += dse;
            let _ = crate::cleanup::clean_fn(ctx, st, &pure, f);
        }
    }
    total
}

/// Run SCCP on all optimizable functions in the module.
/// Gated by `PLIRON_IR_SCCP=1` (default-off).
pub fn run(ctx: &mut Context, st: &mut State) -> usize {
    if !pliron_cfg::env_is("PLIRON_IR_SCCP", "1") {
        return 0;
    }
    run_always(ctx, st)
}

pub fn run_always(ctx: &mut Context, st: &mut State) -> usize {
    let funcs: Vec<(String, Ptr<Operation>)> = st
        .funcs
        .iter()
        .filter(|(_, fi)| opt_body(ctx, st, fi.op))
        .map(|(n, fi)| (n.clone(), fi.op))
        .collect();
    let mut total = 0usize;
    let mut fns_changed = 0usize;
    for (name, f) in funcs {
        if !pliron_cfg::bisect_in("sccp", &crate::bisect_name(st, f)) {
            continue;
        }
        let n = run_fn(ctx, st, f);
        if n > 0 {
            tracing::debug!(target: "pliron::sccp", fn_name = %name, rewrites = n, "sccp folded");
            total += n;
            fns_changed += 1;
        }
    }
    if total > 0 {
        tracing::info!(target: "pliron::sccp", fns = fns_changed, rewrites = total, "sccp summary");
        domcheck::run(ctx, st, "sccp");
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptrfwd;
    use crate::sroa;
    use crate::state::FuncInfo;
    use pliron::builtin::op_interfaces::SymbolOpInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::irfmt::parsers::spaced;
    use pliron::parsable::parse_from_str;
    use pliron::printable::Printable;
    use pliron_llvm::attributes::ICmpPredicateAttr;
    use pliron_llvm::ops::{ConstantOp, FuncOp, ZeroOp};

    fn load_fn(src: &str) -> (Context, State, Ptr<Operation>) {
        let mut ctx = Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), &mut ctx, src)
            .expect("parse module");
        let mop = Operation::get_op::<ModuleOp>(m, &ctx)
            .unwrap()
            .get_operation();
        let mut st = State::default();
        let mut last_fn = None;
        for b in blocks(&ctx, mop) {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            for op in v {
                if let Some(fop) = Operation::get_op::<FuncOp>(op, &ctx) {
                    let sym = fop.get_symbol_name(&ctx).to_string();
                    let ty = fop.get_type(&ctx).into();
                    let nparams = fop
                        .get_entry_block(&ctx)
                        .map_or(0, |eb| eb.deref(&ctx).get_num_arguments());
                    st.ident_to_sym.insert(sym.clone(), sym.clone());
                    st.funcs.insert(
                        sym,
                        FuncInfo {
                            op,
                            ty,
                            linkage: cranelift_module::Linkage::Export,
                            exts: crate::state::Exts::default(),
                            no_inline: false,
                            always_inline: false,
                            inline_hint: false,
                            cold: false,
                            nounwind: false,
                            odr: false,
                            sret_ty: None,
                            frozen: vec![],
                            noalias: vec![],
                            nonnull: vec![],
                            ret_nonnull: 0,
                            nparams,
                            tail_cc: false,
                            target_features: 0,
                        },
                    );
                    last_fn = Some(op);
                }
            }
        }
        let f = last_fn.unwrap();
        let ptr_bytes = st.target.ptr_bytes();
        for b in blocks(&ctx, f) {
            let mut v = Vec::new();
            ops_into(&ctx, b, &mut v);
            for op in v {
                if Operation::is_op::<ZeroOp>(op, &ctx) {
                    st.consts
                        .insert(op.deref(&ctx).get_result(&ctx, 0), ConstVal::Zero);
                } else if let Some(cop) = Operation::get_op::<ConstantOp>(op, &ctx) {
                    let val = cop.get_value(&ctx);
                    if let Some(ia) =
                        val.as_any().downcast_ref::<pliron::builtin::attributes::IntegerAttr>()
                    {
                        let bits = ia.value().to_u128();
                        let cv = if bits == 0 {
                            ConstVal::Zero
                        } else {
                            ConstVal::Bits(bits)
                        };
                        st.consts.insert(op.deref(&ctx).get_result(&ctx, 0), cv);
                    }
                }
            }
        }
        for aop in sroa::allocas(&ctx, f) {
            let slot = aop.deref(&ctx).get_result(&ctx, 0);
            st.allocas.insert(slot, (ptr_bytes, ptr_bytes));
        }
        (ctx, st, f)
    }

    #[test]
    fn overflow_intrinsics_fold_exact() {
        assert_eq!(eval_overflow("llvm.umul.with.overflow", 64, 4, 4), (16, false));
        assert_eq!(
            eval_overflow("llvm.umul.with.overflow", 8, 16, 16),
            (0, true)
        );
        assert_eq!(
            eval_overflow("llvm.uadd.with.overflow", 8, 255, 1),
            (0, true)
        );
        assert_eq!(
            eval_overflow("llvm.usub.with.overflow", 8, 0, 1),
            (255, true)
        );
        assert_eq!(
            eval_overflow("llvm.sadd.with.overflow", 8, 127, 1),
            (128, true)
        );
        assert_eq!(
            eval_overflow("llvm.ssub.with.overflow", 8, 128, 1),
            (127, true)
        );
        assert_eq!(
            eval_overflow("llvm.smul.with.overflow", 8, 16, 8),
            (128, true)
        );
    }

    #[test]
    fn icmp_all_predicates_signed_and_unsigned() {
        use ICmpPredicateAttr as P;
        assert!(eval_icmp(P::EQ, 8, 5, 5));
        assert!(!eval_icmp(P::NE, 8, 5, 5));
        assert!(eval_icmp(P::ULT, 8, 5, 255));
        assert!(eval_icmp(P::SLT, 8, 255, 5));
        assert!(eval_icmp(P::ULE, 8, 5, 5));
        assert!(eval_icmp(P::SLE, 8, 255, 255));
        assert!(eval_icmp(P::UGT, 8, 255, 5));
        assert!(eval_icmp(P::SGT, 8, 5, 255));
        assert!(eval_icmp(P::UGE, 8, 255, 5));
        assert!(eval_icmp(P::SGE, 8, 5, 255));
    }

    #[test]
    fn sccp_folds_cap_len_grow_and_bounds_checks() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    cmp0 = llvm.icmp c0 <EQ> c4 : builtin.integer i1;
    llvm.cond_br if cmp0 ^grow() else ^ok1()
  ^grow():
    llvm.unreachable
  ^ok1():
    len1 = llvm.add c0, c1 <{nsw=false,nuw=false}>: builtin.integer i64;
    cmp1 = llvm.icmp len1 <EQ> c4 : builtin.integer i1;
    llvm.cond_br if cmp1 ^oom() else ^ret()
  ^oom():
    llvm.unreachable
  ^ret():
    llvm.return len1
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert!(n > 0, "expected SCCP to fold grow checks");
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("grow"), "grow block must die:\n{text}");
        assert!(!text.contains("oom"), "oom block must die:\n{text}");
        assert!(text.contains("llvm.return"), "return must survive:\n{text}");
    }

    #[test]
    fn sccp_threads_pure_null_phi_block_via_ptrtoint() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.zero : llvm.ptr (0);
    p2i0 = llvm.ptrtoint p to builtin.integer i64;
    is_null = llvm.icmp p2i0 <EQ> z : builtin.integer i1;
    llvm.cond_br if is_null ^null_arm() else ^nn_arm()
  ^null_arm():
    llvm.br ^join(nul)
  ^nn_arm():
    llvm.br ^join(p)
  ^join(phi: llvm.ptr (0)):
    p2i = llvm.ptrtoint phi to builtin.integer i64;
    eq = llvm.icmp p2i <EQ> z : builtin.integer i1;
    sel = llvm.select eq ? c1 : z : builtin.integer i64;
    tr = llvm.trunc sel to builtin.integer i1;
    llvm.cond_br if tr ^err() else ^ok()
  ^err():
    llvm.return z
  ^ok():
    llvm.return c1
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert!(n > 0, "expected threading");
        let text = f.disp(&ctx).to_string();
        assert!(
            !text.contains("join"),
            "pure join block must be threaded away:\n{text}"
        );
        assert!(
            text.contains("llvm.return z") && text.contains("llvm.return c1"),
            "both return arms must remain:\n{text}"
        );
    }

    #[test]
    fn sccp_loop_induction_stays_overdef() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i64) variadic = false> [] {
  ^entry(lim: builtin.integer i64):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    llvm.br ^loop(c0)
  ^loop(iv: builtin.integer i64):
    next = llvm.add iv, c1 <{nsw=false,nuw=false}>: builtin.integer i64;
    cond = llvm.icmp next <ULT> lim : builtin.integer i1;
    llvm.cond_br if cond ^loop(next) else ^exit()
  ^exit():
    llvm.return iv
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert_eq!(n, 0, "loop induction variable must stay Overdef");
    }

    #[test]
    fn scalar_m2r_plus_sccp_refuses_mutated_escaping_slot() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @mutate: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.store *slot <- c0;
    _c = llvm.call @mutate (slot) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    v = llvm.load slot : builtin.integer i64;
    cmp = llvm.icmp v <EQ> c4 : builtin.integer i1;
    llvm.cond_br if cmp ^grow() else ^ok()
  ^grow():
    llvm.return c1
  ^ok():
    llvm.return c0
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let pm = ptrfwd::run_with_mode(&mut ctx, &mut st, true);
        let sn = run_fn(&mut ctx, &mut st, f);
        assert_eq!(pm, 0, "escaping integer slot must not be promoted");
        assert_eq!(sn, 0, "branch reading mutated escaping slot must stay live");
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("grow") && text.contains("ok"));
    }

    #[test]
    fn ptrtoint_trunc_does_not_claim_nonzero() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    z8 = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.zero : llvm.ptr (0);
    is_null = llvm.icmp p <EQ> nul : builtin.integer i1;
    llvm.cond_br if is_null ^null_arm() else ^nn_arm()
  ^null_arm():
    llvm.br ^join(nul)
  ^nn_arm():
    llvm.br ^join(p)
  ^join(phi: llvm.ptr (0)):
    p2i8 = llvm.ptrtoint phi to builtin.integer i8;
    eq = llvm.icmp p2i8 <EQ> z8 : builtin.integer i1;
    llvm.cond_br if eq ^zero() else ^nz()
  ^zero():
    llvm.return z
  ^nz():
    llvm.return c1
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(
            text.contains("llvm.ptrtoint")
                && text.contains("llvm.cond_br if eq")
                && text.contains("zero")
                && text.contains("nz"),
            "truncating ptrtoint must keep the low-byte check live:\n{text}"
        );
    }

    #[test]
    fn thread_refuses_outside_use() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    cmp = llvm.icmp x <EQ> c0 : builtin.integer i1;
    llvm.cond_br if cmp ^a() else ^join(x)
  ^a():
    llvm.br ^join(c0)
  ^join(phi: builtin.integer i64):
    plus1 = llvm.add phi, c1 <{nsw=false,nuw=false}>: builtin.integer i64;
    eq = llvm.icmp plus1 <EQ> c1 : builtin.integer i1;
    llvm.cond_br if eq ^t() else ^e()
  ^t():
    llvm.return plus1
  ^e():
    llvm.return plus1
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert_eq!(n, 0, "must not thread across a block with outside op uses");
    }

    #[test]
    fn sccp_insert_extract_value_and_agg_meet() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i1, builtin.integer i64) variadic = false> [] {
  ^entry(cond: builtin.integer i1, x: builtin.integer i64):
    u = llvm.undef : llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>;
    c7 = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    c9 = llvm.constant <builtin.integer <9: i64>> : builtin.integer i64;
    llvm.cond_br if cond ^left() else ^right()
  ^left():
    a0 = llvm.insert_value u[0], c7 : llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>;
    a1 = llvm.insert_value a0[1], c9 : llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>;
    llvm.br ^join(a1)
  ^right():
    b0 = llvm.insert_value u[0], c7 : llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>;
    b1 = llvm.insert_value b0[1], x : llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>;
    llvm.br ^join(b1)
  ^join(agg: llvm.struct <{ builtin.integer i64, builtin.integer i64 } : Unpacked>):
    f0 = llvm.extract_value agg[0] : builtin.integer i64;
    f1 = llvm.extract_value agg[1] : builtin.integer i64;
    cmp = llvm.icmp f0 <EQ> c7 : builtin.integer i1;
    llvm.cond_br if cmp ^same() else ^diff()
  ^same():
    llvm.return f1
  ^diff():
    llvm.unreachable
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert!(n > 0, "expected agg field [0] constant to fold");
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("diff"), "diff block must die:\n{text}");
    }

    #[test]
    fn untracked_global_meets_null_as_overdef() {
        // Regression test for the `base64_crc` miscompile: an untracked value
        // (e.g. a module-level `AddressOfOp` / global pointer not in `st.consts`)
        // must evaluate to `Overdef`, NOT `Top`, otherwise `meet(Null, global)`
        // collapses to `Null` and deletes the live branch.
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i1) variadic = false> [] {
  ^entry(cond: builtin.integer i1):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.zero : llvm.ptr (0);
    g = llvm.mlir.addressof @sym : llvm.ptr (0);
    llvm.cond_br if cond ^a() else ^b()
  ^a():
    llvm.br ^join(nul)
  ^b():
    llvm.br ^join(g)
  ^join(p: llvm.ptr (0)):
    pi = llvm.ptrtoint p to builtin.integer i64;
    eq = llvm.icmp pi <EQ> z : builtin.integer i1;
    llvm.cond_br if eq ^is_null() else ^is_live()
  ^is_null():
    llvm.return z
  ^is_live():
    llvm.return c1
  }
}"#;
        // Build programmatically with a non-local value if `addressof` syntax differs.
        let _ = src;
        let base_src = r#"builtin.module @m {
^block_0_0():
  llvm.func @get_ptr: llvm.func <llvm.ptr (0) () variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i1) variadic = false> [] {
  ^entry(cond: builtin.integer i1):
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    nul = llvm.zero : llvm.ptr (0);
    g = llvm.call @get_ptr () : llvm.func <llvm.ptr (0) () variadic = false>;
    llvm.cond_br if cond ^a() else ^b()
  ^a():
    llvm.br ^join(nul)
  ^b():
    llvm.br ^join(g)
  ^join(p: llvm.ptr (0)):
    pi = llvm.ptrtoint p to builtin.integer i64;
    eq = llvm.icmp pi <EQ> z : builtin.integer i1;
    llvm.cond_br if eq ^is_null() else ^is_live()
  ^is_null():
    llvm.return z
  ^is_live():
    llvm.return c1
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(base_src);
        let cfg = FnCfg::build(&ctx, &st, f).unwrap();
        let mut s = SccpState::new(cfg.blocks.len());
        // Simulate a module-level value not present in `s.vals` or `st.consts`
        // (even while `exec_blks[0]` is true).
        s.exec_blks[0] = true;
        let entry_ops = &cfg.blk_ops[0];
        let g_val = entry_ops[3].deref(&ctx).get_result(&ctx, 0);
        let gl = s.get_global(&ctx, &st, &cfg, g_val);
        assert_eq!(gl, Lat::Overdef, "untracked executed/global op must be Overdef");
        assert_eq!(meet(&Lat::Null, &gl), Lat::Overdef);
        // Also verify full pass preserves both arms.
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(
            text.contains("is_null") && text.contains("is_live"),
            "both arms must survive meet(Null, untracked_ptr):\n{text}"
        );
    }

    #[test]
    fn mem_byte_range_overlap_and_disjoint_fields() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    c8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    c42 = llvm.constant <builtin.integer <42: i64>> : builtin.integer i64;
    b9 = llvm.constant <builtin.integer <9: i8>> : builtin.integer i8;
    s = llvm.alloca [llvm.array [16 x builtin.integer i8] x c1] : llvm.ptr (0);
    p4 = llvm.gep <builtin.integer i8> (s, c4)[OperandIdx(1)] : llvm.ptr (0);
    p8 = llvm.gep <builtin.integer i8> (s, c8)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *s <- c42;
    llvm.store *p8 <- c4;
    llvm.store *p4 <- b9;
    v0 = llvm.load s : builtin.integer i64;
    v8 = llvm.load p8 : builtin.integer i64;
    cmp0 = llvm.icmp v0 <EQ> c42 : builtin.integer i1;
    cmp8 = llvm.icmp v8 <EQ> c4 : builtin.integer i1;
    llvm.cond_br if cmp0 ^t0() else ^f0()
  ^t0():
    llvm.cond_br if cmp8 ^t8() else ^f8()
  ^f0():
    llvm.return c1
  ^t8():
    llvm.return v8
  ^f8():
    llvm.unreachable
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (16, 8));
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        // Partial overwrite at +4 must keep the +0 load check (`f0`) live.
        assert!(text.contains("f0"), "overlapping store at +4 must invalidate +0:\n{text}");
        // Disjoint field at +8 must still fold to 4, killing `f8`.
        assert!(!text.contains("f8"), "disjoint store at +8 must survive:\n{text}");
    }

    #[test]
    fn unknown_store_clears_alloca_mem_facts() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (llvm.ptr (0)) variadic = false> [] {
  ^entry(ext: llvm.ptr (0)):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    s = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.store *s <- c0;
    llvm.store *ext <- c4;
    v = llvm.load s : builtin.integer i64;
    cmp = llvm.icmp v <EQ> c4 : builtin.integer i1;
    llvm.cond_br if cmp ^yes() else ^no()
  ^yes():
    llvm.return c1
  ^no():
    llvm.return c0
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert_eq!(n, 0, "unknown store must clear alloca mem facts");
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("yes") && text.contains("no"));
    }

    #[test]
    fn erase_dead_alloca_stores_keeps_reachable_load() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i1) variadic = false> [] {
  ^entry(cond: builtin.integer i1):
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c5 = llvm.constant <builtin.integer <5: i64>> : builtin.integer i64;
    c9 = llvm.constant <builtin.integer <9: i64>> : builtin.integer i64;
    s = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.cond_br if cond ^dead() else ^live()
  ^dead():
    llvm.store *s <- c9;
    llvm.return c1
  ^live():
    llvm.store *s <- c5;
    v = llvm.load s : builtin.integer i64;
    llvm.return v
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let erased = erase_dead_alloca_stores(&mut ctx, &mut st, f);
        assert_eq!(erased, 1, "only dead branch store must be erased");
        let text = f.disp(&ctx).to_string();
        assert!(
            !text.contains("<- c9"),
            "dead store must be erased:\n{text}"
        );
        assert!(
            text.contains("llvm.store") && text.contains("<- c5"),
            "live store must remain:\n{text}"
        );
    }

    #[test]
    fn ptrtoint_gep_diff_and_udiv_fold() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (llvm.ptr (0)) variadic = false> [] {
  ^entry(p: llvm.ptr (0)):
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    e = llvm.gep <builtin.integer i8> (p, c4)[OperandIdx(1)] : llvm.ptr (0);
    ie = llvm.ptrtoint e to builtin.integer i64;
    ip = llvm.ptrtoint p to builtin.integer i64;
    d = llvm.sub ie, ip <{nsw=false,nuw=true}> : builtin.integer i64;
    q = llvm.udiv d, c1 : builtin.integer i64;
    llvm.return q
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let n = run_fn(&mut ctx, &mut st, f);
        assert!(n > 0, "expected ptrtoint(gep(p,4))-ptrtoint(p) to fold");
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("llvm.udiv"), "udiv should fold:\n{text}");
        assert!(!text.contains("llvm.sub"), "sub should fold:\n{text}");
    }

    #[test]
    fn div_rem_edge_cases_stay_overdef() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i8 () variadic = false> [] {
  ^entry():
    c0 = llvm.constant <builtin.integer <0: i8>> : builtin.integer i8;
    c1 = llvm.constant <builtin.integer <1: i8>> : builtin.integer i8;
    smin = llvm.constant <builtin.integer <-128: i8>> : builtin.integer i8;
    neg1 = llvm.constant <builtin.integer <-1: i8>> : builtin.integer i8;
    a = llvm.udiv c1, c0 : builtin.integer i8;
    b = llvm.urem c1, c0 : builtin.integer i8;
    c = llvm.sdiv smin, neg1 : builtin.integer i8;
    d = llvm.srem smin, neg1 : builtin.integer i8;
    t1 = llvm.add a, b <{nsw=false,nuw=false}> : builtin.integer i8;
    t2 = llvm.add c, d <{nsw=false,nuw=false}> : builtin.integer i8;
    r = llvm.add t1, t2 <{nsw=false,nuw=false}> : builtin.integer i8;
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("llvm.udiv"), "div-by-0 must not fold:\n{text}");
        assert!(text.contains("llvm.urem"), "rem-by-0 must not fold:\n{text}");
        assert!(text.contains("llvm.sdiv"), "INT_MIN/-1 must not fold:\n{text}");
        assert!(text.contains("llvm.srem"), "INT_MIN%-1 must not fold:\n{text}");
    }

    #[test]
    fn loop_lockstep_kills_unreachable_grow_branch() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @grow: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i64) variadic = false> [] {
  ^entry(slen: builtin.integer i64):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    cap_slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    lt4 = llvm.icmp slen <ULT> c4 : builtin.integer i1;
    llvm.cond_br if lt4 ^small() else ^big()
  ^small():
    llvm.br ^have_n(slen)
  ^big():
    llvm.br ^have_n(c4)
  ^have_n(n: builtin.integer i64):
    llvm.store *cap_slot <- c4;
    llvm.br ^hdr(c0, c0)
  ^hdr(i: builtin.integer i64, len: builtin.integer i64):
    cond = llvm.icmp n <UGT> i : builtin.integer i1;
    llvm.cond_br if cond ^body() else ^exit()
  ^body():
    ni = llvm.add i, c1 <{nsw=false,nuw=true}> : builtin.integer i64;
    cap = llvm.load cap_slot : builtin.integer i64;
    need_grow = llvm.icmp len <EQ> cap : builtin.integer i1;
    llvm.cond_br if need_grow ^do_grow() else ^no_grow()
  ^do_grow():
    _g = llvm.call @grow (cap_slot) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.br ^no_grow()
  ^no_grow():
    nlen = llvm.add len, c1 <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.br ^hdr(ni, nlen)
  ^exit():
    llvm.return len
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (8, 8));
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("do_grow"), "unreachable grow branch must die:\n{text}");
        assert!(!text.contains("@grow"), "grow call must be erased:\n{text}");
    }

    #[test]
    fn loop_non_lockstep_keeps_grow_branch() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @grow: llvm.func <llvm.void (llvm.ptr (0)) variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i64) variadic = false> [] {
  ^entry(slen: builtin.integer i64):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c2 = llvm.constant <builtin.integer <2: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    cap_slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    lt4 = llvm.icmp slen <ULT> c4 : builtin.integer i1;
    llvm.cond_br if lt4 ^small() else ^big()
  ^small():
    llvm.br ^have_n(slen)
  ^big():
    llvm.br ^have_n(c4)
  ^have_n(n: builtin.integer i64):
    llvm.store *cap_slot <- c4;
    llvm.br ^hdr(c0, c0)
  ^hdr(i: builtin.integer i64, len: builtin.integer i64):
    cond = llvm.icmp n <UGT> i : builtin.integer i1;
    llvm.cond_br if cond ^body() else ^exit()
  ^body():
    ni = llvm.add i, c1 <{nsw=false,nuw=true}> : builtin.integer i64;
    cap = llvm.load cap_slot : builtin.integer i64;
    need_grow = llvm.icmp len <EQ> cap : builtin.integer i1;
    llvm.cond_br if need_grow ^do_grow() else ^no_grow()
  ^do_grow():
    _g = llvm.call @grow (cap_slot) : llvm.func <llvm.void (llvm.ptr (0)) variadic = false>;
    llvm.br ^no_grow()
  ^no_grow():
    nlen = llvm.add len, c2 <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.br ^hdr(ni, nlen)
  ^exit():
    llvm.return len
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (8, 8));
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("@grow"), "non-lockstep len+=2 must KEEP grow branch:\n{text}");
    }

    #[test]
    fn loop_backedge_mutation_widens_cap() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i64) variadic = false> [] {
  ^entry(n: builtin.integer i64):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    c5 = llvm.constant <builtin.integer <5: i64>> : builtin.integer i64;
    cap_slot = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.store *cap_slot <- c4;
    llvm.br ^hdr(c0)
  ^hdr(i: builtin.integer i64):
    cap = llvm.load cap_slot : builtin.integer i64;
    eq = llvm.icmp cap <EQ> c4 : builtin.integer i1;
    llvm.cond_br if eq ^t() else ^fblk()
  ^t():
    llvm.store *cap_slot <- c5;
    ni = llvm.add i, c1 <{nsw=false,nuw=false}> : builtin.integer i64;
    again = llvm.icmp ni <ULT> n : builtin.integer i1;
    llvm.cond_br if again ^hdr(ni) else ^exit(cap)
  ^fblk():
    llvm.return cap
  ^exit(r: builtin.integer i64):
    llvm.return r
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (8, 8));
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("fblk"), "backedge store *cap=5 must keep else branch live:\n{text}");
    }

    #[test]
    fn loop_variant_bound_does_not_prove_inductive() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c4 = llvm.constant <builtin.integer <4: i64>> : builtin.integer i64;
    llvm.br ^hdr(c0)
  ^hdr(i: builtin.integer i64):
    u = llvm.add i, c1 <{nsw=false,nuw=false}> : builtin.integer i64;
    lt = llvm.icmp i <ULT> u : builtin.integer i1;
    llvm.cond_br if lt ^body() else ^exit()
  ^body():
    eq4 = llvm.icmp i <EQ> c4 : builtin.integer i1;
    llvm.cond_br if eq4 ^hit() else ^cont()
  ^hit():
    llvm.return c1
  ^cont():
    llvm.br ^hdr(u)
  ^exit():
    llvm.return c0
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("hit"), "loop-variant bound must not kill i==4:\n{text}");
    }

    #[test]
    fn loop_ne_guard_init_gt_bound_does_not_prove_lt() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c2 = llvm.constant <builtin.integer <2: i64>> : builtin.integer i64;
    c5 = llvm.constant <builtin.integer <5: i64>> : builtin.integer i64;
    c7 = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    llvm.br ^hdr(c5)
  ^hdr(i: builtin.integer i64):
    ne = llvm.icmp i <NE> c2 : builtin.integer i1;
    llvm.cond_br if ne ^body() else ^exit()
  ^body():
    eq7 = llvm.icmp i <EQ> c7 : builtin.integer i1;
    llvm.cond_br if eq7 ^hit() else ^cont()
  ^hit():
    llvm.return c1
  ^cont():
    ni = llvm.add i, c1 <{nsw=false,nuw=false}> : builtin.integer i64;
    llvm.br ^hdr(ni)
  ^exit():
    llvm.return c0
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let _ = run_fn(&mut ctx, &mut st, f);
        let text = f.disp(&ctx).to_string();
        assert!(text.contains("hit"), "ne guard with init=5 > U=2 must not kill i==7:\n{text}");
    }

    #[test]
    fn erase_dead_alloca_stores_per_byte_range_field() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64 () variadic = false> [] {
  ^entry():
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c8 = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    c16 = llvm.constant <builtin.integer <16: i64>> : builtin.integer i64;
    c42 = llvm.constant <builtin.integer <42: i64>> : builtin.integer i64;
    c99 = llvm.constant <builtin.integer <99: i64>> : builtin.integer i64;
    s = llvm.alloca [llvm.array [24 x builtin.integer i8] x c1] : llvm.ptr (0);
    p8 = llvm.gep <builtin.integer i8> (s, c8)[OperandIdx(1)] : llvm.ptr (0);
    p16 = llvm.gep <builtin.integer i8> (s, c16)[OperandIdx(1)] : llvm.ptr (0);
    llvm.store *p8 <- c99;
    llvm.store *p16 <- c42;
    v = llvm.load p16 : builtin.integer i64;
    llvm.return v
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (24, 8));
        let erased = erase_dead_alloca_stores(&mut ctx, &mut st, f);
        assert_eq!(erased, 1, "only disjoint +8 store must be erased");
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("<- c99"), "dead +8 store must be erased:\n{text}");
        assert!(text.contains("<- c42"), "live +16 store must stay:\n{text}");
    }

    #[test]
    fn erase_dead_alloca_stores_loop_killed_by_covering_store() {
        let src = r#"builtin.module @m {
^block_0_0():
  llvm.func @oom: llvm.func <llvm.void (builtin.integer i64) variadic = false> [];
  llvm.func @f: llvm.func <builtin.integer i64 (builtin.integer i1) variadic = false> [] {
  ^entry(cond: builtin.integer i1):
    c0 = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    c1 = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    c77 = llvm.constant <builtin.integer <77: i64>> : builtin.integer i64;
    s = llvm.alloca [llvm.array [8 x builtin.integer i8] x c1] : llvm.ptr (0);
    llvm.br ^lp()
  ^lp():
    llvm.cond_br if cond ^err() else ^ok()
  ^err():
    llvm.store *s <- c1;
    ev = llvm.load s : builtin.integer i64;
    _o = llvm.call @oom (ev) : llvm.func <llvm.void (builtin.integer i64) variadic = false>;
    llvm.return c0
  ^ok():
    llvm.store *s <- c77;
    llvm.br ^lp()
  }
}"#;
        let (mut ctx, mut st, f) = load_fn(src);
        let s_op = sroa::allocas(&ctx, f)[0];
        st.allocas.insert(s_op.deref(&ctx).get_result(&ctx, 0), (8, 8));
        let erased = erase_dead_alloca_stores(&mut ctx, &mut st, f);
        assert_eq!(erased, 1, "dead OK-path store killed by err covering store must be erased");
        let text = f.disp(&ctx).to_string();
        assert!(!text.contains("<- c77"), "killed store must be erased:\n{text}");
        assert!(text.contains("<- c1"), "live err store must stay:\n{text}");
    }
}
