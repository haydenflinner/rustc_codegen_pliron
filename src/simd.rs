//! Portable SIMD intrinsics, scalarized lane-by-lane into pliron
//! extractelement/insertelement + scalar ops. The Cranelift lowering
//! flattens vectors into per-lane values, so this costs nothing extra there.

use pliron::r#type::TypeHandle;
use pliron::value::Value;
use pliron_llvm::ops::InsertElementOp;
use rustc_abi::Signedness;
use rustc_codegen_ssa::common::{IntPredicate, RealPredicate};
use rustc_codegen_ssa::mir::operand::{OperandRef, OperandValue};
use rustc_codegen_ssa::traits::*;
use rustc_middle::ty::Ty;

use crate::builder::Builder;
use crate::context::ConstVal;

#[derive(Clone, Copy)]
struct Elem {
    signed: bool,
    float: bool,
}

impl<'a, 'tcx> Builder<'a, 'tcx> {
    fn elem_of(&self, t: Ty<'tcx>) -> (u64, Elem) {
        let (n, et) = t.simd_size_and_type(self.tcx);
        (
            n,
            Elem {
                signed: et.signedness() == Signedness::Signed,
                float: et.is_floating_point(),
            },
        )
    }

    /// The scalar lane of a splat: a `pliron.vsplat`, or a constant vector
    /// whose lanes are all equal.
    fn splat_lane(&self, v: Value) -> Option<Value> {
        if let Some(ConstVal::Agg(ids)) = self.cval(v) {
            let first = self.const_to_opt_u128(*ids.first()?, false)?;
            return ids
                .iter()
                .all(|&i| self.const_to_opt_u128(i, false) == Some(first))
                .then_some(ids[0]);
        }
        // Constant vectors from MIR (`Simd::splat(4)` folded at -O) arrive
        // as raw little-endian lane bytes.
        if let Some(ConstVal::Bytes(b)) = self.cval(v) {
            let crate::types::TyK::Vector(e, n) = self.cx.kind(self.cx.ty_of(v)) else {
                return None;
            };
            let w = (self.elem_bits(e) / 8) as usize;
            if w == 0 || b.len() != w * n as usize {
                return None;
            }
            let lane = |k: usize| b[k * w..(k + 1) * w].iter().rev().fold(0u128, |a, &x| a << 8 | x as u128);
            let first = lane(0);
            return (1..n as usize).all(|k| lane(k) == first).then(|| self.const_uint_big(e, first));
        }
        let op = v.defining_op()?;
        if self.st.borrow().intrinsics.get(op).map(|s| s.as_str()) != Some("pliron.vsplat") {
            return None;
        }
        Some(op.deref(&self.cx.pctx.borrow()).get_operand(&self.cx.pctx.borrow(), 0))
    }

    fn aarch64(&self) -> bool {
        self.tcx.sess.target.arch == rustc_target::spec::Arch::AArch64
    }

    /// Bit width of an integer element type (0 otherwise).
    fn elem_bits(&self, t: TypeHandle) -> u32 {
        match self.cx.kind(t) {
            crate::types::TyK::Int(w) => w,
            _ => 0,
        }
    }

    /// Whether `ty` lowers to native Cranelift SIMD values.
    pub(crate) fn native(&self, ty: TypeHandle) -> bool {
        match self.cx.kind(ty) {
            crate::types::TyK::Vector(e, n) => {
                crate::types::vec_parts(&self.cx.pctx.borrow(), e, n as u64).is_some()
            }
            _ => false,
        }
    }

    /// Whether `ty` is a native vector whose total width is a multiple of 128 bits
    /// (128/256/512 bits — excludes 64-bit vectors that x64 ISLE lacks).
    fn native_128(&self, ty: TypeHandle) -> bool {
        if !self.native(ty) {
            return false;
        }
        let (sz, _) = crate::types::size_align(&self.cx.pctx.borrow(), ty);
        sz >= 16 && sz.is_multiple_of(16)
    }

    /// Whether `ty` is an exact 128-bit native vector (16 bytes). Required for
    /// cross-lane/reducing ops (`vshuffle`, `vhigh_bits`) that cannot split
    /// independently across 128-bit halves like lane-wise ops do.
    fn exact_128(&self, ty: TypeHandle) -> bool {
        self.native(ty) && crate::types::size_align(&self.cx.pctx.borrow(), ty).0 == 16
    }

    /// Whether `ty` is an exact 256-bit native vector (32 bytes).
    fn exact_256(&self, ty: TypeHandle) -> bool {
        self.native(ty) && crate::types::size_align(&self.cx.pctx.borrow(), ty).0 == 32
    }

    fn lane(&mut self, v: Value, i: u64) -> Value {
        let idx = self.const_i32(i as i32);
        self.extract_element(v, idx)
    }

    fn lanes(&mut self, v: Value, n: u64) -> Vec<Value> {
        (0..n).map(|i| self.lane(v, i)).collect()
    }

    /// Lanes of a SIMD argument, which may be an immediate vector value or a
    /// memory-referenced one (non-native lane counts lower to `Memory`).
    fn arg_lanes(&mut self, arg: &OperandRef<'tcx, Value>) -> Vec<Value> {
        match arg.val {
            OperandValue::Immediate(v) => self.lanes(v, self.elem_of(arg.layout.ty).0),
            OperandValue::Ref(place) => {
                let vty = self.immediate_backend_type(arg.layout);
                let et_rust = arg.layout.ty.simd_size_and_type(self.tcx).1;
                let et = self.immediate_backend_type(self.layout_of(et_rust));
                let offs = crate::types::leaves(&self.pctx.borrow(), vty);
                offs.into_iter()
                    .map(|(off, _)| {
                        let offv = self.const_usize(off);
                        let p = self.inbounds_ptradd(place.llval, offv);
                        self.load(et, p, place.align)
                    })
                    .collect()
            }
            _ => vec![],
        }
    }

    fn build_vec(&mut self, ty: TypeHandle, vals: Vec<Value>) -> Value {
        let mut v = self.const_undef(ty);
        for (i, e) in vals.into_iter().enumerate() {
            let idx = self.const_i32(i as i32);
            v = self.mk(|c| InsertElementOp::new(c, v, e, idx));
        }
        v
    }

    fn nonzero(&mut self, x: Value) -> Value {
        let z = self.const_null(self.val_ty(x));
        self.icmp(IntPredicate::IntNE, x, z)
    }

    fn lane_bin(&mut self, op: &str, e: Elem, x: Value, y: Value) -> Option<Value> {
        Some(match (op, e.float) {
            ("add", false) => self.add(x, y),
            ("add", true) => self.fadd(x, y),
            ("sub", false) => self.sub(x, y),
            ("sub", true) => self.fsub(x, y),
            ("mul", false) => self.mul(x, y),
            ("mul", true) => self.fmul(x, y),
            ("div", true) => self.fdiv(x, y),
            ("div", false) if e.signed => self.sdiv(x, y),
            ("div", false) => self.udiv(x, y),
            ("rem", true) => self.frem(x, y),
            ("rem", false) if e.signed => self.srem(x, y),
            ("rem", false) => self.urem(x, y),
            ("shl", _) => self.shl(x, y),
            ("shr", _) if e.signed => self.ashr(x, y),
            ("shr", _) => self.lshr(x, y),
            ("and", _) => self.and(x, y),
            ("or", _) => self.or(x, y),
            ("xor", _) => self.xor(x, y),
            ("min" | "fmin", _) | ("max" | "fmax", _) => {
                let is_min = op.ends_with("min");
                if e.float {
                    // minnum/maxnum: a NaN operand yields the other operand.
                    let y_nan = self.fcmp(RealPredicate::RealUNO, y, y);
                    let ord = self.fcmp(
                        if is_min {
                            RealPredicate::RealOLT
                        } else {
                            RealPredicate::RealOGT
                        },
                        x,
                        y,
                    );
                    let best = self.select(ord, x, y);
                    self.select(y_nan, x, best)
                } else {
                    let p = match (is_min, e.signed) {
                        (true, true) => IntPredicate::IntSLT,
                        (true, false) => IntPredicate::IntULT,
                        (false, true) => IntPredicate::IntSGT,
                        (false, false) => IntPredicate::IntUGT,
                    };
                    let c = self.icmp(p, x, y);
                    self.select(c, x, y)
                }
            }
            _ => return None,
        })
    }

    fn lane_cmp(&mut self, op: &str, e: Elem, x: Value, y: Value) -> Option<Value> {
        Some(if e.float {
            let p = match op {
                "eq" => RealPredicate::RealOEQ,
                "ne" => RealPredicate::RealUNE,
                "lt" => RealPredicate::RealOLT,
                "le" => RealPredicate::RealOLE,
                "gt" => RealPredicate::RealOGT,
                "ge" => RealPredicate::RealOGE,
                _ => return None,
            };
            self.fcmp(p, x, y)
        } else {
            use IntPredicate::*;
            let p = match (op, e.signed) {
                ("eq", _) => IntEQ,
                ("ne", _) => IntNE,
                ("lt", true) => IntSLT,
                ("lt", false) => IntULT,
                ("le", true) => IntSLE,
                ("le", false) => IntULE,
                ("gt", true) => IntSGT,
                ("gt", false) => IntUGT,
                ("ge", true) => IntSGE,
                ("ge", false) => IntUGE,
                _ => return None,
            };
            self.icmp(p, x, y)
        })
    }

    fn lane_cast(&mut self, x: Value, from: Elem, to: Elem, to_ty: TypeHandle) -> Value {
        match (from.float, to.float) {
            (false, false) => self.intcast(
                x,
                to_ty,
                if from.signed {
                    Signedness::Signed
                } else {
                    Signedness::Unsigned
                },
            ),
            (false, true) if from.signed => self.sitofp(x, to_ty),
            (false, true) => self.uitofp(x, to_ty),
            (true, false) if to.signed => self.fptosi(x, to_ty),
            (true, false) => self.fptoui(x, to_ty),
            (true, true) => {
                let (fw, tw) = (self.float_width(self.val_ty(x)), self.float_width(to_ty));
                if fw < tw {
                    self.fpext(x, to_ty)
                } else if fw > tw {
                    self.fptrunc(x, to_ty)
                } else {
                    x
                }
            }
        }
    }

    /// Returns `None` for SIMD intrinsics that aren't implemented yet.
    // r[impl front.simd.native]
    pub fn simd_intrinsic(
        &mut self,
        name: &str,
        args: &[OperandRef<'tcx, Value>],
        ret_rty: Ty<'tcx>,
        ret: TypeHandle,
        span: rustc_span::Span,
        instance: rustc_middle::ty::Instance<'tcx>,
    ) -> Option<Value> {
        let a = |i: usize| args[i].immediate();
        let op = name.strip_prefix("simd_")?;

        // Mirror the LLVM backend's `generic_simd_intrinsic` validation:
        // emit `InvalidMonomorphization` diagnostics for ill-typed arguments
        // rather than panicking during lowering.
        use rustc_codegen_ssa::diagnostics::{
            ExpectedPointerMutability, InvalidMonomorphization as IM,
        };
        use rustc_middle::ty;
        let name_sym = rustc_span::Symbol::intern(name);
        macro_rules! fail {
            ($err:expr) => {{
                self.tcx.dcx().emit_err($err);
                return Some(self.const_undef(ret));
            }};
        }
        macro_rules! require {
            ($cond:expr, $err:expr) => {
                if !$cond {
                    fail!($err)
                }
            };
        }
        macro_rules! require_simd {
            ($ty:expr, $variant:ident) => {{
                require!(
                    $ty.is_simd(),
                    IM::$variant {
                        span,
                        name: name_sym,
                        ty: $ty
                    }
                );
                $ty.simd_size_and_type(self.tcx)
            }};
        }

        let base = op.strip_suffix("_dyn").unwrap_or(op);
        if base == "splat" {
            let (out_len, out_ty) = require_simd!(ret_rty, SimdReturn);
            require!(
                args[0].layout.ty == out_ty,
                IM::ExpectedVectorElementType {
                    span,
                    name: name_sym,
                    expected_element: out_ty,
                    vector_type: ret_rty
                }
            );
            return Some(self.vector_splat(out_len, a(0)));
        }
        if base == "select_bitmask" {
            require_simd!(args[1].layout.ty, SimdArgument);
            let (len, _) = args[1].layout.ty.simd_size_and_type(self.tcx);
            let expected_int_bits = (len.max(8) - 1).next_power_of_two();
            let expected_bytes = len / 8 + u64::from(!len.is_multiple_of(8));
            let mask_ty = args[0].layout.ty;
            let ok = match mask_ty.kind() {
                ty::Int(i) => i.bit_width() == Some(expected_int_bits),
                ty::Uint(i) => i.bit_width() == Some(expected_int_bits),
                ty::Array(elem, l) => {
                    matches!(elem.kind(), ty::Uint(ty::UintTy::U8))
                        && l.try_to_target_usize(self.tcx).unwrap_or(u64::MAX) == expected_bytes
                }
                _ => false,
            };
            require!(
                ok,
                IM::InvalidBitmask {
                    span,
                    name: name_sym,
                    mask_ty,
                    expected_int_bits,
                    expected_bytes
                }
            );
        }

        // Every intrinsic below takes a SIMD vector as its first argument
        // (`select_bitmask` was handled above; `splat` returned already).
        let in_ty = args[0].layout.ty;
        let (in_len, in_elem) = if base == "select_bitmask" {
            (0, in_ty)
        } else if base == "select" {
            // The mask is the "argument" for select diagnostics in cg_llvm.
            require_simd!(in_ty, SimdArgument)
        } else {
            require_simd!(in_ty, SimdInput)
        };
        match base {
            "eq" | "ne" | "lt" | "le" | "gt" | "ge" => {
                let (out_len, out_ty) = require_simd!(ret_rty, SimdReturn);
                require!(
                    out_len == in_len,
                    IM::ReturnLengthInputType {
                        span,
                        name: name_sym,
                        in_len,
                        in_ty,
                        ret_ty: ret_rty,
                        out_len
                    }
                );
                require!(
                    out_ty.is_integral(),
                    IM::ReturnIntegerType {
                        span,
                        name: name_sym,
                        ret_ty: ret_rty,
                        out_ty
                    }
                );
            }
            "and" | "or" | "xor" | "shl" | "shr" => {
                require!(
                    in_elem.is_integral(),
                    IM::UnsupportedOperation {
                        span,
                        name: name_sym,
                        in_ty,
                        in_elem
                    }
                );
            }
            "saturating_add" | "saturating_sub" => {
                require!(
                    in_elem.is_integral(),
                    IM::ExpectedVectorElementType {
                        span,
                        name: name_sym,
                        expected_element: in_elem,
                        vector_type: in_ty
                    }
                );
            }
            "bswap" | "bitreverse" | "ctlz" | "ctpop" | "cttz" | "carryless_mul" | "funnel_shl"
            | "funnel_shr" => {
                require!(
                    in_elem.is_integral(),
                    IM::UnsupportedOperation {
                        span,
                        name: name_sym,
                        in_ty,
                        in_elem
                    }
                );
            }
            "cast" => {
                let (out_len, _) = require_simd!(ret_rty, SimdReturn);
                require!(
                    out_len == in_len,
                    IM::ReturnLengthInputType {
                        span,
                        name: name_sym,
                        in_len,
                        in_ty,
                        ret_ty: ret_rty,
                        out_len
                    }
                );
            }
            "select" => {
                require!(
                    in_elem.is_integral(),
                    IM::MaskWrongElementType {
                        span,
                        name: name_sym,
                        ty: in_elem
                    }
                );
                let (v_len, _) = require_simd!(args[1].layout.ty, SimdArgument);
                require_simd!(args[2].layout.ty, SimdArgument);
                require!(
                    v_len == in_len,
                    IM::MismatchedLengths {
                        span,
                        name: name_sym,
                        m_len: in_len,
                        v_len
                    }
                );
            }
            "insert" => {
                require!(
                    args[2].layout.ty == in_elem,
                    IM::InsertedType {
                        span,
                        name: name_sym,
                        in_elem,
                        in_ty,
                        out_ty: args[2].layout.ty
                    }
                );
                if name == "simd_insert"
                    && let Some(ConstVal::Bits(bits)) = self.cval(a(1))
                {
                    require!(
                        bits < in_len as u128,
                        IM::SimdIndexOutOfBounds {
                            span,
                            name: name_sym,
                            arg_idx: 1,
                            total_len: in_len as u128
                        }
                    );
                }
            }
            "extract" => {
                require!(
                    ret_rty == in_elem,
                    IM::ReturnType {
                        span,
                        name: name_sym,
                        in_elem,
                        in_ty,
                        ret_ty: ret_rty
                    }
                );
                if name == "simd_extract"
                    && let Some(ConstVal::Bits(bits)) = self.cval(a(1))
                {
                    require!(
                        bits < in_len as u128,
                        IM::SimdIndexOutOfBounds {
                            span,
                            name: name_sym,
                            arg_idx: 1,
                            total_len: in_len as u128
                        }
                    );
                }
            }
            "shuffle" | "shuffle_const_generic" => {
                let idx_len = if name == "simd_shuffle_const_generic" {
                    instance.args[2].expect_const().to_branch().len() as u64
                } else {
                    let idx_ty = args[2].layout.ty;
                    if idx_ty.is_simd()
                        && matches!(
                            idx_ty.simd_size_and_type(self.tcx).1.kind(),
                            ty::Uint(ty::UintTy::U32)
                        )
                    {
                        idx_ty.simd_size_and_type(self.tcx).0
                    } else {
                        fail!(IM::SimdShuffle {
                            span,
                            name: name_sym,
                            ty: idx_ty
                        })
                    }
                };
                let (out_len, out_ty) = require_simd!(ret_rty, SimdReturn);
                require!(
                    out_len == idx_len,
                    IM::ReturnLength {
                        span,
                        name: name_sym,
                        in_len: idx_len,
                        ret_ty: ret_rty,
                        out_len
                    }
                );
                require!(
                    in_elem == out_ty,
                    IM::ReturnElement {
                        span,
                        name: name_sym,
                        in_elem,
                        in_ty,
                        ret_ty: ret_rty,
                        out_ty
                    }
                );
                let total_len = u128::from(in_len) * 2;
                if name == "simd_shuffle_const_generic" {
                    for (i, c) in instance.args[2]
                        .expect_const()
                        .to_branch()
                        .iter()
                        .enumerate()
                    {
                        if u128::from(c.to_leaf().to_u32()) >= total_len {
                            fail!(IM::SimdIndexOutOfBounds {
                                span,
                                name: name_sym,
                                arg_idx: i as u64,
                                total_len
                            });
                        }
                    }
                } else if let Some(ConstVal::Agg(ids)) = self.cval(a(2)) {
                    for (i, id) in ids.iter().enumerate() {
                        if self
                            .const_to_opt_u128(*id, true)
                            .is_some_and(|k| k >= total_len)
                        {
                            fail!(IM::SimdIndexOutOfBounds {
                                span,
                                name: name_sym,
                                arg_idx: i as u64,
                                total_len
                            });
                        }
                    }
                }
            }
            "masked_load" | "masked_store" => {
                let pointer_ty = args[1].layout.ty;
                let values_ty = args[2].layout.ty;
                let (values_len, values_elem) = require_simd!(values_ty, SimdThird);
                require!(
                    values_len == in_len,
                    IM::ThirdArgumentLength {
                        span,
                        name: name_sym,
                        in_len,
                        in_ty,
                        arg_ty: values_ty,
                        out_len: values_len
                    }
                );
                if base == "masked_load" {
                    require_simd!(ret_rty, SimdReturn);
                    require!(
                        ret_rty == values_ty,
                        IM::ExpectedReturnType {
                            span,
                            name: name_sym,
                            in_ty: values_ty,
                            ret_ty: ret_rty
                        }
                    );
                }
                let mutability = if base == "masked_store" {
                    ExpectedPointerMutability::Mut
                } else {
                    ExpectedPointerMutability::Not
                };
                require!(
                    matches!(pointer_ty.kind(), ty::RawPtr(p_ty, m) if p_ty == values_elem
                        && (matches!(mutability, ExpectedPointerMutability::Not) || m.is_mut())),
                    IM::ExpectedElementType {
                        span,
                        name: name_sym,
                        expected_element: values_elem,
                        second_arg: pointer_ty,
                        in_elem: values_elem,
                        in_ty: values_ty,
                        mutability
                    }
                );
                require!(
                    in_elem.is_integral(),
                    IM::MaskWrongElementType {
                        span,
                        name: name_sym,
                        ty: in_elem
                    }
                );
            }
            "gather" | "scatter" => {
                let ptrs_ty = args[1].layout.ty;
                let mask_ty = args[2].layout.ty;
                let (ptrs_len, ptr_elem) = require_simd!(ptrs_ty, SimdSecond);
                let (mask_len, mask_elem) = require_simd!(mask_ty, SimdThird);
                require!(
                    ptrs_len == in_len,
                    IM::SecondArgumentLength {
                        span,
                        name: name_sym,
                        in_len,
                        in_ty,
                        arg_ty: ptrs_ty,
                        out_len: ptrs_len
                    }
                );
                require!(
                    mask_len == in_len,
                    IM::ThirdArgumentLength {
                        span,
                        name: name_sym,
                        in_len,
                        in_ty,
                        arg_ty: mask_ty,
                        out_len: mask_len
                    }
                );
                if base == "gather" {
                    require!(
                        ret_rty == in_ty,
                        IM::ExpectedReturnType {
                            span,
                            name: name_sym,
                            in_ty,
                            ret_ty: ret_rty
                        }
                    );
                }
                let mutability = if base == "scatter" {
                    ExpectedPointerMutability::Mut
                } else {
                    ExpectedPointerMutability::Not
                };
                require!(
                    matches!(ptr_elem.kind(), ty::RawPtr(p_ty, _) if p_ty == in_elem),
                    IM::ExpectedElementType {
                        span,
                        name: name_sym,
                        expected_element: ptr_elem,
                        second_arg: ptrs_ty,
                        in_elem,
                        in_ty,
                        mutability
                    }
                );
                require!(
                    mask_elem.is_integral(),
                    IM::MaskWrongElementType {
                        span,
                        name: name_sym,
                        ty: mask_elem
                    }
                );
            }
            "bitmask" => {
                let expected_int_bits = (in_len.max(8) - 1).next_power_of_two();
                let expected_bytes = in_len / 8 + u64::from(!in_len.is_multiple_of(8));
                let ok = match ret_rty.kind() {
                    ty::Int(i) => i.bit_width() == Some(expected_int_bits),
                    ty::Uint(i) => i.bit_width() == Some(expected_int_bits),
                    ty::Array(elem, l) => {
                        matches!(elem.kind(), ty::Uint(ty::UintTy::U8))
                            && l.try_to_target_usize(self.tcx).unwrap_or(u64::MAX) == expected_bytes
                    }
                    _ => false,
                };
                require!(
                    ok,
                    IM::CannotReturn {
                        span,
                        name: name_sym,
                        ret_ty: ret_rty,
                        expected_int_bits,
                        expected_bytes
                    }
                );
            }
            _ if base.starts_with("reduce_") => {
                // cg_llvm's structure: all/any take no ReturnType check (the
                // non-int mask element is reported first); every other reduce
                // checks ret == elem before the op-type check.
                if !matches!(base, "reduce_all" | "reduce_any") {
                    require!(
                        ret_rty == in_elem,
                        IM::ReturnType {
                            span,
                            name: name_sym,
                            in_elem,
                            in_ty,
                            ret_ty: ret_rty
                        }
                    );
                }
                let int_only = !matches!(
                    base,
                    "reduce_add"
                        | "reduce_mul"
                        | "reduce_add_ordered"
                        | "reduce_mul_ordered"
                        | "reduce_add_unordered"
                        | "reduce_mul_unordered"
                );
                require!(
                    if int_only {
                        in_elem.is_integral()
                    } else {
                        matches!(in_elem.kind(), ty::Int(_) | ty::Uint(_) | ty::Float(_))
                    },
                    IM::UnsupportedSymbol {
                        span,
                        name: name_sym,
                        symbol: name_sym,
                        in_ty,
                        in_elem,
                        ret_ty: ret_rty
                    }
                );
            }
            _ => {}
        }

        if op == "expose_provenance" || op == "with_exposed_provenance" {
            let (_n, _) = self.elem_of(ret_rty);
            let et = self.element_type(ret);
            let xs = self.arg_lanes(&args[0]);
            let out = xs
                .into_iter()
                .map(|x| {
                    if op == "expose_provenance" {
                        self.ptrtoint(x, et)
                    } else {
                        self.inttoptr(x, et)
                    }
                })
                .collect();
            return Some(self.build_vec(ret, out));
        }
        if op == "cast_ptr" {
            // Opaque pointers: pointer-to-pointer lane casts are no-ops.
            return Some(a(0));
        }
        // `select_bitmask` takes an integer mask first; its arm uses `args[1]`.
        let (n, e) = if args[0].layout.ty.is_simd() {
            self.elem_of(args[0].layout.ty)
        } else {
            (
                0,
                Elem {
                    signed: false,
                    float: false,
                },
            )
        };
        match base {
            "add" | "sub" | "mul" | "div" | "rem" | "shl" | "shr" | "and" | "or" | "xor"
            | "fmin" | "fmax" | "minimum_number_nsz" | "maximum_number_nsz" => {
                let op = match base {
                    "minimum_number_nsz" => "fmin",
                    "maximum_number_nsz" => "fmax",
                    o => o,
                };
                // Native integer vector shifts by a splat amount: Cranelift
                // shifts a vector by one scalar, so pass the splat's lane.
                // Per-lane emulation of memchr's `vshrn_n_u16` (a shift
                // then a narrowing cast) dominated serde_json's escape
                // scan (`skip_to_escape`: 1,322 instructions vs LLVM's 181).
                if self.native(ret)
                    && !e.float
                    && matches!(op, "shl" | "shr")
                    && (self.aarch64() || self.native_128(ret))
                {
                    if let Some(k) = self.splat_lane(a(1)) {
                        let name = match (op, e.signed) {
                            ("shl", _) => "pliron.vshl",
                            ("shr", true) => "pliron.vshr.s",
                            _ => "pliron.vshr.u",
                        };
                        return Some(self.intrinsic(name, ret, &[a(0), k]));
                    }
                    // Not visibly a splat yet (`vdupq_n_u16` is a call until
                    // inlining): a whole-vector shift; lowering finds the
                    // splat then, or shifts lane by lane.
                    let (x, y) = (a(0), a(1));
                    return Some(match (op, e.signed) {
                        ("shl", _) => self.shl(x, y),
                        ("shr", true) => self.ashr(x, y),
                        _ => self.lshr(x, y),
                    });
                }
                if self.native(ret) {
                    let (x, y) = (a(0), a(1));
                    let eb = self.elem_bits(self.element_type(ret));
                    let r = match (op, e.float) {
                        ("add", false) => Some(self.add(x, y)),
                        ("sub", false) => Some(self.sub(x, y)),
                        ("mul", false) if eb >= 16 && self.native_128(ret) => Some(self.mul(x, y)),
                        ("and", false) => Some(self.and(x, y)),
                        ("or", false) => Some(self.or(x, y)),
                        ("xor", false) => Some(self.xor(x, y)),
                        ("min", false) if eb <= 32 && self.native_128(ret) => Some(self.intrinsic(
                            if e.signed { "pliron.vsmin" } else { "pliron.vumin" },
                            ret,
                            &[x, y],
                        )),
                        ("max", false) if eb <= 32 && self.native_128(ret) => Some(self.intrinsic(
                            if e.signed { "pliron.vsmax" } else { "pliron.vumax" },
                            ret,
                            &[x, y],
                        )),
                        ("add", true) => Some(self.fadd(x, y)),
                        ("sub", true) => Some(self.fsub(x, y)),
                        ("mul", true) => Some(self.fmul(x, y)),
                        ("div", true) => Some(self.fdiv(x, y)),
                        ("fmin", true)
                            if self.native_128(ret)
                                && pliron_cfg::env_is("PLIRON_VSIMD_FMINMAX", "1")
                                && !pliron_cfg::env_is("PLIRON_FMINMAX", "0") =>
                        {
                            Some(self.intrinsic("llvm.minnum", ret, &[x, y]))
                        }
                        ("fmax", true)
                            if self.native_128(ret)
                                && pliron_cfg::env_is("PLIRON_VSIMD_FMINMAX", "1")
                                && !pliron_cfg::env_is("PLIRON_FMINMAX", "0") =>
                        {
                            Some(self.intrinsic("llvm.maxnum", ret, &[x, y]))
                        }
                        _ => None,
                    };
                    if r.is_some() {
                        return r;
                    }
                }
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for (x, y) in xs.into_iter().zip(ys) {
                    out.push(self.lane_bin(op, e, x, y)?);
                }
                Some(self.build_vec(ret, out))
            }
            "saturating_add" | "saturating_sub" => {
                if self.native_128(ret)
                    && !e.float
                    && matches!(self.elem_bits(self.element_type(ret)), 8 | 16)
                {
                    let name = match (base, e.signed) {
                        ("saturating_add", true) => "pliron.vsadd_sat",
                        ("saturating_add", false) => "pliron.vuadd_sat",
                        ("saturating_sub", true) => "pliron.vssub_sat",
                        _ => "pliron.vusub_sat",
                    };
                    return Some(self.intrinsic(name, ret, &[a(0), a(1)]));
                }
                let sym = if base == "saturating_add" {
                    "add"
                } else {
                    "sub"
                };
                let llvm = format!("llvm.{}{sym}.sat", if e.signed { "s" } else { "u" });
                let et = self.element_type(ret);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let out = xs
                    .into_iter()
                    .zip(ys)
                    .map(|(x, y)| self.intrinsic(&llvm, et, &[x, y]))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "neg" => {
                if self.native_128(ret) {
                    if e.float {
                        return Some(self.fneg(a(0)));
                    } else {
                        let z = self.const_null(ret);
                        return Some(self.sub(z, a(0)));
                    }
                }
                let xs = self.arg_lanes(&args[0]);
                let out = xs
                    .into_iter()
                    .map(|x| if e.float { self.fneg(x) } else { self.neg(x) })
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "fabs" | "fsqrt" | "floor" | "ceil" | "trunc" | "round_ties_even" | "ctpop"
            | "ctlz" | "cttz" | "bswap" | "bitreverse" | "round" => {
                let i = match base {
                    "fsqrt" => "llvm.sqrt".to_string(),
                    "round_ties_even" => "llvm.roundeven".to_string(),
                    o => format!("llvm.{o}"),
                };
                if self.native_128(ret)
                    && matches!(
                        base,
                        "fabs" | "fsqrt" | "floor" | "ceil" | "trunc" | "round_ties_even"
                    )
                {
                    return Some(self.intrinsic(&i, ret, &[a(0)]));
                }
                let et = self.element_type(ret);
                let xs = self.arg_lanes(&args[0]);
                let out = xs
                    .into_iter()
                    .map(|x| self.intrinsic(&i, et, &[x]))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "eq" | "ne" | "lt" | "le" | "gt" | "ge"
                if self.native(self.val_ty(a(0))) && self.native(ret) =>
            {
                let k = if e.float {
                    "f"
                } else if e.signed {
                    "s"
                } else {
                    "u"
                };
                Some(self.intrinsic(&format!("pliron.vcmp.{base}.{k}"), ret, &[a(0), a(1)]))
            }
            "select"
                if matches!(args[0].val, OperandValue::Immediate(v) if self.native(self.val_ty(v)))
                    && self.native(ret) =>
            {
                Some(self.intrinsic("pliron.vbitselect", ret, &[a(0), a(1), a(2)]))
            }
            "bitmask"
                if matches!(args[0].val, OperandValue::Immediate(v) if self.native(self.val_ty(v)))
                    && self.int_width(ret).is_some() =>
            {
                Some(self.intrinsic("pliron.vhigh_bits", ret, &[a(0)]))
            }
            "eq" | "ne" | "lt" | "le" | "gt" | "ge" => {
                let et = self.element_type(ret);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for (x, y) in xs.into_iter().zip(ys) {
                    let c = self.lane_cmp(base, e, x, y)?;
                    out.push(self.sext(c, et));
                }
                Some(self.build_vec(ret, out))
            }
            "select" => {
                let (ms, xs, ys) = (
                    self.arg_lanes(&args[0]),
                    self.arg_lanes(&args[1]),
                    self.arg_lanes(&args[2]),
                );
                let mut out = Vec::new();
                for ((m, x), y) in ms.into_iter().zip(xs).zip(ys) {
                    let c = self.nonzero(m);
                    out.push(self.select(c, x, y));
                }
                Some(self.build_vec(ret, out))
            }
            "select_bitmask" => {
                let (rn, _) = self.elem_of(args[1].layout.ty);
                let m = match args[0].val {
                    OperandValue::Immediate(v) => v,
                    OperandValue::Ref(place) => {
                        // `[u8; N]` mask: load it as one integer.
                        let nbytes = rn / 8 + u64::from(!rn.is_multiple_of(8));
                        let mt = self.cx.type_ix((nbytes * 8).next_power_of_two());
                        self.load(mt, place.llval, place.align)
                    }
                    _ => return None,
                };
                let mt = self.val_ty(m);
                let (xs, ys) = (self.arg_lanes(&args[1]), self.arg_lanes(&args[2]));
                let mut out = Vec::new();
                for (i, (x, y)) in xs.into_iter().zip(ys).enumerate() {
                    let sh = self.const_uint(mt, i as u64);
                    let b = self.lshr(m, sh);
                    let one = self.const_uint(mt, 1);
                    let b = self.and(b, one);
                    let c = self.nonzero(b);
                    out.push(self.select(c, x, y));
                }
                Some(self.build_vec(ret, out))
            }
            "gather" => {
                // Masked-off lanes load their fallback value from a stack slot,
                // so every lane can load unconditionally.
                let (_, ety) = ret_rty.simd_size_and_type(self.tcx);
                let el = self.layout_of(ety);
                let (size, align) = (el.size, el.align);
                let et = self.element_type(ret);
                let slot = self.alloca(size * n, align);
                let (vs, ps, ms) = (
                    self.arg_lanes(&args[0]),
                    self.arg_lanes(&args[1]),
                    self.arg_lanes(&args[2]),
                );
                let mut out = Vec::new();
                for (i, ((v, p), m)) in vs.into_iter().zip(ps).zip(ms).enumerate() {
                    let off = self.const_usize(size.bytes() * i as u64);
                    let fb = self.inbounds_ptradd(slot, off);
                    self.store(v, fb, align);
                    let c = self.nonzero(m);
                    let p = self.select(c, p, fb);
                    out.push(self.load(et, p, align));
                }
                Some(self.build_vec(ret, out))
            }
            "scatter" => {
                // (values, ptrs, mask): lane i stores to ptrs[i] iff mask[i].
                // Masked-off lanes store into a scratch slot, so every lane
                // can store unconditionally.
                let (_, ety) = args[0].layout.ty.simd_size_and_type(self.tcx);
                let el = self.layout_of(ety);
                let (size, align) = (el.size, el.align);
                let slot = self.alloca(size, align);
                for (v, p, m) in self
                    .lanes(a(0), n)
                    .into_iter()
                    .zip(self.arg_lanes(&args[1]))
                    .zip(self.arg_lanes(&args[2]))
                    .map(|((v, p), m)| (v, p, m))
                {
                    let c = self.nonzero(m);
                    let p = self.select(c, p, slot);
                    self.store(v, p, align);
                }
                Some(self.const_undef(ret))
            }
            "masked_load" => {
                // (mask, ptr, fallback): lane i = ptr[i] iff mask[i], else
                // fallback[i]. Same trick as gather: masked-off lanes load
                // the fallback out of a stack slot.
                let (_, ety) = ret_rty.simd_size_and_type(self.tcx);
                let el = self.layout_of(ety);
                let (size, align) = (el.size, el.align);
                let et = self.element_type(ret);
                let slot = self.alloca(size * n, align);
                let mut out = Vec::new();
                for (i, (m, v)) in self
                    .lanes(a(0), n)
                    .into_iter()
                    .zip(self.arg_lanes(&args[2]))
                    .enumerate()
                {
                    let off = self.const_usize(size.bytes() * i as u64);
                    let fb = self.inbounds_ptradd(slot, off);
                    self.store(v, fb, align);
                    let c = self.nonzero(m);
                    let lp = self.inbounds_ptradd(a(1), off);
                    let p = self.select(c, lp, fb);
                    out.push(self.load(et, p, align));
                }
                Some(self.build_vec(ret, out))
            }
            "masked_store" => {
                // (mask, ptr, values): lane i stores values[i] to ptr[i] iff
                // mask[i]; masked-off lanes store into a scratch slot.
                let (_, ety) = args[2].layout.ty.simd_size_and_type(self.tcx);
                let el = self.layout_of(ety);
                let (size, align) = (el.size, el.align);
                let slot = self.alloca(size, align);
                for (i, (m, v)) in self
                    .lanes(a(0), n)
                    .into_iter()
                    .zip(self.arg_lanes(&args[2]))
                    .enumerate()
                {
                    let off = self.const_usize(size.bytes() * i as u64);
                    let c = self.nonzero(m);
                    let lp = self.inbounds_ptradd(a(1), off);
                    let p = self.select(c, lp, slot);
                    self.store(v, p, align);
                }
                Some(self.const_undef(ret))
            }
            "funnel_shl" | "funnel_shr" => {
                // llvm.fshl/fshr: concat(a,b) as a 2W-bit int shifted by
                // s mod W; keep the high (shl) or low (shr) W bits.
                let et = self.element_type(ret);
                let w = self.int_width(et).expect("int elem");
                let wide = self.type_ix(w * 2);
                let wm = self.const_uint(et, w - 1);
                let wv = self.const_uint(wide, w);
                let mut out = Vec::new();
                for ((x, y), s) in self
                    .lanes(a(0), n)
                    .into_iter()
                    .zip(self.arg_lanes(&args[1]))
                    .zip(self.arg_lanes(&args[2]))
                {
                    let s = self.and(s, wm);
                    let s = self.intcast(s, wide, Signedness::Unsigned);
                    let xw = self.intcast(x, wide, Signedness::Unsigned);
                    let xw = self.shl(xw, wv);
                    let yw = self.intcast(y, wide, Signedness::Unsigned);
                    let cat = self.or(xw, yw);
                    let r = if base == "funnel_shl" {
                        let r = self.shl(cat, s);
                        self.lshr(r, wv)
                    } else {
                        self.lshr(cat, s)
                    };
                    out.push(self.intcast(r, et, Signedness::Unsigned));
                }
                Some(self.build_vec(ret, out))
            }
            "fsin" | "fcos" | "fexp" | "fexp2" | "flog" | "flog2" | "flog10" => {
                // libm per lane, matching the scalar mapping in intrinsic.rs.
                let f = base.strip_prefix('f').unwrap();
                let et = self.element_type(ret);
                let name = if self.float_width(et) == 32 {
                    format!("{f}f")
                } else {
                    f.to_string()
                };
                let out = self
                    .arg_lanes(&args[0])
                    .into_iter()
                    .map(|x| self.call_sym(&name, et, &[x]))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "fma" | "relaxed_fma" => {
                let et = self.element_type(ret);
                // A memory-laid-out `Simd` (non-power-of-two lanes) has no
                // vector immediate: per lane.
                if pliron_cfg::env_is("PLIRON_VEC_FMA", "1")
                    && !self.st.borrow().target.is_wasm()
                    && matches!(self.float_width(et), 32 | 64)
                    && args.iter().all(|x| matches!(x.val, OperandValue::Immediate(_)))
                {
                    return Some(self.intrinsic("llvm.fma", ret, &[a(0), a(1), a(2)]));
                }
                let (xs, ys, zs) = (
                    self.arg_lanes(&args[0]),
                    self.arg_lanes(&args[1]),
                    self.arg_lanes(&args[2]),
                );
                let out = xs
                    .into_iter()
                    .zip(ys)
                    .zip(zs)
                    .map(|((x, y), z)| self.intrinsic("llvm.fma", et, &[x, y, z]))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "extract" => Some(self.extract_element(a(0), a(1))),
            "insert" => {
                let (v, idx, x) = (a(0), a(1), a(2));
                Some(self.mk(|c| InsertElementOp::new(c, v, x, idx)))
            }
            "shuffle" | "shuffle_const_generic" => {
                let ids: Vec<u64> = if name == "simd_shuffle_const_generic" {
                    instance.args[2]
                        .expect_const()
                        .to_branch()
                        .iter()
                        .map(|c| c.to_leaf().to_u32() as u64)
                        .collect()
                } else {
                    let Some(ConstVal::Agg(ids)) = self.cval(a(2)) else {
                        return None;
                    };
                    ids.iter()
                        .map(|i| self.const_to_opt_u128(*i, false).unwrap_or(u128::MAX) as u64)
                        .collect()
                };
                let in_ty = self.val_ty(a(0));
                let bytes = if self.exact_128(in_ty) && self.exact_128(ret) {
                    16
                } else if self.exact_256(in_ty) && self.exact_256(ret) {
                    32
                } else {
                    0
                };
                if bytes != 0 && ids.len() as u64 == n && (bytes as u64).is_multiple_of(n) {
                    let eb = bytes / n as usize;
                    let mut mask = vec![0u8; bytes];
                    for (j, &raw_k) in ids.iter().enumerate() {
                        let k = if raw_k < 2 * n { raw_k as usize } else { 0 };
                        for b in 0..eb {
                            mask[j * eb + b] = (k * eb + b) as u8;
                        }
                    }
                    let mut sym = String::with_capacity("pliron.vshuffle.".len() + 2 * bytes);
                    sym.push_str("pliron.vshuffle.");
                    for byte in mask {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        sym.push(HEX[(byte >> 4) as usize] as char);
                        sym.push(HEX[(byte & 0xf) as usize] as char);
                    }
                    return Some(self.intrinsic(&sym, ret, &[a(0), a(1)]));
                }
                if pliron_cfg::env_is("PLIRON_SIMD_VHALVES", "1") {
                    // 128 + 128 -> 256 half-aligned concatenation (`_mm256_set_m128i`,
                    // `_mm256_castsi128_si256`): lower to `pliron.vconcat` instead of
                    // scalar extract/insert chains.
                    if self.exact_128(in_ty) && self.exact_256(ret) && ids.len() as u64 == 2 * n {
                        let half_src = |slice: &[u64]| -> Option<pliron::value::Value> {
                            if slice.iter().enumerate().all(|(j, &k)| k == j as u64) {
                                Some(a(0))
                            } else if slice.iter().enumerate().all(|(j, &k)| k == n + j as u64) {
                                Some(a(1))
                            } else if let Some(&k0) = slice.first()
                                && slice.iter().all(|&k| k == k0)
                            {
                                // Constant-zero / uniform-splat half (e.g. stdarch's
                                // `_mm256_castsi128_si256` = `simd_shuffle(a, ZERO, [0, 1, 2, 2])`).
                                let src = if k0 < n { a(0) } else { a(1) };
                                let uniform = match self.cval(src) {
                                    Some(ConstVal::Zero) => true,
                                    Some(ConstVal::Agg(els)) => els
                                        .first()
                                        .is_some_and(|e0| els.iter().all(|e| e == e0)),
                                    _ => false,
                                };
                                uniform.then_some(src)
                            } else {
                                None
                            }
                        };
                        let nu = n as usize;
                        if let (Some(lo), Some(hi)) = (half_src(&ids[..nu]), half_src(&ids[nu..])) {
                            return Some(self.intrinsic("pliron.vconcat", ret, &[lo, hi]));
                        }
                    }
                    // 256 -> 128 half-aligned extraction (`_mm256_extracti128_si256`,
                    // `_mm256_castsi256_si128`): lower to `pliron.vextract_{lo,hi}`.
                    if self.exact_256(in_ty)
                        && self.exact_128(ret)
                        && n.is_multiple_of(2)
                        && ids.len() as u64 == n / 2
                    {
                        let h = n / 2;
                        let is_seq = |start: u64| {
                            ids.iter().enumerate().all(|(j, &k)| k == start + j as u64)
                        };
                        if is_seq(0) {
                            return Some(self.intrinsic("pliron.vextract_lo", ret, &[a(0)]));
                        }
                        if is_seq(h) {
                            return Some(self.intrinsic("pliron.vextract_hi", ret, &[a(0)]));
                        }
                        if is_seq(n) {
                            return Some(self.intrinsic("pliron.vextract_lo", ret, &[a(1)]));
                        }
                        if is_seq(n + h) {
                            return Some(self.intrinsic("pliron.vextract_hi", ret, &[a(1)]));
                        }
                    }
                }
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for k in ids {
                    out.push(if k < n {
                        xs[k as usize]
                    } else {
                        ys[(k - n) as usize]
                    });
                }
                Some(self.build_vec(ret, out))
            }
            "bitmask" => {
                let int_ret = self.int_width(ret).is_some();
                let src_ty = self.val_ty(a(0));
                if int_ret && !e.float && self.exact_128(src_ty) {
                    let m = self.intrinsic("pliron.vhigh_bits", self.type_i32(), &[a(0)]);
                    return Some(self.intcast(m, ret, Signedness::Unsigned));
                }
                let xs = self.arg_lanes(&args[0]);
                let acc_ty = if int_ret {
                    ret
                } else {
                    let nbytes = n / 8 + u64::from(!n.is_multiple_of(8));
                    self.cx.type_ix((nbytes * 8).next_power_of_two())
                };
                let mut acc = self.const_null(acc_ty);
                for (i, x) in xs.into_iter().enumerate() {
                    let lt = self.val_ty(x);
                    let w = self.int_width(lt).expect("int lane");
                    let sh = self.const_uint(lt, w - 1);
                    let b = self.lshr(x, sh);
                    let b = self.intcast(b, acc_ty, Signedness::Unsigned);
                    let s = self.const_uint(acc_ty, i as u64);
                    let b = self.shl(b, s);
                    acc = self.or(acc, b);
                }
                if int_ret {
                    Some(acc)
                } else {
                    let nbytes = n / 8 + u64::from(!n.is_multiple_of(8));
                    let i8t = self.cx.type_i8();
                    let mut agg = self.const_undef(ret);
                    for j in 0..nbytes {
                        let sh = self.const_uint(acc_ty, j * 8);
                        let byte = self.lshr(acc, sh);
                        let byte = self.intcast(byte, i8t, Signedness::Unsigned);
                        agg = self.insert_value(agg, byte, j);
                    }
                    Some(agg)
                }
            }
            "reduce_any" | "reduce_all" => {
                let xs = self.arg_lanes(&args[0]);
                let mut acc = self.const_bool(base == "reduce_all");
                for x in xs {
                    let c = self.nonzero(x);
                    acc = if base == "reduce_all" {
                        self.and(acc, c)
                    } else {
                        self.or(acc, c)
                    };
                }
                Some(acc)
            }
            _ if base.starts_with("reduce_") => {
                let r = base.strip_prefix("reduce_").unwrap();
                let (r, ordered) = match r.strip_suffix("_ordered") {
                    Some(r) => (r, true),
                    None => (r.strip_suffix("_unordered").unwrap_or(r), false),
                };
                let xs = self.arg_lanes(&args[0]);
                let mut it = xs.into_iter();
                let mut acc = if ordered { a(1) } else { it.next()? };
                for x in it {
                    acc = self.lane_bin(r, e, acc, x)?;
                }
                Some(acc)
            }
            "cast" | "as" => {
                let (_, to) = self.elem_of(ret_rty);
                let et = self.element_type(ret);
                // Native integer-vector -> float-vector conversion. Use the
                // intrinsic argument's formal vector type rather than
                // the type of the SSA value that happened to reach it. x86's
                // `as_i32x8()`/`as_f32x8()` transmutes often leave the value
                // typed as the integer stdarch wrapper (or as a memory ref):
                // `_mm256_cvtepi32_ps` then fell through to eight scalar
                // extracts/converts/inserts even though the operation is one
                // packed convert. Loading the formal type is exact — it is
                // the type the intrinsic was invoked on — and a same-width
                // bitcast covers an immediate with the wrapper's lane order.
                let src = self.immediate_backend_type(args[0].layout);
                if !e.float && to.float && self.native_128(src) && self.native_128(ret) {
                    let (fw, tw) = (
                        self.elem_bits(self.element_type(src)),
                        self.float_width(et) as u32,
                    );
                    if (fw == 32 && tw == 32) || (fw == 64 && tw == 64) {
                        let x = match args[0].val {
                            OperandValue::Immediate(v) => Some(self.bitcast(v, src)),
                            OperandValue::Ref(place) => {
                                Some(self.load(src, place.llval, place.align))
                            }
                            _ => None,
                        };
                        if let Some(x) = x {
                            let intr = if e.signed {
                                "pliron.vfcvt_from_sint"
                            } else {
                                "pliron.vfcvt_from_uint"
                            };
                            return Some(self.intrinsic(intr, ret, &[x]));
                        }
                    }
                }
                // Native int vector truncated to half-width lanes (memchr's
                // movemask: i16x8 -> i8x8): one native narrow, not lanes.
                if !e.float
                    && !to.float
                    && self.aarch64()
                    && self.native(src)
                    && self.native(ret)
                {
                    let (fw, tw) = (self.elem_bits(self.element_type(src)), self.elem_bits(et));
                    // The lowering narrows a 128-bit vector to a 64-bit one.
                    let full = matches!(self.cx.kind(src), crate::types::TyK::Vector(_, n) if n as u32 * fw == 128);
                    if full && (fw == 16 || fw == 32) && tw * 2 == fw {
                        return Some(self.intrinsic("pliron.vtrunc", ret, &[a(0)]));
                    }
                }
                let xs = self.arg_lanes(&args[0]);
                let out = xs
                    .into_iter()
                    .map(|x| self.lane_cast(x, e, to, et))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            _ => None,
        }
    }

    /// Lane-wise emulation of the `llvm.x86.*` SIMD intrinsics that
    /// runtime-dispatching crates (aho-corasick, half, ...) actually reach.
    pub fn llvm_x86_intrinsic(
        &mut self,
        name: &str,
        args: &[OperandRef<'tcx, Value>],
        ret_rty: Ty<'tcx>,
        ret: TypeHandle,
    ) -> Option<Value> {
        use rustc_codegen_ssa::common::RealPredicate::*;
        let a = |i: usize| args[i].immediate();
        match name {
            "llvm.x86.ssse3.pshuf.b.128" | "llvm.x86.avx2.pshuf.b" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vpshufb", ret, &[a(0), a(1)]));
                }
                // out[i] = b[i] & 0x80 ? 0 : a[16 * (i / 16) + (b[i] & 15)]
                let (n, _) = self.elem_of(ret_rty);
                let one = rustc_abi::Align::ONE;
                let slot = self.alloca(rustc_abi::Size::from_bytes(n), one);
                self.store(a(0), slot, one);
                let (i8t, isz) = (self.type_i8(), self.type_isize());
                let zero = self.const_u8(0);
                let bs = self.arg_lanes(&args[1]);
                let mut out = Vec::new();
                for (i, b) in bs.into_iter().enumerate() {
                    let m = self.const_u8(0x0f);
                    let idx = self.and(b, m);
                    let idx = self.zext(idx, isz);
                    let base = self.const_usize(i as u64 / 16 * 16);
                    let off = self.add(idx, base);
                    let p = self.inbounds_ptradd(slot, off);
                    let v = self.load(i8t, p, one);
                    let hb = self.const_u8(0x80);
                    let h = self.and(b, hb);
                    let c = self.nonzero(h);
                    out.push(self.select(c, zero, v));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.pclmulqdq" | "llvm.x86.pclmulqdq.256" | "llvm.x86.pclmulqdq.512" => {
                if name == "llvm.x86.pclmulqdq"
                    && self.exact_128(ret)
                    && pliron_cfg::env_is("PLIRON_X64_PCLMULQDQ", "1")
                {
                    return Some(self.intrinsic("pliron.vpclmulqdq", ret, &[a(0), a(1), a(2)]));
                }
                // Per 128-bit lane: carry-less multiply of the qwords picked by imm bits 0 and 4.
                // At -O0 the immediate arrives as a runtime `IMM8 as u8`, so select on it.
                let imm = a(2);
                let (m0, m4) = (self.const_u8(1), self.const_u8(0x10));
                let (b0, b4) = (self.and(imm, m0), self.and(imm, m4));
                let (hi_a, hi_b) = (self.nonzero(b0), self.nonzero(b4));
                let (n, _) = self.elem_of(ret_rty);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let stub = self.cx.llvm_intrinsic_stub("pliron.clmul64");
                let (i64t, void) = (self.type_i64(), self.type_void());
                let al = rustc_abi::Align::EIGHT;
                let slot = self.alloca(rustc_abi::Size::from_bytes(16), al);
                let eight = self.const_usize(8);
                let mut out = Vec::new();
                for l in 0..n as usize / 2 {
                    let x = self.select(hi_a, xs[2 * l + 1], xs[2 * l]);
                    let y = self.select(hi_b, ys[2 * l + 1], ys[2 * l]);
                    self.call_sym(&stub, void, &[x, y, slot]);
                    out.push(self.load(i64t, slot, al));
                    let hi = self.inbounds_ptradd(slot, eight);
                    out.push(self.load(i64t, hi, al));
                }
                Some(self.build_vec(ret, out))
            }
            // aarch64 byte-table lookups `tbl1..4`/`tbx1..4` (`vqtbl1q_u8`, ...)
            // as CLIF `swizzle`s (`lower.rs`, `pliron.va64.tbl*`). Without
            // `PLIRON_A64_TBL` the 16-byte forms call `asm.rs` stubs and the
            // 8-byte ones trap.
            n if (n.starts_with("llvm.aarch64.neon.tbl") || n.starts_with("llvm.aarch64.neon.tbx"))
                && (n.ends_with(".v16i8") || n.ends_with(".v8i8"))
                && pliron_cfg::env_is("PLIRON_A64_TBL", "1")
                && self.native(ret) =>
            {
                let op = n.split('.').nth(3).unwrap();
                let xs: Vec<Value> = (0..args.len()).map(a).collect();
                Some(self.intrinsic(&format!("pliron.va64.{op}"), ret, &xs))
            }
            // FEAT_SHA3's three-way and rotating ops are bitwise: generic IR
            // (they were `brk #1`). `s`/`u` forms are the same bits.
            n if (n.starts_with("llvm.aarch64.crypto.eor3")
                || n.starts_with("llvm.aarch64.crypto.bcax")
                || n == "llvm.aarch64.crypto.rax1"
                || n == "llvm.aarch64.crypto.xar")
                && pliron_cfg::env_is("PLIRON_A64_CRYPTO", "1")
                && self.exact_128(ret) =>
            {
                Some(match n {
                    "llvm.aarch64.crypto.rax1" | "llvm.aarch64.crypto.xar" => {
                        // rax1: a ^ rotl(b, 1); xar: rotr(a ^ b, imm) on 64-bit lanes.
                        let (v, right) = if n.ends_with("rax1") {
                            (a(1), self.const_i64(63))
                        } else {
                            // xar's rotate amount is an immediate, but a
                            // runtime value at -O0: mask it either way.
                            let x = self.xor(a(0), a(1));
                            let k = a(2); // i64 (`IMM6 as i64`)
                            let m = self.const_i64(63);
                            (x, self.and(k, m))
                        };
                        let (c64, m) = (self.const_i64(64), self.const_i64(63));
                        let left = self.sub(c64, right);
                        let left = self.and(left, m);
                        let hi = self.intrinsic("pliron.vshl", ret, &[v, left]);
                        let lo = self.intrinsic("pliron.vshr.u", ret, &[v, right]);
                        let rot = self.or(hi, lo);
                        if n.ends_with("rax1") { self.xor(a(0), rot) } else { rot }
                    }
                    _ if n.contains(".eor3") => {
                        let x = self.xor(a(0), a(1));
                        self.xor(x, a(2))
                    }
                    _ => {
                        let nc = self.not(a(2));
                        let x = self.and(a(1), nc);
                        self.xor(a(0), x)
                    }
                })
            }
            // aarch64 cryptographic extension (FEAT_AES/SHA1/SHA256/SHA512/PMULL):
            // one CLIF op each (`a64_*`, vendored Cranelift), one instruction on
            // aarch64. Without `PLIRON_A64_CRYPTO` they are calls to the
            // `.word` stubs of `asm.rs`.
            n if (n.starts_with("llvm.aarch64.crypto.") || n == "llvm.aarch64.neon.pmull64")
                && pliron_cfg::env_is("PLIRON_A64_CRYPTO", "1")
                && (n == "llvm.aarch64.crypto.sha1h" || self.exact_128(ret)) =>
            {
                let op = n.rsplit('.').next().unwrap();
                let ops = [
                    "aese", "aesd", "aesmc", "aesimc", "sha1c", "sha1p", "sha1m", "sha1h",
                    "sha1su0", "sha1su1", "sha256h", "sha256h2", "sha256su0", "sha256su1",
                    "sha512h", "sha512h2", "sha512su0", "sha512su1", "pmull64",
                ];
                if !ops.contains(&op) {
                    return None;
                }
                let xs: Vec<Value> = (0..args.len()).map(a).collect();
                Some(self.intrinsic(&format!("pliron.va64.{op}"), ret, &xs))
            }
            "llvm.x86.sha256rnds2" | "llvm.x86.sha256msg1" | "llvm.x86.sha256msg2" => {
                if self.exact_128(ret) {
                    let v = match name {
                        "llvm.x86.sha256rnds2" => self.intrinsic(
                            "pliron.vsha256rnds2",
                            ret,
                            &[a(0), a(1), a(2)],
                        ),
                        "llvm.x86.sha256msg1" => {
                            self.intrinsic("pliron.vsha256msg1", ret, &[a(0), a(1)])
                        }
                        _ => self.intrinsic("pliron.vsha256msg2", ret, &[a(0), a(1)]),
                    };
                    return Some(v);
                }
                // SHA-NI ops in plain i32 IR (lane i is element i).
                // σ0(x)=ror7^ror18^shr3, σ1(x)=ror17^ror19^shr10,
                // Σ0(x)=ror2^ror13^ror22, Σ1(x)=ror6^ror11^ror25.
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                if name == "llvm.x86.sha256rnds2" {
                    // Two rounds of SHA-256; arg2 lanes 0/1 carry W+K.
                    // arg0 supplies the (C,D,G,H) state, arg1 the (A,B,E,F).
                    let ks = self.arg_lanes(&args[2]);
                    let (mut a, mut b, mut c, mut d) = (ys[3], ys[2], xs[3], xs[2]);
                    let (mut e, mut f, mut g, mut h) = (ys[1], ys[0], xs[1], xs[0]);
                    for i in 0..2 {
                        let bs1 = sha_ror_sum(self, e, &[6, 11, 25]);
                        let ef = self.and(e, f);
                        let ne = self.not(e);
                        let neg = self.and(ne, g);
                        let ch = self.xor(ef, neg);
                        let bs0 = sha_ror_sum(self, a, &[2, 13, 22]);
                        let ab = self.and(a, b);
                        let ac = self.and(a, c);
                        let bc = self.and(b, c);
                        let abac = self.xor(ab, ac);
                        let maj = self.xor(abac, bc);
                        let hbs1 = self.add(h, bs1);
                        let chk = self.add(ch, ks[i]);
                        let t1 = self.add(hbs1, chk);
                        let t2 = self.add(bs0, maj);
                        h = g;
                        g = f;
                        f = e;
                        e = self.add(t1, d);
                        d = c;
                        c = b;
                        b = a;
                        a = self.add(t1, t2);
                    }
                    Some(self.build_vec(ret, vec![f, e, b, a]))
                } else if name == "llvm.x86.sha256msg1" {
                    // lane i: W_i += σ0(W_{i+1}); top lane adds σ0(src top).
                    let s = sha_sigma(self, ys[0], 7, 18, 3);
                    let l3 = self.add(xs[3], s);
                    let s = sha_sigma(self, xs[3], 7, 18, 3);
                    let l2 = self.add(xs[2], s);
                    let s = sha_sigma(self, xs[2], 7, 18, 3);
                    let l1 = self.add(xs[1], s);
                    let s = sha_sigma(self, xs[1], 7, 18, 3);
                    let l0 = self.add(xs[0], s);
                    Some(self.build_vec(ret, vec![l0, l1, l2, l3]))
                } else {
                    // msg2: σ1 of the running top word; right-to-left, using
                    // updated values. σ1(x)=ror17^ror19^shr10.
                    // W16=x0+σ1(src W14), W17=x1+σ1(src W15),
                    // W18=x2+σ1(W16), W19=x3+σ1(W17).
                    let s = sha_sigma(self, ys[2], 17, 19, 10);
                    let l0 = self.add(xs[0], s);
                    let s = sha_sigma(self, ys[3], 17, 19, 10);
                    let l1 = self.add(xs[1], s);
                    let s = sha_sigma(self, l0, 17, 19, 10);
                    let l2 = self.add(xs[2], s);
                    let s = sha_sigma(self, l1, 17, 19, 10);
                    let l3 = self.add(xs[3], s);
                    Some(self.build_vec(ret, vec![l0, l1, l2, l3]))
                }
            }
            "llvm.x86.sse.max.ps"
            | "llvm.x86.sse2.max.pd"
            | "llvm.x86.avx.max.ps.256"
            | "llvm.x86.avx.max.pd.256"
            | "llvm.x86.avx512.max.ps.512"
            | "llvm.x86.avx512.max.pd.512" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vfmax_x86", ret, &[a(0), a(1)]));
                }
                // maxps returns the second operand unless a > b (NaNs, +-0).
                let (_n, _) = self.elem_of(ret_rty);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for (x, y) in xs.into_iter().zip(ys) {
                    let c = self.fcmp(RealOGT, x, y);
                    out.push(self.select(c, x, y));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse.min.ps"
            | "llvm.x86.sse2.min.pd"
            | "llvm.x86.avx.min.ps.256"
            | "llvm.x86.avx.min.pd.256"
            | "llvm.x86.avx512.min.ps.512"
            | "llvm.x86.avx512.min.pd.512" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vfmin_x86", ret, &[a(0), a(1)]));
                }
                // minps returns the second operand unless a < b (NaNs, +-0).
                let (_n, _) = self.elem_of(ret_rty);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for (x, y) in xs.into_iter().zip(ys) {
                    let c = self.fcmp(RealOLT, x, y);
                    out.push(self.select(c, x, y));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx512.mask.cmp.ps.512" | "llvm.x86.avx512.mask.cmp.pd.512" => {
                // (a, b, imm, k, sae) -> integer bitmask of the predicate, ANDed with k.
                let imm = self.const_to_opt_u128(a(2), false)? as u8 & 0xf;
                let (_n, _) = self.elem_of(args[0].layout.ty);
                let mt = self.val_ty(a(3));
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut acc = self.const_int(mt, 0);
                for (i, (x, y)) in xs.into_iter().zip(ys).enumerate() {
                    let bit = match X86_CMP[imm as usize] {
                        RealPredicateFalse => continue,
                        RealPredicateTrue => self.const_int(mt, 1),
                        p => {
                            let c = self.fcmp(p, x, y);
                            self.zext(c, mt)
                        }
                    };
                    let sh = self.const_int(mt, i as i64);
                    let bit = self.shl(bit, sh);
                    acc = self.or(acc, bit);
                }
                Some(self.and(acc, a(3)))
            }
            "llvm.x86.sse.cmp.ps"
            | "llvm.x86.sse2.cmp.pd"
            | "llvm.x86.avx.cmp.ps.256"
            | "llvm.x86.avx.cmp.pd.256" => {
                // Predicates 16..31 only differ in signaling, so the low 4 bits suffice.
                let imm = self.const_to_opt_u128(a(2), false)? as u8 & 0xf;
                let pred = X86_CMP[imm as usize];
                if self.native_128(ret) {
                    let pstr = match pred {
                        RealPredicateFalse => return Some(self.const_null(ret)),
                        RealPredicateTrue => {
                            let (n, _) = self.elem_of(ret_rty);
                            let et = self.element_type(ret);
                            let it = self.type_ix(if name.contains(".ps") { 32 } else { 64 });
                            let ones = self.bitcast(self.const_int(it, -1), et);
                            return Some(self.build_vec(ret, vec![ones; n as usize]));
                        }
                        RealOEQ => "eq",
                        RealUNE => "ne",
                        RealOLT => "lt",
                        RealOLE => "le",
                        RealOGT => "gt",
                        RealOGE => "ge",
                        RealUNO => "uno",
                        RealORD => "ord",
                        RealONE => "one",
                        RealUEQ => "ueq",
                        RealULT => "ult",
                        RealULE => "ule",
                        RealUGT => "ugt",
                        RealUGE => "uge",
                    };
                    return Some(self.intrinsic(&format!("pliron.vcmp.{pstr}.f"), ret, &[a(0), a(1)]));
                }
                let (_n, _) = self.elem_of(ret_rty);
                let et = self.element_type(ret);
                let it = self.type_ix(if name.contains(".ps") { 32 } else { 64 });
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::new();
                for (x, y) in xs.into_iter().zip(ys) {
                    let m = match pred {
                        RealPredicateFalse => self.const_int(it, 0),
                        RealPredicateTrue => self.const_int(it, -1),
                        p => {
                            let c = self.fcmp(p, x, y);
                            self.sext(c, it)
                        }
                    };
                    out.push(self.bitcast(m, et));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.vcvtps2ph.128" => {
                // <4 x f32> -> low 4 lanes of <8 x i16>; callers use round-to-nearest.
                let (f16, i16t) = (self.type_f16(), self.type_i16());
                let xs = self.arg_lanes(&args[0]);
                let mut out = Vec::new();
                for x in xs {
                    let h = self.fptrunc(x, f16);
                    out.push(self.bitcast(h, i16t));
                }
                for _ in 0..4 {
                    out.push(self.const_i16(0));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse3.ldu.dq" | "llvm.x86.avx.ldu.dq.256" => {
                Some(self.load(ret, a(0), rustc_abi::Align::ONE))
            }
            "llvm.x86.sse2.pmulh.w"
            | "llvm.x86.avx2.pmulh.w"
            | "llvm.x86.sse2.pmulhu.w"
            | "llvm.x86.avx2.pmulhu.w" => {
                let signed = !name.contains("pmulhu");
                let (i32t, i16t) = (self.type_i32(), self.type_i16());
                let sh16 = self.const_i32(16);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len());
                for (x, y) in xs.into_iter().zip(ys) {
                    let (xw, yw) = if signed {
                        (self.sext(x, i32t), self.sext(y, i32t))
                    } else {
                        (self.zext(x, i32t), self.zext(y, i32t))
                    };
                    let p = self.mul(xw, yw);
                    let hi = self.lshr(p, sh16);
                    out.push(self.trunc(hi, i16t));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.ssse3.pmul.hr.sw.128" | "llvm.x86.avx2.pmul.hr.sw" => {
                // PMULHRSW: ((sext(a) * sext(b) >> 14) + 1) >> 1, the low 16
                // bits (Intel SDM; -32768 * -32768 wraps to -32768). zune-jpeg's
                // AVX2 IDCT; it was a `ud2` stub (image on x86-64, 2026-12-23).
                let (i32t, i16t) = (self.type_i32(), self.type_i16());
                let (sh14, one) = (self.const_i32(14), self.const_i32(1));
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len());
                for (x, y) in xs.into_iter().zip(ys) {
                    let (xw, yw) = (self.sext(x, i32t), self.sext(y, i32t));
                    let p = self.mul(xw, yw);
                    let t = self.ashr(p, sh14);
                    let t = self.add(t, one);
                    let t = self.ashr(t, one);
                    out.push(self.trunc(t, i16t));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse2.pmadd.wd" | "llvm.x86.avx2.pmadd.wd" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vpmaddwd", ret, &[a(0), a(1)]));
                }
                let i32t = self.type_i32();
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len() / 2);
                for i in 0..xs.len() / 2 {
                    let a0 = self.sext(xs[2 * i], i32t);
                    let b0 = self.sext(ys[2 * i], i32t);
                    let p0 = self.mul(a0, b0);
                    let a1 = self.sext(xs[2 * i + 1], i32t);
                    let b1 = self.sext(ys[2 * i + 1], i32t);
                    let p1 = self.mul(a1, b1);
                    out.push(self.add(p0, p1));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.ssse3.pmadd.ub.sw.128" | "llvm.x86.avx2.pmadd.ub.sw" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vpmaddubsw", ret, &[a(0), a(1)]));
                }
                // Pairwise unsigned-byte * signed-byte, sum adjacent pairs,
                // signed-saturate to i16 (Intel SDM PMADDUBSW/VPMADDUBSW).
                let (i32t, i16t) = (self.type_i32(), self.type_i16());
                let c_lo = self.const_int(i32t, -32768);
                let c_hi = self.const_int(i32t, 32767);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len() / 2);
                for i in 0..xs.len() / 2 {
                    let a0 = self.zext(xs[2 * i], i32t);
                    let b0 = self.sext(ys[2 * i], i32t);
                    let p0 = self.mul(a0, b0);
                    let a1 = self.zext(xs[2 * i + 1], i32t);
                    let b1 = self.sext(ys[2 * i + 1], i32t);
                    let p1 = self.mul(a1, b1);
                    let sum = self.add(p0, p1);
                    let lt = self.icmp(IntPredicate::IntSLT, sum, c_lo);
                    let c1 = self.select(lt, c_lo, sum);
                    let gt = self.icmp(IntPredicate::IntSGT, c1, c_hi);
                    let c2 = self.select(gt, c_hi, c1);
                    out.push(self.trunc(c2, i16t));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse2.psad.bw" | "llvm.x86.avx2.psad.bw" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vpsadbw", ret, &[a(0), a(1)]));
                }
                // Sum of 8 unsigned-byte absolute differences per 64-bit lane,
                // zero-extended to i64 (Intel SDM PSADBW/VPSADBW).
                let i64t = self.type_i64();
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len() / 8);
                for i in 0..xs.len() / 8 {
                    let mut acc = self.const_int(i64t, 0);
                    for j in 0..8 {
                        let x = self.zext(xs[8 * i + j], i64t);
                        let y = self.zext(ys[8 * i + j], i64t);
                        let lt = self.icmp(IntPredicate::IntULT, x, y);
                        let d1 = self.sub(y, x);
                        let d2 = self.sub(x, y);
                        let diff = self.select(lt, d1, d2);
                        acc = self.add(acc, diff);
                    }
                    out.push(acc);
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx.vzeroupper" | "llvm.x86.sse2.pause" => Some(self.const_undef(ret)),
            "llvm.x86.ssse3.psign.b.128"
            | "llvm.x86.ssse3.psign.w.128"
            | "llvm.x86.ssse3.psign.d.128"
            | "llvm.x86.avx2.psign.b"
            | "llvm.x86.avx2.psign.w"
            | "llvm.x86.avx2.psign.d" => {
                // Negate a if b < 0, zero if b == 0, keep a if b > 0 (Intel SDM PSIGN).
                let et = self.element_type(ret);
                let zero = self.const_int(et, 0);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len());
                for (x, y) in xs.into_iter().zip(ys) {
                    let neg_x = self.sub(zero, x);
                    let lt0 = self.icmp(IntPredicate::IntSLT, y, zero);
                    let eq0 = self.icmp(IntPredicate::IntEQ, y, zero);
                    let t = self.select(lt0, neg_x, x);
                    out.push(self.select(eq0, zero, t));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse2.packsswb.128"
            | "llvm.x86.avx2.packsswb"
            | "llvm.x86.sse2.packssdw.128"
            | "llvm.x86.avx2.packssdw"
            | "llvm.x86.sse2.packuswb.128"
            | "llvm.x86.avx2.packuswb"
            | "llvm.x86.sse41.packusdw"
            | "llvm.x86.avx2.packusdw" => {
                if self.native_128(ret) {
                    let op = if name.contains("packus") {
                        "pliron.vunarrow"
                    } else {
                        "pliron.vsnarrow"
                    };
                    return Some(self.intrinsic(op, ret, &[a(0), a(1)]));
                }
                let is_wb = name.contains("wb");
                let is_us = name.contains("packus");
                let (in_ty, out_ty, lo, hi): (TypeHandle, TypeHandle, i64, i64) = if is_wb {
                    if is_us {
                        (self.type_i16(), self.type_i8(), 0, 255)
                    } else {
                        (self.type_i16(), self.type_i8(), -128, 127)
                    }
                } else if is_us {
                    (self.type_i32(), self.type_i16(), 0, 65535)
                } else {
                    (self.type_i32(), self.type_i16(), -32768, 32767)
                };
                let c_lo = self.const_int(in_ty, lo);
                let c_hi = self.const_int(in_ty, hi);
                let (xs, ys) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let in_elem_bytes = if is_wb { 2 } else { 4 };
                let chunks = (xs.len() * in_elem_bytes) / 16;
                let per = xs.len() / chunks;
                let mut out = Vec::with_capacity(xs.len() * 2);
                for ch in 0..chunks {
                    for src in [&xs, &ys] {
                        for &x in &src[ch * per..(ch + 1) * per] {
                            let lt = self.icmp(IntPredicate::IntSLT, x, c_lo);
                            let c1 = self.select(lt, c_lo, x);
                            let gt = self.icmp(IntPredicate::IntSGT, c1, c_hi);
                            let c2 = self.select(gt, c_hi, c1);
                            out.push(self.trunc(c2, out_ty));
                        }
                    }
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx2.gather.d.d"
            | "llvm.x86.avx2.gather.d.d.256"
            | "llvm.x86.avx2.gather.d.q"
            | "llvm.x86.avx2.gather.d.q.256"
            | "llvm.x86.avx2.gather.q.d"
            | "llvm.x86.avx2.gather.q.d.256"
            | "llvm.x86.avx2.gather.q.q"
            | "llvm.x86.avx2.gather.q.q.256"
            | "llvm.x86.avx2.gather.d.pd"
            | "llvm.x86.avx2.gather.d.pd.256"
            | "llvm.x86.avx2.gather.q.pd"
            | "llvm.x86.avx2.gather.q.pd.256"
            | "llvm.x86.avx2.gather.d.ps"
            | "llvm.x86.avx2.gather.d.ps.256"
            | "llvm.x86.avx2.gather.q.ps"
            | "llvm.x86.avx2.gather.q.ps.256" => {
                // Scalarized AVX2 gather emulation: for each lane `i`, test the
                // MSB of `mask[i]`; only branch to load `*(base + sext(off[i]) * scale)`
                // when set (masked-off lanes must never fault), else keep `src[i]`.
                // `q.d` and `q.ps` have fewer index lanes than result lanes; Intel
                // SDM specifies upper result lanes are always zeroed.
                let (_, ret_elem) = self.elem_of(args[0].layout.ty);
                let et = self.element_type(ret);
                let elem_bytes = if name.contains(".pd") || name.contains(".q") && !name.contains(".q.d") && !name.contains(".q.ps") {
                    8u64
                } else {
                    4u64
                };
                let it = if elem_bytes == 8 { self.type_i64() } else { self.type_i32() };
                let zero_it = self.const_int(it, 0);
                let zero_et = if ret_elem.float { self.bitcast(zero_it, et) } else { zero_it };
                let off_bits = if name.contains(".gather.q.") { 64u64 } else { 32u64 };
                let isz = self.type_isize();
                let ptr_bits = self.tcx.sess.target.pointer_width as u64;
                let one = rustc_abi::Align::ONE;
                let srcs = self.arg_lanes(&args[0]);
                let base = a(1);
                let offs = self.arg_lanes(&args[2]);
                let masks = self.arg_lanes(&args[3]);
                let scale = self.zext(a(4), isz);
                let slot = self.alloca(rustc_abi::Size::from_bytes(elem_bytes), one);
                let mut out = Vec::with_capacity(srcs.len());
                for i in 0..srcs.len() {
                    if i >= offs.len() {
                        out.push(zero_et);
                        continue;
                    }
                    let m_bits = if ret_elem.float {
                        self.bitcast(masks[i], it)
                    } else {
                        masks[i]
                    };
                    let cond = self.icmp(IntPredicate::IntSLT, m_bits, zero_it);
                    self.store(srcs[i], slot, one);
                    let load_bb = self.append_sibling_block("gather_ld");
                    let join_bb = self.append_sibling_block("gather_jn");
                    self.cond_br(cond, load_bb, join_bb);
                    self.switch_to_block(load_bb);
                    let idx = if off_bits < ptr_bits {
                        self.sext(offs[i], isz)
                    } else if off_bits > ptr_bits {
                        self.trunc(offs[i], isz)
                    } else {
                        offs[i]
                    };
                    let byte_off = self.mul(idx, scale);
                    let p = self.gep(rustc_abi::Size::from_bytes(1), base, byte_off);
                    let val = self.load(et, p, one);
                    self.store(val, slot, one);
                    self.br(join_bb);
                    self.switch_to_block(join_bb);
                    out.push(self.load(et, slot, one));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx2.permd" | "llvm.x86.avx2.permps" => {
                if self.native_128(ret) {
                    return Some(self.intrinsic("pliron.vswizzle", ret, &[a(0), a(1)]));
                }
                let one = rustc_abi::Align::ONE;
                let slot = self.alloca(rustc_abi::Size::from_bytes(32), one);
                self.store(a(0), slot, one);
                let et = self.element_type(ret);
                let isz = self.type_isize();
                let mask7 = self.const_i32(7);
                let two = self.const_usize(2);
                let idxs = self.arg_lanes(&args[1]);
                let mut out = Vec::with_capacity(idxs.len());
                for idx in idxs {
                    let lane = self.and(idx, mask7);
                    let lane = self.zext(lane, isz);
                    let off = self.shl(lane, two);
                    let p = self.inbounds_ptradd(slot, off);
                    out.push(self.load(et, p, one));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx2.psllv.d"
            | "llvm.x86.avx2.psllv.d.256"
            | "llvm.x86.avx2.psllv.q"
            | "llvm.x86.avx2.psllv.q.256"
            | "llvm.x86.avx2.psrlv.d"
            | "llvm.x86.avx2.psrlv.d.256"
            | "llvm.x86.avx2.psrlv.q"
            | "llvm.x86.avx2.psrlv.q.256"
            | "llvm.x86.avx2.psrav.d"
            | "llvm.x86.avx2.psrav.d.256" => {
                let is_q = name.contains(".q");
                let bits = if is_q { 64i64 } else { 32i64 };
                let et = if is_q { self.type_i64() } else { self.type_i32() };
                let c_bits = self.const_int(et, bits);
                let c_mask = self.const_int(et, bits - 1);
                let c_zero = self.const_int(et, 0);
                let (xs, cs) = (self.arg_lanes(&args[0]), self.arg_lanes(&args[1]));
                let mut out = Vec::with_capacity(xs.len());
                for (x, c) in xs.into_iter().zip(cs) {
                    let oob = self.icmp(IntPredicate::IntUGE, c, c_bits);
                    if name.contains("psrav") {
                        let sh = self.select(oob, c_mask, c);
                        out.push(self.ashr(x, sh));
                    } else {
                        let sh = self.and(c, c_mask);
                        let res = if name.contains("psllv") {
                            self.shl(x, sh)
                        } else {
                            self.lshr(x, sh)
                        };
                        out.push(self.select(oob, c_zero, res));
                    }
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse2.psll.w"
            | "llvm.x86.sse2.psll.d"
            | "llvm.x86.sse2.psll.q"
            | "llvm.x86.avx2.psll.w"
            | "llvm.x86.avx2.psll.d"
            | "llvm.x86.avx2.psll.q"
            | "llvm.x86.sse2.psrl.w"
            | "llvm.x86.sse2.psrl.d"
            | "llvm.x86.sse2.psrl.q"
            | "llvm.x86.avx2.psrl.w"
            | "llvm.x86.avx2.psrl.d"
            | "llvm.x86.avx2.psrl.q"
            | "llvm.x86.sse2.psra.w"
            | "llvm.x86.sse2.psra.d"
            | "llvm.x86.avx2.psra.w"
            | "llvm.x86.avx2.psra.d"
            | "llvm.x86.sse2.pslli.w"
            | "llvm.x86.sse2.pslli.d"
            | "llvm.x86.sse2.pslli.q"
            | "llvm.x86.avx2.pslli.w"
            | "llvm.x86.avx2.pslli.d"
            | "llvm.x86.avx2.pslli.q"
            | "llvm.x86.sse2.psrli.w"
            | "llvm.x86.sse2.psrli.d"
            | "llvm.x86.sse2.psrli.q"
            | "llvm.x86.avx2.psrli.w"
            | "llvm.x86.avx2.psrli.d"
            | "llvm.x86.avx2.psrli.q"
            | "llvm.x86.sse2.psrai.w"
            | "llvm.x86.sse2.psrai.d"
            | "llvm.x86.avx2.psrai.w"
            | "llvm.x86.avx2.psrai.d" => {
                // Uniform lane shifts: immediate forms take an i32 count;
                // vector forms read an unsigned 64-bit count from the low 64
                // bits of the 128-bit count operand (Intel SDM PSLL/PSRL/PSRA).
                let (bits, et) = if name.ends_with(".w") {
                    (16i64, self.type_i16())
                } else if name.ends_with(".q") {
                    (64i64, self.type_i64())
                } else {
                    (32i64, self.type_i32())
                };
                let i64t = self.type_i64();
                let is_imm = name.contains("pslli") || name.contains("psrli") || name.contains("psrai");
                let is_ra = name.contains("psra");
                let is_ll = name.contains("psll");
                if self.native_128(ret) {
                    let vop = if is_ra {
                        "pliron.vshr.s"
                    } else if is_ll {
                        "pliron.vshl"
                    } else {
                        "pliron.vshr.u"
                    };
                    if is_imm
                        && let Some(k) = self.const_to_opt_u128(a(1), false)
                    {
                        if k >= bits as u128 {
                            return Some(if is_ra {
                                let sh = self.const_i32((bits - 1) as i32);
                                self.intrinsic(vop, ret, &[a(0), sh])
                            } else {
                                self.const_null(ret)
                            });
                        }
                        let sh = self.const_i32(k as i32);
                        return Some(self.intrinsic(vop, ret, &[a(0), sh]));
                    }
                    let cnt64 = if is_imm {
                        self.zext(a(1), i64t)
                    } else {
                        let cs = self.arg_lanes(&args[1]);
                        let n_lo = (64 / bits) as usize;
                        let mut acc = self.const_int(i64t, 0);
                        for (k, &lane) in cs.iter().take(n_lo).enumerate() {
                            let w = if bits == 64 { lane } else { self.zext(lane, i64t) };
                            let shifted = if k == 0 {
                                w
                            } else {
                                let sh = self.const_int(i64t, (k as i64) * bits);
                                self.shl(w, sh)
                            };
                            acc = self.or(acc, shifted);
                        }
                        acc
                    };
                    let oob = self.icmp(IntPredicate::IntUGE, cnt64, self.const_int(i64t, bits));
                    let i32t = self.type_i32();
                    if is_ra {
                        let s64 = self.select(oob, self.const_int(i64t, bits - 1), cnt64);
                        let sh = self.trunc(s64, i32t);
                        return Some(self.intrinsic(vop, ret, &[a(0), sh]));
                    } else {
                        let m64 = self.and(cnt64, self.const_int(i64t, bits - 1));
                        let sh = self.trunc(m64, i32t);
                        let res = self.intrinsic(vop, ret, &[a(0), sh]);
                        let in_range = self.not(oob);
                        let keep = self.sext(in_range, et);
                        let mask = self.intrinsic("pliron.vsplat", ret, &[keep]);
                        return Some(self.and(res, mask));
                    }
                }
                let cnt64 = if is_imm {
                    self.zext(a(1), i64t)
                } else {
                    let cs = self.arg_lanes(&args[1]);
                    let n_lo = (64 / bits) as usize;
                    let mut acc = self.const_int(i64t, 0);
                    for (k, &lane) in cs.iter().take(n_lo).enumerate() {
                        let w = if bits == 64 { lane } else { self.zext(lane, i64t) };
                        let shifted = if k == 0 {
                            w
                        } else {
                            let sh = self.const_int(i64t, (k as i64) * bits);
                            self.shl(w, sh)
                        };
                        acc = self.or(acc, shifted);
                    }
                    acc
                };
                let oob = self.icmp(IntPredicate::IntUGE, cnt64, self.const_int(i64t, bits));
                let c_zero = self.const_int(et, 0);
                let is_ra = name.contains("psra");
                let is_ll = name.contains("psll");
                let sh = if is_ra {
                    let s64 = self.select(oob, self.const_int(i64t, bits - 1), cnt64);
                    if bits == 64 { s64 } else { self.trunc(s64, et) }
                } else {
                    let m64 = self.and(cnt64, self.const_int(i64t, bits - 1));
                    if bits == 64 { m64 } else { self.trunc(m64, et) }
                };
                let xs = self.arg_lanes(&args[0]);
                let mut out = Vec::with_capacity(xs.len());
                for x in xs {
                    if is_ra {
                        out.push(self.ashr(x, sh));
                    } else {
                        let res = if is_ll { self.shl(x, sh) } else { self.lshr(x, sh) };
                        out.push(self.select(oob, c_zero, res));
                    }
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.avx.round.ps.256" | "llvm.x86.avx.round.pd.256" => {
                // AVX rounding immediate bits 1:0: nearest/floor/ceil/trunc.
                // The remaining bits control exception behavior, which does
                // not change the rounded value.
                let imm = self.const_to_opt_u128(a(1), false)? as u8 & 3;
                let intr = match imm {
                    0 => "llvm.roundeven",
                    1 => "llvm.floor",
                    2 => "llvm.ceil",
                    _ => "llvm.trunc",
                };
                if self.native_128(ret) {
                    return Some(self.intrinsic(intr, ret, &[a(0)]));
                }
                let ft = self.element_type(ret);
                let out = self
                    .arg_lanes(&args[0])
                    .into_iter()
                    .map(|x| self.intrinsic(intr, ft, &[x]))
                    .collect();
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse.rcp.ps"
            | "llvm.x86.avx.rcp.ps.256"
            | "llvm.x86.sse.rcp.ss"
            | "llvm.x86.sse.rsqrt.ps"
            | "llvm.x86.avx.rsqrt.ps.256"
            | "llvm.x86.sse.rsqrt.ss" => {
                let f32t = self.type_f32();
                let one = self.bitcast(self.const_i32(1.0_f32.to_bits() as i32), f32t);
                let is_rsqrt = name.contains("rsqrt");
                let is_ss = name.ends_with(".ss");
                let xs = self.arg_lanes(&args[0]);
                let mut out = Vec::with_capacity(xs.len());
                for (i, x) in xs.into_iter().enumerate() {
                    if is_ss && i > 0 {
                        out.push(x);
                    } else {
                        let d = if is_rsqrt {
                            self.intrinsic("llvm.sqrt", f32t, &[x])
                        } else {
                            x
                        };
                        out.push(self.fdiv(one, d));
                    }
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.sse2.cvtps2dq"
            | "llvm.x86.avx.cvt.ps2dq.256"
            | "llvm.x86.sse2.cvttps2dq"
            | "llvm.x86.avx.cvtt.ps2dq.256" => {
                // Convert packed f32 -> i32 (round-to-nearest-even or truncate).
                // Out-of-range or NaN lanes yield 0x8000_0000 (i32::MIN).
                let trunc = name.contains("cvtt");
                if self.native_128(ret) {
                    let src = if trunc {
                        a(0)
                    } else {
                        let ft = self.val_ty(a(0));
                        self.intrinsic("llvm.roundeven", ft, &[a(0)])
                    };
                    return Some(self.intrinsic("pliron.vcvtt_s32", ret, &[src]));
                }
                let (f32t, i32t) = (self.type_f32(), self.type_i32());
                let lo = self.bitcast(self.const_i32((-2147483648.0_f32).to_bits() as i32), f32t);
                let hi = self.bitcast(self.const_i32(2147483648.0_f32.to_bits() as i32), f32t);
                let zero = self.bitcast(self.const_i32(0), f32t);
                let indef = self.const_i32(i32::MIN);
                let xs = self.arg_lanes(&args[0]);
                let mut out = Vec::with_capacity(xs.len());
                for x in xs {
                    let v = if trunc {
                        x
                    } else {
                        self.intrinsic("llvm.roundeven", f32t, &[x])
                    };
                    let ge = self.fcmp(RealPredicate::RealOGE, v, lo);
                    let lt = self.fcmp(RealPredicate::RealOLT, v, hi);
                    let ok = self.and(ge, lt);
                    let safe = self.select(ok, v, zero);
                    let iv = self.fptosi(safe, i32t);
                    out.push(self.select(ok, iv, indef));
                }
                Some(self.build_vec(ret, out))
            }
            "llvm.x86.aesni.aesenc"
            | "llvm.x86.aesni.aesenc.256"
            | "llvm.x86.aesni.aesenc.512"
            | "llvm.x86.aesni.aesenclast"
            | "llvm.x86.aesni.aesenclast.256"
            | "llvm.x86.aesni.aesenclast.512"
            | "llvm.x86.aesni.aesdec"
            | "llvm.x86.aesni.aesdec.256"
            | "llvm.x86.aesni.aesdec.512"
            | "llvm.x86.aesni.aesdeclast"
            | "llvm.x86.aesni.aesdeclast.256"
            | "llvm.x86.aesni.aesdeclast.512" => {
                let bytes: u64 = if name.ends_with(".512") {
                    64
                } else if name.ends_with(".256") {
                    32
                } else {
                    16
                };
                let helper = if name.contains("aesenclast") {
                    "pliron.aesenclast"
                } else if name.contains("aesenc") {
                    "pliron.aesenc"
                } else if name.contains("aesdeclast") {
                    "pliron.aesdeclast"
                } else {
                    "pliron.aesdec"
                };
                let stub = self.cx.llvm_intrinsic_stub(helper);
                let one = rustc_abi::Align::ONE;
                let sz = rustc_abi::Size::from_bytes(bytes);
                let sa = self.alloca(sz, one);
                let sk = self.alloca(sz, one);
                let so = self.alloca(sz, one);
                self.store(a(0), sa, one);
                self.store(a(1), sk, one);
                let void = self.type_void();
                for off in (0..bytes).step_by(16) {
                    let o = self.const_usize(off);
                    let pa = self.inbounds_ptradd(sa, o);
                    let pk = self.inbounds_ptradd(sk, o);
                    let po = self.inbounds_ptradd(so, o);
                    self.call_sym(&stub, void, &[pa, pk, po]);
                }
                Some(self.load(ret, so, one))
            }
            "llvm.x86.aesni.aesimc" => {
                let stub = self.cx.llvm_intrinsic_stub("pliron.aesimc");
                let one = rustc_abi::Align::ONE;
                let sz = rustc_abi::Size::from_bytes(16);
                let si = self.alloca(sz, one);
                let so = self.alloca(sz, one);
                self.store(a(0), si, one);
                let void = self.type_void();
                self.call_sym(&stub, void, &[si, so]);
                Some(self.load(ret, so, one))
            }
            "llvm.x86.aesni.aeskeygenassist" => {
                let stub = self.cx.llvm_intrinsic_stub("pliron.aeskeygenassist0");
                let one = rustc_abi::Align::ONE;
                let sz = rustc_abi::Size::from_bytes(16);
                let si = self.alloca(sz, one);
                let so = self.alloca(sz, one);
                self.store(a(0), si, one);
                let void = self.type_void();
                self.call_sym(&stub, void, &[si, so]);
                let i32t = self.type_i32();
                let rcon = self.zext(a(1), i32t);
                for off in [4u64, 12u64] {
                    let o = self.const_usize(off);
                    let p = self.inbounds_ptradd(so, o);
                    let w = self.load(i32t, p, one);
                    let xw = self.xor(w, rcon);
                    self.store(xw, p, one);
                }
                Some(self.load(ret, so, one))
            }
            "llvm.x86.addcarry.64" | "llvm.x86.subborrow.64" => {
                let is_sub = name.contains("subborrow");
                let (i8t, i64t, i128t) = (self.type_i8(), self.type_i64(), self.type_i128());
                let cin_nz = self.nonzero(a(0));
                let cin = self.zext(cin_nz, i128t);
                let av = self.zext(a(1), i128t);
                let bv = self.zext(a(2), i128t);
                let res128 = if is_sub {
                    let t = self.sub(av, bv);
                    self.sub(t, cin)
                } else {
                    let t = self.add(av, bv);
                    self.add(t, cin)
                };
                let sum = self.trunc(res128, i64t);
                let sh64 = self.const_uint_big(i128t, 64);
                let hi = self.lshr(res128, sh64);
                let hi8 = self.trunc(hi, i8t);
                let one8 = self.const_u8(1);
                let cout = self.and(hi8, one8);
                let out_layout = self.layout_of(ret_rty);
                let (f0, f1) = if out_layout.fields.offset(0) <= out_layout.fields.offset(1) {
                    (cout, sum)
                } else {
                    (sum, cout)
                };
                let agg = self.const_undef(ret);
                let agg = self.insert_value(agg, f0, 0);
                let agg = self.insert_value(agg, f1, 1);
                Some(agg)
            }
            "llvm.x86.avx512.vpmadd52l.uq.256"
            | "llvm.x86.avx512.vpmadd52h.uq.256"
            | "llvm.x86.avx512.vpmadd52l.uq.512"
            | "llvm.x86.avx512.vpmadd52h.uq.512" => {
                let is_hi = name.contains("vpmadd52h");
                let (i64t, i128t) = (self.type_i64(), self.type_i128());
                let mask52 = self.const_uint_big(i128t, (1u128 << 52) - 1);
                let sh52 = self.const_uint_big(i128t, 52);
                let zs = self.arg_lanes(&args[0]);
                let xs = self.arg_lanes(&args[1]);
                let ys = self.arg_lanes(&args[2]);
                let mut out = Vec::with_capacity(zs.len());
                for ((z, x), y) in zs.into_iter().zip(xs).zip(ys) {
                    let xz = self.zext(x, i128t);
                    let yz = self.zext(y, i128t);
                    let xl = self.and(xz, mask52);
                    let yl = self.and(yz, mask52);
                    let prod = self.mul(xl, yl);
                    let part = if is_hi { self.lshr(prod, sh52) } else { prod };
                    let masked = self.and(part, mask52);
                    let addend = self.trunc(masked, i64t);
                    out.push(self.add(z, addend));
                }
                Some(self.build_vec(ret, out))
            }
            _ => None,
        }
    }
}

/// x86 `cmpps` immediate (low 4 bits) to predicate.
const X86_CMP: [rustc_codegen_ssa::common::RealPredicate; 16] = {
    use rustc_codegen_ssa::common::RealPredicate::*;
    [
        RealOEQ,
        RealOLT,
        RealOLE,
        RealUNO,
        RealUNE,
        RealUGE,
        RealUGT,
        RealORD,
        RealUEQ,
        RealULT,
        RealULE,
        RealPredicateFalse,
        RealONE,
        RealOGE,
        RealOGT,
        RealPredicateTrue,
    ]
};

/// ror(x, n) composed from shifts for the SHA-256 intrinsic emulation.
fn sha_ror(b: &mut Builder<'_, '_>, x: Value, n: u32) -> Value {
    let lo = b.lshr(x, b.const_u32(n));
    let hi = b.shl(x, b.const_u32(32 - n));
    b.or(lo, hi)
}

/// xor of rotates — the Σ0/Σ1 round-function sums.
fn sha_ror_sum(b: &mut Builder<'_, '_>, x: Value, ns: &[u32]) -> Value {
    let mut acc = sha_ror(b, x, ns[0]);
    for &n in &ns[1..] {
        let r = sha_ror(b, x, n);
        acc = b.xor(acc, r);
    }
    acc
}

/// xor of two rotates and a logical shift — the σ0/σ1 message sums.
fn sha_sigma(b: &mut Builder<'_, '_>, x: Value, r1: u32, r2: u32, s: u32) -> Value {
    let a = sha_ror(b, x, r1);
    let c = sha_ror(b, x, r2);
    let d = b.lshr(x, b.const_u32(s));
    let ac = b.xor(a, c);
    b.xor(ac, d)
}
