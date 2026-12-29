//! Split elementwise LLVM vector ops into per-lane scalar ops. The rustc
//! backend emits SIMD through `pliron.v*` intrinsics, so the lowerer's
//! plain-op paths (casts, fcmp, fp ops) are scalar-only; producers that
//! use `<N x T>` ops directly (CubeCL) go through here first. Lanes are
//! extract/insertelement with constant indices, which lower to lane moves.

use pliron::builtin::attributes::{IntegerAttr, StringAttr};
use pliron::builtin::types::{BF16Type, FP16Type, FP32Type, FP64Type, IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::irbuild::cloning::{IrMapping, clone_operation};
use pliron::irbuild::listener::DummyListener;
use pliron::irbuild::rewriter::IRRewriter;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::utils::apint::APInt;
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::*;
use pliron_llvm::attributes::{FCmpPredicateAttr, ICmpPredicateAttr};
use pliron_llvm::types::{FuncType, VectorType, VectorTypeKind};
use cranelift_codegen::ir::types as clt;

fn vec_of(ctx: &Context, t: TypeHandle) -> Option<(TypeHandle, u32)> {
    t.deref(ctx)
        .downcast_ref::<VectorType>()
        .map(|v| (v.elem_type(), v.num_elements()))
}

fn elementwise(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    if any!(
        AddOp, SubOp, MulOp, UDivOp, SDivOp, URemOp, SRemOp, AndOp, OrOp, XorOp, ShlOp, LShrOp,
        AShrOp, FAddOp, FSubOp, FMulOp, FDivOp, FRemOp, FNegOp, ICmpOp, FCmpOp, TruncOp, ZExtOp,
        SExtOp, FPTruncOp, FPExtOp, FPToUIOp, FPToSIOp, UIToFPOp, SIToFPOp, SelectOp, FreezeOp
    ) {
        return true;
    }
    if let Some(c) = Operation::get_op::<CallIntrinsicOp>(op, ctx) {
        let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
        // `pliron.v*` (see `vselect_fuse`) are lowered per native leaf.
        if n.starts_with("pliron.v") {
            return false;
        }
        return ![
            "reduce",
            "masked",
            "vector.",
            "shuffle",
            "experimental",
            "lifetime",
        ]
        .iter()
        .any(|k| n.contains(k));
    }
    false
}

/// Ops the lowerer applies per native SIMD leaf, when every vector they touch
/// is all 128-bit SIMD leaves (`types::leaves`); splitting those would only
/// lose SIMD. 64-bit vectors (`f32x2`) stay split: x64 mis-lowers some of them.
fn vselect_mask_on() -> bool {
    std::env::var("PLIRON_VSELECT_MASK").as_deref() != Ok("0")
}

fn native_leafwise(ctx: &Context, op: Ptr<Operation>) -> bool {
    if !crate::types::WIDE_SIMD.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let o = op.deref(ctx);
    let tys: Vec<_> = o
        .operands(ctx)
        .chain([o.get_result(ctx, 0)])
        .map(|v| v.get_type(ctx))
        .collect();
    let bfv = tys
        .iter()
        .filter(|&&t| vec_of(ctx, t).is_some_and(|(e, _)| is_bf16(ctx, e)))
        .count();
    // bf16 vector leaves are i16 bit patterns: only the f32 casts are native.
    let cast = Operation::get_op::<FPExtOp>(op, ctx).is_some()
        || Operation::get_op::<FPTruncOp>(op, ctx).is_some();
    // Packed f16 vectors (wide f32 twins): likewise only the casts are native.
    let hfv = tys
        .iter()
        .filter(|&&t| {
            vec_of(ctx, t).is_some_and(|(e, _)| e.deref(ctx).is::<FP16Type>())
                && simd_leaves(ctx, t)
        })
        .count();
    let scalar_vselect = vselect_mask_on()
        && Operation::get_op::<SelectOp>(op, ctx).is_some()
        && vec_of(ctx, tys[0]).is_none()
        && tys.len() >= 3
        && vec_of(ctx, tys[1]).is_some();
    let ok = if scalar_vselect {
        true
    } else if bfv + hfv == 0 {
        leafwise_kind(ctx, op)
    } else if cast && hfv == 1 {
        let sl = crate::types::leaves(ctx, tys[0]);
        let dl = crate::types::leaves(ctx, tys[1]);
        sl.len() == dl.len()
            || (Operation::get_op::<FPExtOp>(op, ctx).is_some()
                && sl.len() * 2 == dl.len()
                && matches!(sl[0].1, clt::F16X8 | clt::F16X32))
            || (Operation::get_op::<FPTruncOp>(op, ctx).is_some()
                && sl.len() == dl.len() * 2
                && matches!(dl[0].1, clt::F16X8 | clt::F16X32))
    } else if cast && bfv == 1 {
        let sl = crate::types::leaves(ctx, tys[0]);
        let dl = crate::types::leaves(ctx, tys[1]);
        (sl.len() == dl.len()
            && (matches!(sl[0].1, clt::F16X4 | clt::F16X8 | clt::F16X16)
                || matches!(dl[0].1, clt::F16X4 | clt::F16X8 | clt::F16X16)))
            || (Operation::get_op::<FPExtOp>(op, ctx).is_some()
                && sl.len() * 2 == dl.len()
                && sl[0].1 == clt::I16X8
                && dl[0].1 == clt::F32X4)
            || (Operation::get_op::<FPTruncOp>(op, ctx).is_some()
                && sl.len() == dl.len() * 2
                && sl[0].1 == clt::F32X4
                && dl[0].1 == clt::I16X8)
    } else {
        bfv == 0 && native_f16() && f16_native_arith(ctx, op)
    };
    ok && tys.iter().all(|&t| simd_leaves(ctx, t))
}

fn simd_leaves(ctx: &Context, t: TypeHandle) -> bool {
    vec_of(ctx, t).is_none() || {
        let l = crate::types::leaves(ctx, t);
        // 64-bit leaves are admitted only where the vendored x64 lowering
        // really covers them (PLIRON 48): F32X2 packed-float ops + the
        // F16X4 packed-convert container (whose non-cast ops still split).
        !l.is_empty()
            && l.iter().all(|x| {
                x.1.is_vector()
                    && (x.1.bits() >= 128 || matches!(x.1, clt::F32X2 | clt::F16X4))
            })
    }
}

fn leafwise_kind(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    any!(
        AddOp, SubOp, MulOp, AndOp, OrOp, XorOp, FAddOp, FSubOp, FMulOp, FDivOp, FNegOp
    ) || Operation::get_op::<CallIntrinsicOp>(op, ctx).is_some_and(|c| {
        let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
        LEAFWISE_INTRINSICS.iter().any(|k| {
            n.strip_prefix(k)
                .is_some_and(|r| r.is_empty() || r.starts_with('.'))
                && (!matches!(
                    *k,
                    "llvm.minnum" | "llvm.maxnum" | "llvm.minimumnum" | "llvm.maximumnum"
                ) || crate::lower::fminmax_on())
        })
    })
}

/// bf16 vector arithmetic whose `<n x f32>` twin is all SIMD leaves: promote
/// the whole vector so only the (cheap, bitwise) casts are split per lane.
fn bf16_vec_promotable(ctx: &mut Context, op: Ptr<Operation>) -> bool {
    // With native bf16 casts, lane building also moves to the f32 twin (like f16).
    let lane_op = crate::types::NATIVE_BF16.load(std::sync::atomic::Ordering::Relaxed)
        && (Operation::get_op::<InsertElementOp>(op, ctx).is_some()
            || Operation::get_op::<ShuffleVectorOp>(op, ctx).is_some());
    if !crate::types::WIDE_SIMD.load(std::sync::atomic::Ordering::Relaxed)
        || op.deref(ctx).get_num_results() != 1
        || !(lane_op || leafwise_kind(ctx, op))
    {
        return false;
    }
    let t = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
    match vec_of(ctx, t) {
        Some((e, n)) if is_bf16(ctx, e) => {
            if lane_op {
                let f32t: TypeHandle = FP32Type::get(ctx).into();
                return crate::types::wide_f32_candidate(ctx, f32t, n as u64);
            }
            let w = widen_bf16(ctx, t);
            simd_leaves(ctx, w)
        }
        _ => false,
    }
}

/// Float intrinsics `lower_intrinsic` maps over SIMD leaves.
pub const LEAFWISE_INTRINSICS: [&str; 14] = [
    "llvm.fma",
    "llvm.fmuladd",
    "llvm.sqrt",
    "llvm.fabs",
    "llvm.floor",
    "llvm.ceil",
    "llvm.trunc",
    "llvm.roundeven",
    "llvm.minimum",
    "llvm.maximum",
    // `PLIRON_FMINMAX=1` only (see `lower.rs::fminmax_num`): otherwise a vector
    // `maxnum` is split per lane into scalar `fmaxf` calls.
    "llvm.minnum",
    "llvm.maxnum",
    "llvm.minimumnum",
    "llvm.maximumnum",
];

fn idx(ctx: &mut Context, i: u32, before: Ptr<Operation>) -> pliron::value::Value {
    let t = IntegerType::get(ctx, 32, Signedness::Signless);
    let a = IntegerAttr::new(t, APInt::from_u64(i.into(), 32.try_into().unwrap()));
    let c = ConstantOp::new(ctx, Box::new(a)).get_operation();
    c.insert_before(ctx, before);
    c.deref(ctx).get_result(ctx, 0)
}

fn split(ctx: &mut Context, op: Ptr<Operation>, ety: TypeHandle, n: u32) {
    let vty = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
    let opnds: Vec<_> = op.deref(ctx).operands(ctx).collect();
    let mut rw = IRRewriter::<DummyListener>::default();
    let p = PoisonOp::new(ctx, vty).get_operation();
    p.insert_before(ctx, op);
    let mut acc = p.deref(ctx).get_result(ctx, 0);
    for i in 0..n {
        let ix = idx(ctx, i, op);
        let mut map = IrMapping::new();
        for &v in &opnds {
            if vec_of(ctx, v.get_type(ctx)).is_some() {
                let e = ExtractElementOp::new(ctx, v, ix).get_operation();
                e.insert_before(ctx, op);
                map.map_value(v, e.deref(ctx).get_result(ctx, 0));
            }
        }
        let s = clone_operation(op, ctx, &mut rw, &mut map);
        let lane = s.deref(ctx).get_result(ctx, 0);
        lane.set_type(ctx, ety);
        s.insert_before(ctx, op);
        let ins = InsertElementOp::new(ctx, acc, lane, ix).get_operation();
        ins.insert_before(ctx, op);
        acc = ins.deref(ctx).get_result(ctx, 0);
    }
    let old = op.deref(ctx).get_result(ctx, 0);
    old.replace_all_uses_with(ctx, &acc);
    Operation::erase(op, ctx);
}

/// `shufflevector a, b, mask` -> per-lane extract from `a ++ b` + insert;
/// negative mask entries are poison lanes and stay poison.
fn shuffle(ctx: &mut Context, op: Ptr<Operation>) {
    let sv = Operation::get_op::<ShuffleVectorOp>(op, ctx).unwrap();
    let mask = sv.get_attr_llvm_shuffle_vector_mask(ctx).unwrap().0.clone();
    let (a, b) = {
        let o = op.deref(ctx);
        (o.get_operand(ctx, 0), o.get_operand(ctx, 1))
    };
    let na = vec_of(ctx, a.get_type(ctx)).unwrap().1 as i32;
    let vty = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
    // `PLIRON_F16SPLAT=1`: a broadcast of one lane of 32-bit elements into
    // all-native 128-bit leaves is one `pliron.vsplat` (`dup`), not N lane
    // inserts (4 `mov.s` per f32x4 leaf).
    if crate::env_is("PLIRON_F16SPLAT", "1")
        && mask[0] >= 0
        && mask.iter().all(|&m| m == mask[0])
        && vec_of(ctx, vty).is_some_and(|(e, _)| is32(ctx, e))
        && leaves128(ctx, vty)
    {
        let m = mask[0];
        let (src, j) = if m < na { (a, m) } else { (b, m - na) };
        let jx = idx(ctx, j as u32, op);
        let e = ExtractElementOp::new(ctx, src, jx).get_operation();
        e.insert_before(ctx, op);
        let lane = e.deref(ctx).get_result(ctx, 0);
        let fty = FuncType::get(ctx, vty, vec![lane.get_type(ctx)], false);
        let sp = CallIntrinsicOp::new(ctx, StringAttr::new("pliron.vsplat".to_string()), fty, vec![lane])
            .get_operation();
        sp.insert_before(ctx, op);
        let old = op.deref(ctx).get_result(ctx, 0);
        let new = sp.deref(ctx).get_result(ctx, 0);
        old.replace_all_uses_with(ctx, &new);
        Operation::erase(op, ctx);
        return;
    }
    let p = PoisonOp::new(ctx, vty).get_operation();
    p.insert_before(ctx, op);
    let mut acc = p.deref(ctx).get_result(ctx, 0);
    for (i, &m) in mask.iter().enumerate() {
        if m < 0 {
            continue;
        }
        let (src, j) = if m < na { (a, m) } else { (b, m - na) };
        let jx = idx(ctx, j as u32, op);
        let e = ExtractElementOp::new(ctx, src, jx).get_operation();
        e.insert_before(ctx, op);
        let lane = e.deref(ctx).get_result(ctx, 0);
        let ix = idx(ctx, i as u32, op);
        let ins = InsertElementOp::new(ctx, acc, lane, ix).get_operation();
        ins.insert_before(ctx, op);
        acc = ins.deref(ctx).get_result(ctx, 0);
    }
    let old = op.deref(ctx).get_result(ctx, 0);
    old.replace_all_uses_with(ctx, &acc);
    Operation::erase(op, ctx);
}

/// Scalarize every elementwise vector op in `func`'s body.
fn is_bf16(ctx: &Context, t: TypeHandle) -> bool {
    t.deref(ctx).is::<BF16Type>()
}

/// Ops whose bf16 semantics differ from the f16 bits the lowerer sees.
fn bf16_arith(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    if any!(
        FAddOp, FSubOp, FMulOp, FDivOp, FRemOp, FNegOp, FCmpOp, FPToUIOp, FPToSIOp, UIToFPOp,
        SIToFPOp
    ) {
        return true;
    }
    Operation::get_op::<CallIntrinsicOp>(op, ctx).is_some_and(|c| {
        let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
        // Reductions take a bf16 vector; the lowerer widens their lanes.
        !n.contains("lifetime") && !n.contains("vector.reduce")
    })
}

/// The lowerer carries bf16 as f16 bits (types.rs), so bf16 arithmetic is
/// rewritten to `fpext` -> f32 op -> `fptrunc`; the lowerer expands those
/// two casts as bit operations.
/// bf16 -> f32, `<n x bf16>` -> `<n x f32>`; anything else unchanged.
fn widen_bf16(ctx: &mut Context, t: TypeHandle) -> TypeHandle {
    let f32t: TypeHandle = FP32Type::get(ctx).into();
    if is_bf16(ctx, t) {
        return f32t;
    }
    match vec_of(ctx, t) {
        Some((e, n)) if is_bf16(ctx, e) => {
            VectorType::get(ctx, f32t, n, VectorTypeKind::Fixed).into()
        }
        _ => t,
    }
}

fn has_bf16(ctx: &Context, t: TypeHandle) -> bool {
    is_bf16(ctx, t) || vec_of(ctx, t).is_some_and(|(e, _)| is_bf16(ctx, e))
}

fn promote_bf16(ctx: &mut Context, op: Ptr<Operation>) {
    promote_with(ctx, op, has_bf16, widen_bf16)
}

fn is_f16_vec(ctx: &Context, t: TypeHandle) -> bool {
    vec_of(ctx, t).is_some_and(|(e, _)| e.deref(ctx).is::<FP16Type>())
}

/// `<n x half>` -> `<n x f32>`; anything else unchanged.
fn widen_f16_vec(ctx: &mut Context, t: TypeHandle) -> TypeHandle {
    match vec_of(ctx, t) {
        Some((e, n)) if e.deref(ctx).is::<FP16Type>() => {
            let f32t: TypeHandle = FP32Type::get(ctx).into();
            VectorType::get(ctx, f32t, n, VectorTypeKind::Fixed).into()
        }
        _ => t,
    }
}

fn is_f16_any(ctx: &Context, t: TypeHandle) -> bool {
    t.deref(ctx).is::<FP16Type>() || is_f16_vec(ctx, t)
}

fn widen_f16_any(ctx: &mut Context, t: TypeHandle) -> TypeHandle {
    if t.deref(ctx).is::<FP16Type>() {
        FP32Type::get(ctx).into()
    } else {
        widen_f16_vec(ctx, t)
    }
}

/// f16 vector arithmetic (and lane building) whose `<n x f32>` twin may get wide leaves: compute
/// it in f32 (as the per-lane path does) so the f16 side is just F16C casts.
fn f16_vec_promotable(ctx: &mut Context, op: Ptr<Operation>) -> bool {
    let lane_op = Operation::get_op::<InsertElementOp>(op, ctx).is_some()
        || Operation::get_op::<ShuffleVectorOp>(op, ctx).is_some();
    if op.deref(ctx).get_num_results() != 1 || !(lane_op || leafwise_kind(ctx, op)) {
        return false;
    }
    if !lane_op && native_f16() && f16_native_arith(ctx, op) {
        return false;
    }
    let t = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
    // `PLIRON_VSPLAT=1`: keep native 128-bit `f16x8` `insertelement` in f16 so
    // `sroa` + `lower` can fold `extractlane(insertlane(v, h, 0), 0)` directly
    // into `splat.f16x8(h)` without f32 promote/demote round trips.
    if crate::env_is("PLIRON_VSPLAT", "1")
        && native_f16()
        && Operation::get_op::<InsertElementOp>(op, ctx).is_some()
        && (leaves128(ctx, t)
            || (pliron_cfg::env_is("PLIRON_A64_SCALAR_F16", "1")
                && crate::types::leaves(ctx, t)
                    .iter()
                    .all(|x| x.1 == clt::F16X4)))
    {
        return false;
    }
    match vec_of(ctx, t) {
        Some((e, n)) if e.deref(ctx).is::<FP16Type>() => {
            // Promote when the <n x f32> twin is itself natively lowered —
            // 256-bit-wide leaves for large n as before, and now F32X4/F32X2
            // leaves for n == 4/2 (their casts are the packed F16C converts
            // or per-lane converts into native f32x2 inserts).
            let f32t: TypeHandle = FP32Type::get(ctx).into();
            let vt: TypeHandle = VectorType::get(ctx, f32t, n, VectorTypeKind::Fixed).into();
            simd_leaves(ctx, vt)
        }
        _ => false,
    }
}

/// `PLIRON_F16SPLAT=1`: `fpext(fptrunc(w))` is just `w` when every lane of `w`
/// is already exactly representable in the narrow element type `narrow`
/// (lanes that came from `fpext` of `narrow`, zero/undef/poison, through
/// `insertelement`/`extractelement`/`shufflevector`). Promoted f16 lane ops
/// (CubeCL builds an f16 line by inserting then splatting through f32) wrap
/// every step in a narrow + widen; without this fold a scalar broadcast costs
/// ~13 NEON instructions instead of one `dup.8h`.
fn exact_in(ctx: &Context, v: pliron::value::Value, narrow: TypeHandle, depth: u32) -> bool {
    let Some(d) = v.defining_op() else {
        return false;
    };
    if depth == 0 {
        return false;
    }
    let operand = |i: usize| d.deref(ctx).get_operand(ctx, i);
    if Operation::get_op::<FPExtOp>(d, ctx).is_some() {
        let t = operand(0).get_type(ctx);
        let e = vec_of(ctx, t).map_or(t, |x| x.0);
        return e == narrow;
    }
    if Operation::get_op::<ZeroOp>(d, ctx).is_some()
        || Operation::get_op::<UndefOp>(d, ctx).is_some()
        || Operation::get_op::<PoisonOp>(d, ctx).is_some()
    {
        return true;
    }
    if Operation::get_op::<InsertElementOp>(d, ctx).is_some() {
        return exact_in(ctx, operand(0), narrow, depth - 1)
            && exact_in(ctx, operand(1), narrow, depth - 1);
    }
    if Operation::get_op::<ExtractElementOp>(d, ctx).is_some() {
        return exact_in(ctx, operand(0), narrow, depth - 1);
    }
    if Operation::get_op::<ShuffleVectorOp>(d, ctx).is_some() {
        return exact_in(ctx, operand(0), narrow, depth - 1)
            && exact_in(ctx, operand(1), narrow, depth - 1);
    }
    false
}

/// Memoized exactness check (`PLIRON_F16_EXACT_DEEP=1`): linear O(N) traversal
/// with a node budget so 16/32/64-lane `insertelement` chains do not hit the
/// legacy depth-8 cutoff and emit redundant `vcvtps2ph`+`vcvtph2ps` pairs.
fn exact_in_memo(
    ctx: &Context,
    v: pliron::value::Value,
    narrow: TypeHandle,
    memo: &mut rustc_hash::FxHashMap<pliron::value::Value, bool>,
    budget: &mut usize,
) -> bool {
    if let Some(&r) = memo.get(&v) {
        return r;
    }
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    let Some(d) = v.defining_op() else {
        memo.insert(v, false);
        return false;
    };
    let operand = |i: usize| d.deref(ctx).get_operand(ctx, i);
    let r = if Operation::get_op::<FPExtOp>(d, ctx).is_some() {
        let t = operand(0).get_type(ctx);
        let e = vec_of(ctx, t).map_or(t, |x| x.0);
        e == narrow
    } else if Operation::get_op::<ZeroOp>(d, ctx).is_some()
        || Operation::get_op::<UndefOp>(d, ctx).is_some()
        || Operation::get_op::<PoisonOp>(d, ctx).is_some()
    {
        true
    } else if Operation::get_op::<InsertElementOp>(d, ctx).is_some() {
        exact_in_memo(ctx, operand(0), narrow, memo, budget)
            && exact_in_memo(ctx, operand(1), narrow, memo, budget)
    } else if Operation::get_op::<ExtractElementOp>(d, ctx).is_some() {
        exact_in_memo(ctx, operand(0), narrow, memo, budget)
    } else if Operation::get_op::<ShuffleVectorOp>(d, ctx).is_some() {
        exact_in_memo(ctx, operand(0), narrow, memo, budget)
            && exact_in_memo(ctx, operand(1), narrow, memo, budget)
    } else {
        false
    };
    memo.insert(v, r);
    r
}

/// The `w` of `v = fptrunc(w)` when `fpext(v)` back to `w`'s type is exact.
pub fn fold_ext_of_trunc(ctx: &Context, v: pliron::value::Value) -> Option<pliron::value::Value> {
    if !crate::env_is("PLIRON_F16SPLAT", "1") {
        return None;
    }
    let d = v.defining_op()?;
    Operation::get_op::<FPTruncOp>(d, ctx)?;
    let w = d.deref(ctx).get_operand(ctx, 0);
    let nt = v.get_type(ctx);
    let narrow = vec_of(ctx, nt).map_or(nt, |x| x.0);
    let ok = if crate::env_is("PLIRON_F16_EXACT_DEEP", "1") {
        let mut memo = rustc_hash::FxHashMap::default();
        let mut budget = 256usize;
        exact_in_memo(ctx, w, narrow, &mut memo, &mut budget)
    } else {
        exact_in(ctx, w, narrow, 8)
    };
    ok.then_some(w)
}

fn promote_with(
    ctx: &mut Context,
    op: Ptr<Operation>,
    has_bf16: fn(&Context, TypeHandle) -> bool,
    widen_bf16: fn(&mut Context, TypeHandle) -> TypeHandle,
) {
    let opnds: Vec<_> = op.deref(ctx).operands(ctx).collect();
    let mut map = IrMapping::new();
    for &v in &opnds {
        let t = v.get_type(ctx);
        if has_bf16(ctx, t) {
            let f32t = widen_bf16(ctx, t);
            if let Some(w) = fold_ext_of_trunc(ctx, v).filter(|w| w.get_type(ctx) == f32t) {
                map.map_value(v, w);
                continue;
            }
            let e = FPExtOp::new(ctx, v, f32t).get_operation();
            e.insert_before(ctx, op);
            map.map_value(v, e.deref(ctx).get_result(ctx, 0));
        }
    }
    let mut rw = IRRewriter::<DummyListener>::default();
    let s = clone_operation(op, ctx, &mut rw, &mut map);
    s.insert_before(ctx, op);
    let old = op.deref(ctx).get_result(ctx, 0);
    let mut new = s.deref(ctx).get_result(ctx, 0);
    let rt = old.get_type(ctx);
    if has_bf16(ctx, rt) {
        let f32t = widen_bf16(ctx, rt);
        new.set_type(ctx, f32t);
        let t = FPTruncOp::new(ctx, new, rt).get_operation();
        t.insert_before(ctx, op);
        new = t.deref(ctx).get_result(ctx, 0);
    }
    old.replace_all_uses_with(ctx, &new);
    Operation::erase(op, ctx);
}

/// Vector bf16/f16 arithmetic -> f32 twins (before [`plan_wide`]).
pub fn promote(ctx: &mut Context, func: Ptr<Operation>) {
    let mut hfv = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for &r in &regions {
        let blocks: Vec<_> = r.deref(ctx).collect_vec(ctx);
        for b in blocks {
            let ops: Vec<_> = b.deref(ctx).collect_vec(ctx);
            hfv.extend(ops.into_iter().filter(|&op| f16_vec_promotable(ctx, op)));
        }
    }
    for op in hfv {
        promote_with(ctx, op, is_f16_any, widen_f16_any);
    }
    let mut bfv = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for &r in &regions {
        let blocks: Vec<_> = r.deref(ctx).collect_vec(ctx);
        for b in blocks {
            let ops: Vec<_> = b.deref(ctx).collect_vec(ctx);
            bfv.extend(ops.into_iter().filter(|&op| bf16_vec_promotable(ctx, op)));
        }
    }
    for op in bfv {
        promote_bf16(ctx, op);
    }
}

/// 128-bit SIMD leaves only (no 64-bit leaves, no planned-wide ymm/zmm ones).
fn leaves128(ctx: &Context, t: TypeHandle) -> bool {
    let l = crate::types::leaves(ctx, t);
    !l.is_empty() && l.iter().all(|x| x.1.is_vector() && x.1.bits() == 128)
}

/// Uniform native SIMD leaf width (`128`, or `256`/`512` when `wide_ok`).
fn uniform_simd_width(ctx: &Context, t: TypeHandle, wide_ok: bool) -> Option<u32> {
    let l = crate::types::leaves(ctx, t);
    let first = l.first()?.1;
    if !first.is_vector() {
        return None;
    }
    let w = first.bits();
    let ok_w = w == 128 || (wide_ok && matches!(w, 256 | 512));
    (ok_w && l.iter().all(|x| x.1.is_vector() && x.1.bits() == w)).then_some(w)
}

fn is32(ctx: &Context, e: TypeHandle) -> bool {
    e.deref(ctx).is::<FP32Type>()
        || e.deref(ctx)
            .downcast_ref::<IntegerType>()
            .is_some_and(|i| i.width() == 32)
}

/// `PLIRON_VSELECT` (default on, `=0` off): `select(fcmp/icmp(a, b), x, y)` on vectors of 32-bit lanes
/// that are all 128-bit native leaves becomes `pliron.vcmp.<cc>.<f|s|u>` +
/// `pliron.vbitselect`, applied per leaf by the lowerer (vector `fcmp`/`icmp`
/// + `bitselect`). Without it a `<N x i1>` mask has no vector leaf, so the
/// compare and the select are split into N scalar `fcmp` + `select` pairs
/// (CubeCL's max-pool running max/argmax: 4x slower than LLVM). The scalar
/// compare stays for any other user and is erased when this was the only one.
fn is_zero_int_vec(ctx: &Context, v: pliron::value::Value) -> bool {
    let Some(d) = v.defining_op() else {
        return false;
    };
    if Operation::get_op::<ZeroOp>(d, ctx).is_some() {
        return true;
    }
    if let Some(sh) = Operation::get_op::<ShuffleVectorOp>(d, ctx)
        && let Some(mask) = sh.get_attr_llvm_shuffle_vector_mask(ctx)
        && !mask.0.is_empty()
        && mask.0.iter().all(|&m| m == 0)
        && let Some(ins_op) = d.deref(ctx).get_operand(ctx, 0).defining_op()
        && Operation::get_op::<InsertElementOp>(ins_op, ctx).is_some()
        && const_index(ctx, ins_op.deref(ctx).get_operand(ctx, 2)) == Some(0)
    {
        return const_index(ctx, ins_op.deref(ctx).get_operand(ctx, 1)) == Some(0);
    }
    false
}

/// `PLIRON_VSELECT_ZEXT_PEEL=1`: peel `icmp ne/eq (zext <N x i1> inner to <N x iK>), zero`
/// back to `(inner_op, swap_arms)` so `vselect_fuse` sees the underlying `<N x f32>` /
/// `<N x i32>` compare instead of bailing on `!is32(i8)` (CubeCL `relu` / `add+relu`).
fn peel_zext_icmp(
    ctx: &Context,
    cmp: Ptr<Operation>,
) -> Option<(Ptr<Operation>, bool, Ptr<Operation>)> {
    let ic = Operation::get_op::<ICmpOp>(cmp, ctx)?;
    let swap = match ic.predicate(ctx) {
        ICmpPredicateAttr::NE => false,
        ICmpPredicateAttr::EQ => true,
        _ => return None,
    };
    let co: Vec<_> = cmp.deref(ctx).operands(ctx).collect();
    let other = if is_zero_int_vec(ctx, co[1]) {
        co[0]
    } else if is_zero_int_vec(ctx, co[0]) {
        co[1]
    } else {
        return None;
    };
    let zext_op = other.defining_op()?;
    Operation::get_op::<ZExtOp>(zext_op, ctx)?;
    let inner_v = zext_op.deref(ctx).get_operand(ctx, 0);
    let (elem, _) = vec_of(ctx, inner_v.get_type(ctx))?;
    if elem
        .deref(ctx)
        .downcast_ref::<IntegerType>()
        .is_none_or(|i| i.width() != 1)
    {
        return None;
    }
    let inner_cmp = inner_v.defining_op()?;
    if Operation::get_op::<FCmpOp>(inner_cmp, ctx).is_none()
        && Operation::get_op::<ICmpOp>(inner_cmp, ctx).is_none()
    {
        return None;
    }
    Some((inner_cmp, swap, zext_op))
}

pub fn vselect_fuse(ctx: &mut Context, func: Ptr<Operation>) {
    if !crate::env_is("PLIRON_VSELECT", "1") {
        return;
    }
    let peel_zext = crate::env_is("PLIRON_VSELECT_ZEXT_PEEL", "1");
    let mut sels = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for r in regions {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                if Operation::get_op::<SelectOp>(op, ctx).is_some()
                    && vec_of(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).is_some()
                {
                    sels.push(op);
                }
            }
        }
    }
    for sel in sels {
        let o: Vec<_> = sel.deref(ctx).operands(ctx).collect();
        let (c, mut x, mut y) = (o[0], o[1], o[2]);
        let Some(orig_cmp) = c.defining_op() else {
            continue;
        };
        let (cmp, peeled_zext) = if peel_zext
            && let Some((inner_cmp, swap, zext_op)) = peel_zext_icmp(ctx, orig_cmp)
        {
            if swap {
                std::mem::swap(&mut x, &mut y);
            }
            (inner_cmp, Some(zext_op))
        } else {
            (orig_cmp, None)
        };
        let (a, b, name, int_elem) = if let Some(f) = Operation::get_op::<FCmpOp>(cmp, ctx) {
            use FCmpPredicateAttr as P;
            let p = match f.predicate(ctx) {
                P::OEQ => "eq",
                P::UNE => "ne",
                P::OLT => "lt",
                P::OLE => "le",
                P::OGT => "gt",
                P::OGE => "ge",
                _ => continue,
            };
            let co: Vec<_> = cmp.deref(ctx).operands(ctx).collect();
            (co[0], co[1], format!("pliron.vcmp.{p}.f"), None)
        } else if let Some(f) = Operation::get_op::<ICmpOp>(cmp, ctx) {
            use ICmpPredicateAttr as P;
            let p = match f.predicate(ctx) {
                P::EQ => "eq.s",
                P::NE => "ne.s",
                P::SLT => "lt.s",
                P::SLE => "le.s",
                P::SGT => "gt.s",
                P::SGE => "ge.s",
                P::ULT => "lt.u",
                P::ULE => "le.u",
                P::UGT => "gt.u",
                P::UGE => "ge.u",
            };
            let co: Vec<_> = cmp.deref(ctx).operands(ctx).collect();
            let Some((e, _)) = vec_of(ctx, co[0].get_type(ctx)) else {
                continue;
            };
            (co[0], co[1], format!("pliron.vcmp.{p}"), Some(e))
        } else {
            continue;
        };
        let (ta, tx, ty) = (a.get_type(ctx), x.get_type(ctx), y.get_type(ctx));
        let (Some((ea, n)), Some((ex, nx))) = (vec_of(ctx, ta), vec_of(ctx, tx)) else {
            continue;
        };
        if n != nx || ty != tx || b.get_type(ctx) != ta || !is32(ctx, ea) || !is32(ctx, ex) {
            continue;
        }
        let mask_elem: TypeHandle = match int_elem {
            Some(e) => e,
            None => IntegerType::get(ctx, 32, Signedness::Signless).into(),
        };
        let mask_ty: TypeHandle = VectorType::get(ctx, mask_elem, n, VectorTypeKind::Fixed).into();
        let wide_ok = crate::env_is("PLIRON_VSELECT_WIDE", "1");
        let Some(wa) = uniform_simd_width(ctx, ta, wide_ok) else {
            continue;
        };
        if uniform_simd_width(ctx, tx, wide_ok) != Some(wa)
            || uniform_simd_width(ctx, mask_ty, wide_ok) != Some(wa)
        {
            continue;
        }
        let fty = FuncType::get(ctx, mask_ty, vec![ta, ta], false);
        let m = CallIntrinsicOp::new(ctx, StringAttr::new(name), fty, vec![a, b]).get_operation();
        m.insert_before(ctx, sel);
        let mv = m.deref(ctx).get_result(ctx, 0);
        let fty = FuncType::get(ctx, tx, vec![mask_ty, tx, tx], false);
        let s = CallIntrinsicOp::new(
            ctx,
            StringAttr::new("pliron.vbitselect".to_string()),
            fty,
            vec![mv, x, y],
        )
        .get_operation();
        s.insert_before(ctx, sel);
        let old = sel.deref(ctx).get_result(ctx, 0);
        let new = s.deref(ctx).get_result(ctx, 0);
        old.replace_all_uses_with(ctx, &new);
        Operation::erase(sel, ctx);
        if orig_cmp.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0 {
            Operation::erase(orig_cmp, ctx);
        }
        if let Some(zext_op) = peeled_zext
            && zext_op.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0
        {
            Operation::erase(zext_op, ctx);
        }
        if peeled_zext.is_some() && cmp.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0 {
            Operation::erase(cmp, ctx);
        }
    }
}

/// Element types that lower to native 128-bit SIMD splats (`pliron.vsplat`).
/// `bf16` is excluded (no native vector ops on aarch64; widened via `promote_bf16`).
/// `f16` requires `native_f16()` (aarch64 fp16 or x64 AVX512-FP16).
fn splattable_elem(ctx: &Context, e: TypeHandle) -> bool {
    let t = e.deref(ctx);
    t.is::<FP32Type>()
        || t.is::<FP64Type>()
        || (t.is::<FP16Type>() && native_f16())
        || t.downcast_ref::<IntegerType>()
            .is_some_and(|i| matches!(i.width(), 8 | 16 | 32 | 64))
}

fn splattable_vec(ctx: &Context, vty: TypeHandle) -> bool {
    let wide_ok = crate::env_is("PLIRON_VSELECT_WIDE", "1");
    vec_of(ctx, vty).is_some_and(|(e, _)| splattable_elem(ctx, e))
        && uniform_simd_width(ctx, vty, wide_ok).is_some()
}

fn const_index(ctx: &Context, v: pliron::value::Value) -> Option<i32> {
    let d = v.defining_op()?;
    if Operation::get_op::<ZeroOp>(d, ctx).is_some() {
        return Some(0);
    }
    let c = Operation::get_op::<ConstantOp>(d, ctx)?;
    let val = c.get_value(ctx);
    let i = val.as_any().downcast_ref::<IntegerAttr>()?;
    i32::try_from(i.value().to_u128()).ok()
}

/// Trace lane `j` of `v` back through `insertelement` / `pliron.vsplat` to a
/// scalar value, avoiding a redundant `extractelement(insertelement(.., s, j), j)`.
fn extract_scalar_at(
    ctx: &Context,
    mut v: pliron::value::Value,
    j: i32,
) -> Option<pliron::value::Value> {
    for _ in 0..8 {
        let d = v.defining_op()?;
        if let Some(c) = Operation::get_op::<CallIntrinsicOp>(d, ctx) {
            if c.get_attr_llvm_intrinsic_name(ctx)
                .is_some_and(|n| String::from(n.clone()) == "pliron.vsplat")
            {
                return Some(d.deref(ctx).get_operand(ctx, 0));
            }
            return None;
        }
        if Operation::get_op::<InsertElementOp>(d, ctx).is_some() {
            let idx_v = d.deref(ctx).get_operand(ctx, 2);
            let k = const_index(ctx, idx_v)?;
            if k == j {
                return Some(d.deref(ctx).get_operand(ctx, 1));
            }
            v = d.deref(ctx).get_operand(ctx, 0);
            continue;
        }
        return None;
    }
    None
}

/// Trace lane `j` of `FPExtOp(inner)` back to a narrow scalar `s` inside `inner`
/// (e.g. CubeCL's `fpext(<8 x half> insertelement(zero, h, 0))` fed into an f32 splat).
fn extract_scalar_through_fpext(
    ctx: &Context,
    v: pliron::value::Value,
    j: i32,
) -> Option<(pliron::value::Value, Ptr<Operation>, Option<Ptr<Operation>>)> {
    let ext_op = v.defining_op()?;
    Operation::get_op::<FPExtOp>(ext_op, ctx)?;
    let inner = ext_op.deref(ctx).get_operand(ctx, 0);
    let s = extract_scalar_at(ctx, inner, j)?;
    Some((s, ext_op, inner.defining_op()))
}

fn is_scalar_cast_op(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    any!(
        TruncOp, ZExtOp, SExtOp, UIToFPOp, SIToFPOp, FPToUIOp, FPToSIOp, FPExtOp, FPTruncOp
    )
}

fn vsplat_arg(ctx: &Context, v: pliron::value::Value) -> Option<(Ptr<Operation>, pliron::value::Value)> {
    let d = v.defining_op()?;
    let c = Operation::get_op::<CallIntrinsicOp>(d, ctx)?;
    if c.get_attr_llvm_intrinsic_name(ctx)
        .is_some_and(|n| String::from(n.clone()) == "pliron.vsplat")
    {
        Some((d, d.deref(ctx).get_operand(ctx, 0)))
    } else {
        None
    }
}

/// `PLIRON_VSPLAT=1`: lower splat `shufflevector`s for all native 128-bit
/// vector types (including `f16` when `native_f16()`, `i64`, `i32`, `f32`, ...)
/// directly to `pliron.vsplat` before `promote`/`split`, tracing through
/// `insertelement(poison, s, 0)`, and commute unary casts over `pliron.vsplat`
/// (`cast(vsplat(s))` -> `vsplat(cast(s))`).
///
/// CubeCL builds scalar broadcasts via `insertelement` + splat `shufflevector`
/// and often casts them (`trunc <16 x i64> -> <16 x i32>` in max-pool,
/// `uitofp <32 x i32> -> <32 x f32>` in avg-pool bwd, `<8 x half>` in f16 GEMM).
/// Doing this before `promote`/`split` turns 13-20 instruction lane/convert
/// chains into one `dup` / `ld1r`.
pub fn vsplat_rewrite(ctx: &mut Context, func: Ptr<Operation>) {
    if !crate::env_is("PLIRON_VSPLAT", "1") {
        return;
    }
    // Phase 1: splat shufflevector -> pliron.vsplat (tracing through insertelement).
    let mut shufs = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for &r in &regions {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                if Operation::get_op::<ShuffleVectorOp>(op, ctx).is_some() {
                    shufs.push(op);
                }
            }
        }
    }
    let mut maybe_dead = Vec::new();
    for op in shufs {
        let sv = Operation::get_op::<ShuffleVectorOp>(op, ctx).unwrap();
        let mask = sv.get_attr_llvm_shuffle_vector_mask(ctx).unwrap().0.clone();
        if mask.is_empty() || mask[0] < 0 || !mask.iter().all(|&m| m == mask[0]) {
            continue;
        }
        let vty = op.deref(ctx).get_result(ctx, 0).get_type(ctx);
        if !splattable_vec(ctx, vty) {
            continue;
        }
        let (a, b) = {
            let o = op.deref(ctx);
            (o.get_operand(ctx, 0), o.get_operand(ctx, 1))
        };
        let Some((_, na)) = vec_of(ctx, a.get_type(ctx)) else {
            continue;
        };
        let m = mask[0];
        let (src, j) = if m < na as i32 { (a, m) } else { (b, m - na as i32) };
        let lane = if let Some(s) = extract_scalar_at(ctx, src, j) {
            if let Some(d) = src.defining_op() {
                maybe_dead.push(d);
            }
            s
        } else if let Some((inner_s, ext_op, ins_op)) = extract_scalar_through_fpext(ctx, src, j) {
            let (_, out_e) = vec_of(ctx, vty).map(|(e, n)| (n, e)).unwrap();
            let ext = FPExtOp::new(ctx, inner_s, out_e).get_operation();
            ext.insert_before(ctx, op);
            maybe_dead.push(ext_op);
            if let Some(d) = ins_op {
                maybe_dead.push(d);
            }
            ext.deref(ctx).get_result(ctx, 0)
        } else {
            let jx = idx(ctx, j as u32, op);
            let e = ExtractElementOp::new(ctx, src, jx).get_operation();
            e.insert_before(ctx, op);
            e.deref(ctx).get_result(ctx, 0)
        };
        let fty = FuncType::get(ctx, vty, vec![lane.get_type(ctx)], false);
        let sp = CallIntrinsicOp::new(
            ctx,
            StringAttr::new("pliron.vsplat".to_string()),
            fty,
            vec![lane],
        )
        .get_operation();
        sp.insert_before(ctx, op);
        let old = op.deref(ctx).get_result(ctx, 0);
        let new = sp.deref(ctx).get_result(ctx, 0);
        old.replace_all_uses_with(ctx, &new);
        Operation::erase(op, ctx);
    }
    // Erase dead ops left behind so `promote()` does not touch them.
    for d in maybe_dead {
        if (Operation::get_op::<InsertElementOp>(d, ctx).is_some()
            || Operation::get_op::<FPExtOp>(d, ctx).is_some())
            && d.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0
        {
            Operation::erase(d, ctx);
        }
    }

    // Phase 2: commute unary cast over pliron.vsplat (`cast(vsplat(s))` -> `vsplat(cast(s))`).
    for _ in 0..4 {
        let mut casts = Vec::new();
        let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
        for &r in &regions {
            for b in r.deref(ctx).iter(ctx) {
                for op in b.deref(ctx).iter(ctx) {
                    if !is_scalar_cast_op(ctx, op) {
                        continue;
                    }
                    let o = op.deref(ctx);
                    if o.get_num_operands() != 1 || o.get_num_results() != 1 {
                        continue;
                    }
                    let vty = o.get_result(ctx, 0).get_type(ctx);
                    let Some((out_e, _)) = vec_of(ctx, vty) else {
                        continue;
                    };
                    if !splattable_vec(ctx, vty) {
                        continue;
                    }
                    let inp = o.get_operand(ctx, 0);
                    if let Some((sp_op, s)) = vsplat_arg(ctx, inp) {
                        if vec_of(ctx, inp.get_type(ctx)).is_some_and(|(in_e, _)| in_e == s.get_type(ctx)) {
                            casts.push((op, sp_op, inp, s, out_e, vty));
                        }
                    }
                }
            }
        }
        if casts.is_empty() {
            break;
        }
        let mut rw = IRRewriter::<DummyListener>::default();
        for (op, sp_op, inp, s, out_e, vty) in casts {
            // `fptrunc(fpext(s0))` back to `s0`'s exact float type is an identity
            // (widening e.g. f16 -> f32 is exact, narrowing back recovers `s0`).
            let (sc_res, dead_ext) = if Operation::get_op::<FPTruncOp>(op, ctx).is_some()
                && let Some(ext_op) = s.defining_op()
                && Operation::get_op::<FPExtOp>(ext_op, ctx).is_some()
                && ext_op.deref(ctx).get_operand(ctx, 0).get_type(ctx) == out_e
            {
                (ext_op.deref(ctx).get_operand(ctx, 0), Some(ext_op))
            } else {
                let mut map = IrMapping::new();
                map.map_value(inp, s);
                let sc = clone_operation(op, ctx, &mut rw, &mut map);
                let r = sc.deref(ctx).get_result(ctx, 0);
                r.set_type(ctx, out_e);
                sc.insert_before(ctx, op);
                (r, None)
            };
            let fty = FuncType::get(ctx, vty, vec![out_e], false);
            let new_sp = CallIntrinsicOp::new(
                ctx,
                StringAttr::new("pliron.vsplat".to_string()),
                fty,
                vec![sc_res],
            )
            .get_operation();
            new_sp.insert_before(ctx, op);
            let old = op.deref(ctx).get_result(ctx, 0);
            let new = new_sp.deref(ctx).get_result(ctx, 0);
            old.replace_all_uses_with(ctx, &new);
            Operation::erase(op, ctx);
            if sp_op.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0 {
                Operation::erase(sp_op, ctx);
            }
            if let Some(ext_op) = dead_ext
                && ext_op.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0
            {
                Operation::erase(ext_op, ctx);
            }
        }
    }
}

/// `PLIRON_VSELECT_MASK=1`: rewrite `select(splat(scalar_i1), x, y)` (emitted
/// by LLVM/CubeCL as `insertelement(poison, c, 0)` + `shuffle_vector [0, 0, ...]`)
/// to `select(scalar_i1, x, y)` so `native_leafwise` keeps the vector select
/// intact for `opts/pliron.isle`'s broadcast-mask `band`/`bitselect` rule.
fn peel_splat_bool_selects(ctx: &mut Context, func: Ptr<Operation>) {
    if !vselect_mask_on() {
        return;
    }
    let mut todo = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for r in regions {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                if Operation::get_op::<SelectOp>(op, ctx).is_none() {
                    continue;
                }
                let o = op.deref(ctx);
                let c = o.get_operand(ctx, 0);
                if vec_of(ctx, o.get_result(ctx, 0).get_type(ctx)).is_none()
                    || vec_of(ctx, c.get_type(ctx)).is_none()
                {
                    continue;
                }
                let Some(sh_op) = c.defining_op() else {
                    continue;
                };
                let Some(sh) = Operation::get_op::<ShuffleVectorOp>(sh_op, ctx) else {
                    continue;
                };
                let Some(mask) = sh.get_attr_llvm_shuffle_vector_mask(ctx) else {
                    continue;
                };
                if mask.0.is_empty() || !mask.0.iter().all(|&m| m == 0) {
                    continue;
                }
                let ins_v = sh_op.deref(ctx).get_operand(ctx, 0);
                let Some(ins_op) = ins_v.defining_op() else {
                    continue;
                };
                if Operation::get_op::<InsertElementOp>(ins_op, ctx).is_none() {
                    continue;
                }
                let idx_v = ins_op.deref(ctx).get_operand(ctx, 2);
                if const_index(ctx, idx_v) != Some(0) {
                    continue;
                }
                let scalar_c = ins_op.deref(ctx).get_operand(ctx, 1);
                if vec_of(ctx, scalar_c.get_type(ctx)).is_some() {
                    continue;
                }
                todo.push((op, scalar_c, sh_op, ins_op));
            }
        }
    }
    for (sel, scalar_c, sh_op, ins_op) in todo {
        Operation::replace_operand(sel, ctx, 0, scalar_c);
        if sh_op.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0 {
            Operation::erase(sh_op, ctx);
        }
        if ins_op.deref(ctx).get_result(ctx, 0).num_uses(ctx) == 0 {
            Operation::erase(ins_op, ctx);
        }
    }
}

pub fn run(ctx: &mut Context, func: Ptr<Operation>) {
    vsplat_rewrite(ctx, func);
    promote(ctx, func);
    peel_splat_bool_selects(ctx, func);
    vselect_fuse(ctx, func);
    let mut todo = Vec::new();
    let mut shuffles = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for r in regions {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                let o = op.deref(ctx);
                if Operation::get_op::<ShuffleVectorOp>(op, ctx).is_some() {
                    shuffles.push(op);
                    continue;
                }
                if o.get_num_results() != 1 {
                    continue;
                }
                if let Some((e, n)) = vec_of(ctx, o.get_result(ctx, 0).get_type(ctx)) {
                    if elementwise(ctx, op) && !native_leafwise(ctx, op) {
                        todo.push((op, e, n));
                    }
                }
            }
        }
    }
    for op in shuffles {
        shuffle(ctx, op);
    }
    for (op, e, n) in todo {
        split(ctx, op, e, n);
    }
    let mut bf = Vec::new();
    let regions: Vec<_> = func.deref(ctx).regions(ctx).collect();
    for r in regions {
        for b in r.deref(ctx).iter(ctx) {
            for op in b.deref(ctx).iter(ctx) {
                let o = op.deref(ctx);
                if o.get_num_results() != 1 || !bf16_arith(ctx, op) {
                    continue;
                }
                if o.operands(ctx)
                    .chain([o.get_result(ctx, 0)])
                    .any(|v| is_bf16(ctx, v.get_type(ctx)))
                {
                    bf.push(op);
                }
            }
        }
    }
    for op in bf {
        promote_bf16(ctx, op);
    }
}

/// Whether `op` is a same-length `<n x f32> <-> <n x i32>` bitcast (a zero-cost
/// register reinterpret on AVX2/AVX-512 when `PLIRON_VSELECT_WIDE_BITCAST=1`).
fn wide_bitcast_ok(ctx: &Context, op: Ptr<Operation>) -> bool {
    let o = op.deref(ctx);
    if o.get_num_operands() != 1 || o.get_num_results() != 1 {
        return false;
    }
    let src = o.get_operand(ctx, 0).get_type(ctx);
    let dst = o.get_result(ctx, 0).get_type(ctx);
    let (Some((se, sn)), Some((de, dn))) = (vec_of(ctx, src), vec_of(ctx, dst)) else {
        return false;
    };
    if sn != dn {
        return false;
    }
    let f32h: TypeHandle = FP32Type::get(ctx).into();
    let i32h: TypeHandle = IntegerType::get(ctx, 32, Signedness::Signless).into();
    (se == f32h || se == i32h) && (de == f32h || de == i32h)
}

/// Whether `op` has a ymm/zmm lowering for every wide `<n x f32>` (or
/// `<n x i32>` when `PLIRON_VSELECT_WIDE=1`) it touches.
fn wide_op(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    let wide_sel = crate::env_is("PLIRON_VSELECT_WIDE", "1");
    let wide_bc = wide_sel && crate::env_is("PLIRON_VSELECT_WIDE_BITCAST", "1");
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    any!(
        LoadOp,
        StoreOp,
        InsertElementOp,
        ExtractElementOp,
        PoisonOp,
        UndefOp,
        ZeroOp,
        FreezeOp,
        ConstantOp,
        FAddOp,
        FSubOp,
        FMulOp,
        FDivOp,
        BrOp,
        CondBrOp,
        FPExtOp,
        FPTruncOp
    ) || (wide_sel && any!(AddOp, SubOp, MulOp, AndOp, OrOp, XorOp))
        || (wide_bc && id == BitcastOp::get_opid_static() && wide_bitcast_ok(ctx, op))
        || Operation::get_op::<CallIntrinsicOp>(op, ctx).is_some_and(|c| {
            let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
            if wide_sel
                && (n == "pliron.vsplat"
                    || n == "pliron.vbitselect"
                    || n.starts_with("pliron.vcmp."))
            {
                return true;
            }
            if ["llvm.fma", "llvm.fmuladd"].iter().any(|k| {
                n.strip_prefix(k)
                    .is_some_and(|r| r.is_empty() || r.starts_with('.'))
            }) {
                return true;
            }
            wide_sel
                && crate::lower::fminmax_on()
                && ["llvm.minnum", "llvm.maxnum", "llvm.minimumnum", "llvm.maximumnum"]
                    .iter()
                    .any(|k| {
                        n.strip_prefix(k)
                            .is_some_and(|r| r.is_empty() || r.starts_with('.'))
                    })
        })
}

/// CubeCL: give `<n x f32>` types ymm/zmm leaves when every op on them (in
/// all of `funcs`, after [`run`]) lowers natively at that width; the rest keep
/// 128-bit leaves. Function parameters stay narrow (ABI).
pub fn plan_wide(ctx: &mut Context, funcs: &[Ptr<Operation>]) {
    use crate::types::{set_wide_f32, wide_f32_candidate};
    let f32h: TypeHandle = FP32Type::get(ctx).into();
    let f16h: TypeHandle = FP16Type::get(ctx).into();
    let bf16h: TypeHandle = BF16Type::get(ctx).into();
    let nbf = crate::types::NATIVE_BF16.load(std::sync::atomic::Ordering::Relaxed);
    let hf_wide = native_f16() || crate::types::F16C.load(std::sync::atomic::Ordering::Relaxed);
    let ctx: &Context = ctx;
    let mut ok: std::collections::HashMap<(TypeHandle, u64), bool> = Default::default();
    // A packed `<n x half>` (half-width leaves) stands or falls with its f32 twin.
    // Without native bf16 (or f16) wide casts, keep the f32 twin narrow (128-bit
    // `f32x4`) so `vcast_bf16` / narrow casts never mix `f32x4` with `f32x8`.
    let mut note = |ctx: &Context, t: TypeHandle, good: bool, good16: bool| {
        if let Some((e, n)) = vec_of(ctx, t) {
            if ((e == bf16h && !nbf) || (e == f16h && !hf_wide))
                && wide_f32_candidate(ctx, f32h, n as u64)
            {
                ok.insert((f32h, n as u64), false);
                return;
            }
            let half = e == f16h || (nbf && e == bf16h);
            let (twin, good) = if half { (f32h, good16) } else { (e, good) };
            if wide_f32_candidate(ctx, twin, n as u64) {
                *ok.entry((e, n as u64)).or_insert(true) &= good;
            }
        }
    };
    for &f in funcs {
        for r in f.deref(ctx).regions(ctx) {
            for (i, b) in r.deref(ctx).iter(ctx).enumerate() {
                for a in b.deref(ctx).arguments(ctx) {
                    note(ctx, a.get_type(ctx), i != 0, i != 0);
                }
                for op in b.deref(ctx).iter(ctx) {
                    // Planned before `run` splits: shuffles and split ops become
                    // extract/insert, which are wide.
                    let good = wide_op(ctx, op) || will_split(ctx, op);
                    let good16 = half_wide_op(ctx, op);
                    if !good16
                        && pliron_cfg::tracing_on()
                        && tracing::enabled!(target: "pliron::scalarize", tracing::Level::DEBUG)
                        && op
                            .deref(ctx)
                            .operands(ctx)
                            .chain(op.deref(ctx).results(ctx))
                            .any(|v| {
                                vec_of(ctx, v.get_type(ctx))
                                    .is_some_and(|(e, _)| e == f16h || e == bf16h)
                            })
                    {
                        if pliron_cfg::tracing_on() {
                            tracing::debug!(target: "pliron::scalarize", "wide-f16 reject: {}", Operation::get_opid(op, ctx))
                        };
                    }
                    let o = op.deref(ctx);
                    for v in o.operands(ctx).chain(o.results(ctx)) {
                        note(ctx, v.get_type(ctx), good, good16);
                    }
                }
            }
        }
    }
    // Packed f16/bf16 vectors and their f32 twin must agree on wide vs narrow
    // leaves: if either side is rejected (e.g. a non-`half_wide_op` on f16),
    // dropping both keeps casts 1-to-1 (`F32X4 <-> F16X4`) instead of
    // mismatching `F32X8` against `2 × F16X4`.
    let wide: std::collections::HashSet<_> = ok
        .iter()
        .filter(|&(&(e, n), &g)| {
            g && if e == f16h || e == bf16h {
                ok.get(&(f32h, n)) != Some(&false)
            } else if e == f32h {
                ok.get(&(f16h, n)) != Some(&false)
                    && (!nbf || ok.get(&(bf16h, n)) != Some(&false))
            } else {
                true
            }
        })
        .map(|x| *x.0)
        .collect();
    set_wide_f32(wide);
}

fn will_split(ctx: &Context, op: Ptr<Operation>) -> bool {
    Operation::get_op::<ShuffleVectorOp>(op, ctx).is_some()
        || (op.deref(ctx).get_num_results() == 1
            && vec_of(ctx, op.deref(ctx).get_result(ctx, 0).get_type(ctx)).is_some()
            && elementwise(ctx, op)
            && !native_leafwise(ctx, op))
}

/// Ops with an x64 lowering on packed f16 (`F16X8`/`F16X16`) leaves.
fn half_wide_op(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    any!(
        LoadOp, StoreOp, FreezeOp, BrOp, CondBrOp, FPExtOp, FPTruncOp, ConstantOp, ZeroOp,
        PoisonOp, UndefOp
    ) || (native_f16() && f16_native_arith(ctx, op))
}

fn native_f16() -> bool {
    crate::types::NATIVE_F16.load(std::sync::atomic::Ordering::Relaxed)
}

/// f16 vector ops with an AVX512-FP16 lowering.
fn f16_native_arith(ctx: &Context, op: Ptr<Operation>) -> bool {
    let id = Operation::get_opid(op, ctx);
    macro_rules! any {
        ($($t:ty),*) => { false $(|| id == <$t>::get_opid_static())* };
    }
    any!(FAddOp, FSubOp, FMulOp, FDivOp)
        || Operation::get_op::<CallIntrinsicOp>(op, ctx).is_some_and(|c| {
            let n = String::from(c.get_attr_llvm_intrinsic_name(ctx).unwrap().clone());
            ["llvm.fma", "llvm.fmuladd"].iter().any(|k| {
                n.strip_prefix(k)
                    .is_some_and(|r| r.is_empty() || r.starts_with('.'))
            })
        })
}
