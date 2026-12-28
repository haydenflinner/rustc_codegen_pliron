//! Rust intrinsics -> pliron ops / `llvm.*` intrinsic calls / libm calls.

use pliron::r#type::TypeHandle;
use pliron::value::Value;
use pliron::operation::Operation;
use pliron_llvm::attributes::ICmpPredicateAttr;
use pliron_llvm::ops::{ICmpOp, XorOp};
use rustc_abi::{Align, BackendRepr, Signedness};
use rustc_codegen_ssa::MemFlags;
use rustc_codegen_ssa::common::IntPredicate;
use rustc_codegen_ssa::mir::IntrinsicResult;
use rustc_codegen_ssa::mir::operand::{OperandRef, OperandValue};
use rustc_codegen_ssa::mir::place::PlaceRef;
use rustc_codegen_ssa::traits::*;
use rustc_middle::ty::layout::{LayoutOf, TyAndLayout};
use rustc_middle::ty::{self, Instance};
use rustc_span::{Span, sym};

use crate::builder::Builder;
use crate::types::TyK;

/// Or-reduced xor of `pa[0..n]` vs `pb[0..n]` in word chunks — nonzero
/// iff the byte ranges differ. LLVM expands small constant-size
/// equality the same way; a libcall sits badly in hot loops (wasm DFA
/// state-set compares were 32-byte memcmp calls in the search path).
fn eq_bytes<'a, 'tcx>(
    b: &mut Builder<'a, 'tcx>,
    pa: Value,
    pb: Value,
    n: u64,
) -> (Value, TypeHandle) {
    let i8t = b.type_i8();
    let mut off = 0u64;
    let mut acc = None;
    let mut acc_ty = i8t;
    for (w, t) in [
        (8u64, b.type_i64()),
        (4, b.type_i32()),
        (2, b.type_i16()),
        (1, i8t),
    ] {
        while off + w <= n {
            let o = b.const_usize(off);
            let ga = b.ptradd(pa, o);
            let va = b.load(t, ga, Align::ONE);
            let gb = b.ptradd(pb, o);
            let vb = b.load(t, gb, Align::ONE);
            let d = b.xor(va, vb);
            if acc.is_none() {
                acc_ty = t;
            }
            // Later chunks are narrower than the first: widen to the
            // accumulator's type before or-ing.
            let d = if t == acc_ty { d } else { b.zext(d, acc_ty) };
            acc = Some(match acc {
                None => d,
                Some(p) => b.or(p, d),
            });
            off += w;
        }
    }
    (acc.unwrap(), acc_ty)
}

/// `assume(i < N)` with a constant `N` as a real branch to unreachable.
/// `PLIRON_ASSUME_RANGE=1`, and the env var does nothing unless the
/// target is wasm. Native was not timed.
///
/// Emitting every `assume(i < n)`, including a dynamic length, was
/// scored on its own (`assume.wasm` vs `bchk.wasm`, both with
/// `PLIRON_HALFUNROLL=1`): chars_ascii went from −25% to 0%,
/// chars_alpha from −11% to +14%, and chars_mixed from +10% to +18%.
/// The cold `index < 1547` loop in `lookup_slow` is `assume(i < N)`
/// for the const-generic table length, so only a constant bound is
/// emitted. Dynamic `i < len` stays a pure assume. `unreach` on wasm
/// folds a dominated copy of the compare and then drops the branch.
fn assume_range<'a, 'tcx>(b: &mut Builder<'a, 'tcx>, val: Value) {
    if !b.tcx.sess.target.is_like_wasm || !pliron_cfg::env_is("PLIRON_ASSUME_RANGE", "1") {
        return;
    }
    let Some(vop) = val.defining_op() else { return };
    let rhs = {
        let ctx = b.cx.pctx.borrow();
        let range = Operation::get_op::<ICmpOp>(vop, &ctx).is_some_and(|op| {
            matches!(
                op.predicate(&ctx),
                ICmpPredicateAttr::ULT
                    | ICmpPredicateAttr::ULE
                    | ICmpPredicateAttr::SLT
                    | ICmpPredicateAttr::SLE
            )
        });
        if !range {
            return;
        }
        vop.deref(&ctx).operands(&ctx).nth(1)
    };
    let Some(rhs) = rhs else { return };
    if b.cx.const_to_opt_uint(rhs).is_none() {
        return;
    }
    // One marker op, not a branch: the IR passes (inline cost, phisimp,
    // sroa) see the block structure they would without the assume, and
    // `lower.rs` turns the op into the branch to the `unreachable` trap.
    // As a `cond_br` here, two helpers of the wasm bench dropped out of
    // the inliner's 40-op limit.
    let void = b.type_void();
    b.intrinsic("llvm.assume", void, &[val]);
}

impl<'a, 'tcx> IntrinsicCallBuilderMethods<'tcx> for Builder<'a, 'tcx> {
    // r[impl front.intrinsic.rust]
    fn codegen_intrinsic_call(
        &mut self,
        instance: Instance<'tcx>,
        args: &[OperandRef<'tcx, Value>],
        result_layout: TyAndLayout<'tcx>,
        _result_place: Option<rustc_codegen_ssa::mir::place::PlaceValue<Value>>,
        _span: Span,
    ) -> IntrinsicResult<'tcx, Value> {
        let name = self.tcx.item_name(instance.def_id());
        let ret = self.immediate_backend_type(result_layout);
        let a = |i: usize| args[i].immediate();
        let imm = |v: Value| IntrinsicResult::Operand(OperandValue::Immediate(v));
        let float = |s: &str, fty: Option<rustc_abi::Float>| -> Option<&'static str> {
            use rustc_abi::Float;
            Some(match s {
                "sqrt" | "sqrtf16" | "sqrtf32" | "sqrtf64" | "sqrtf128" => "llvm.sqrt",
                "fabs" | "fabsf16" | "fabsf32" | "fabsf64" | "fabsf128" => "llvm.fabs",
                "floor" | "floorf16" | "floorf32" | "floorf64" | "floorf128" => "llvm.floor",
                "ceil" | "ceilf16" | "ceilf32" | "ceilf64" | "ceilf128" => "llvm.ceil",
                "trunc" | "truncf16" | "truncf32" | "truncf64" | "truncf128" => "llvm.trunc",
                "round_ties_even"
                | "round_ties_even_f16"
                | "round_ties_even_f32"
                | "round_ties_even_f64"
                | "round_ties_even_f128" => "llvm.roundeven",
                "copysign" | "copysignf16" | "copysignf32" | "copysignf64" | "copysignf128" => {
                    "llvm.copysign"
                }
                "fma" | "fmuladd" | "fmaf16" | "fmaf32" | "fmaf64" | "fmaf128"
                | "fmuladdf16" | "fmuladdf32" | "fmuladdf64" | "fmuladdf128" => "llvm.fma",
                "minimum" | "minimumf16" | "minimumf32" | "minimumf64" | "minimumf128" => {
                    "llvm.minimum"
                }
                "maximum" | "maximumf16" | "maximumf32" | "maximumf64" | "maximumf128" => {
                    "llvm.maximum"
                }
                // f32/f64 `f32::max`/`min` (IEEE maximumNumber modulo signed
                // zeros). Without this they fall back to the generic MIR body
                // `if x.is_nan() || y >= x { y } else { x }`, which is
                // spec-correct but bit-divergent from stock on edge cases.
                // The `llvm.maxnum` chain reaches `fminmax_num`, whose target
                // semantics mirror stock: canonical zeros on aarch64, the
                // x86 min/max instructions' second-input tie on x64. f16/f128
                // stay on the `fminimum_num*`/`fmaximum_num*` libcalls below:
                // the inline chain has no f128 lowering.
                "minimum_number_nsz_f32" | "minimum_number_nsz_f64" => "llvm.minimumnum",
                "maximum_number_nsz_f32" | "maximum_number_nsz_f64" => "llvm.maximumnum",
                "minimum_number_nsz" if matches!(fty, Some(Float::F32 | Float::F64)) => {
                    "llvm.minimumnum"
                }
                "maximum_number_nsz" if matches!(fty, Some(Float::F32 | Float::F64)) => {
                    "llvm.maximumnum"
                }
                _ => return None,
            })
        };
        let libm = |s: &str, fty: Option<rustc_abi::Float>| -> Option<&'static str> {
            use rustc_abi::Float;
            Some(match (s, fty) {
                ("round", Some(Float::F16)) | ("roundf16", _) => "roundf16",
                ("round", Some(Float::F32)) | ("roundf32", _) => "roundf",
                ("round", Some(Float::F64)) | ("roundf64", _) => "round",
                ("round", Some(Float::F128)) | ("roundf128", _) => "roundf128",
                ("sin", Some(Float::F32)) | ("sinf32", _) => "sinf",
                ("sin", Some(Float::F64)) | ("sinf64", _) => "sin",
                ("cos", Some(Float::F32)) | ("cosf32", _) => "cosf",
                ("cos", Some(Float::F64)) | ("cosf64", _) => "cos",
                ("tan", Some(Float::F32)) | ("tanf32", _) => "tanf",
                ("tan", Some(Float::F64)) | ("tanf64", _) => "tan",
                ("exp", Some(Float::F32)) | ("expf32", _) => "expf",
                ("exp", Some(Float::F64)) | ("expf64", _) => "exp",
                ("exp2", Some(Float::F32)) | ("exp2f32", _) => "exp2f",
                ("exp2", Some(Float::F64)) | ("exp2f64", _) => "exp2",
                ("log", Some(Float::F32)) | ("logf32", _) => "logf",
                ("log", Some(Float::F64)) | ("logf64", _) => "log",
                ("log2", Some(Float::F32)) | ("log2f32", _) => "log2f",
                ("log2", Some(Float::F64)) | ("log2f64", _) => "log2",
                ("log10", Some(Float::F32)) | ("log10f32", _) => "log10f",
                ("log10", Some(Float::F64)) | ("log10f64", _) => "log10",
                ("powf", Some(Float::F32)) | ("powf32", _) => "powf",
                ("powf", Some(Float::F64)) | ("powf64", _) => "pow",
                // `powf128` is the glibc/IEEE name; not in compiler-builtins
                // or libm.dylib, so it may not link on this target.
                ("powf", Some(Float::F128)) | ("powf128", _) => "powf128",
                ("powi", Some(Float::F64)) | ("powif64", _) => "__powidf2",
                ("powi", Some(Float::F128)) | ("powif128", _) => "__powitf2",
                ("powi", Some(Float::F32)) | ("powif32", _) => "__powisf2",
                ("minnumf32", _) => "fminf",
                ("minnumf64", _) => "fmin",
                ("maxnumf32", _) => "fmaxf",
                ("maxnumf64", _) => "fmax",
                ("minimum_number_nsz", Some(Float::F16)) | ("minimum_number_nsz_f16", _) => {
                    "fminimum_numf16"
                }
                ("minimum_number_nsz", Some(Float::F128)) | ("minimum_number_nsz_f128", _) => {
                    "fminimum_numf128"
                }
                ("maximum_number_nsz", Some(Float::F16)) | ("maximum_number_nsz_f16", _) => {
                    "fmaximum_numf16"
                }
                ("maximum_number_nsz", Some(Float::F128)) | ("maximum_number_nsz_f128", _) => {
                    "fmaximum_numf128"
                }
                _ => return None,
            })
        };
        let n = name.as_str();
        if n.starts_with("simd_") {
            return match self.simd_intrinsic(n, args, result_layout.ty, ret, _span, instance) {
                Some(v) => imm(v),
                None => self.tcx.dcx().fatal(format!(
                    "SIMD intrinsic `{n}` is not supported by the pliron backend yet"
                )),
            };
        }
        let fty = self.float_type(ret);
        // `PLIRON_A64_FRINTA=1`: C `round` (ties away) is aarch64's `frinta`,
        // as LLVM emits it, instead of a libm call.
        if matches!(
            (n, fty),
            ("round", Some(rustc_abi::Float::F32 | rustc_abi::Float::F64))
                | ("roundf32" | "roundf64", _)
        ) && self.tcx.sess.target.arch == rustc_target::spec::Arch::AArch64
            && pliron_cfg::env_is("PLIRON_A64_FRINTA", "1")
        {
            return imm(self.intrinsic("pliron.a64.frinta", ret, &[a(0)]));
        }
        // `PLIRON_WASM_ROUND=1` (opt-in, wasm32): inline C `round` (ties away)
        // as `trunc(x + copysign(nextDown(0.5), x))` instead of calling
        // out-of-line `compiler_builtins::roundf`/`round`.
        if matches!(
            (n, fty),
            ("round", Some(rustc_abi::Float::F32 | rustc_abi::Float::F64))
                | ("roundf32" | "roundf64", _)
        ) && self.tcx.sess.target.arch == rustc_target::spec::Arch::Wasm32
            && pliron_cfg::env_is("PLIRON_WASM_ROUND", "1")
        {
            return imm(self.intrinsic("pliron.wasm.round", ret, &[a(0)]));
        }
        if let Some(i) = float(n, fty) {
            let vs: Vec<_> = (0..args.len()).map(a).collect();
            return imm(self.intrinsic(i, ret, &vs));
        }
        if matches!(n, "powf16" | "powif16")
            || (matches!(n, "powf" | "powi") && fty == Some(rustc_abi::Float::F16))
        {
            // No f16 pow builtins; promote to f32 like LLVM's soft-f16 path.
            let f32t = self.type_f32();
            let vs: Vec<_> = (0..args.len())
                .map(|i| {
                    let v = a(i);
                    if i == 0 { self.fpext(v, f32t) } else { v }
                })
                .collect();
            let f = if matches!(n, "powf16" | "powf") {
                "powf"
            } else {
                "__powisf2"
            };
            let r = self.call_sym(f, f32t, &vs);
            return imm(self.fptrunc(r, ret));
        }
        if let Some(f) = libm(n, fty) {
            let vs: Vec<_> = (0..args.len()).map(a).collect();
            return imm(self.call_sym(f, ret, &vs));
        }
        let r = match name {
            sym::va_arg => {
                unreachable!("va_arg is lowered by rustc_codegen_ssa::mir::va_arg")
            }
            sym::ctpop | sym::ctlz | sym::cttz | sym::ctlz_nonzero | sym::cttz_nonzero => {
                let ty = args[0].layout.ty;
                if !ty.is_integral() {
                    let err = self.tcx.dcx().emit_err(
                        rustc_codegen_ssa::diagnostics::InvalidMonomorphization::BasicIntegerType {
                            span: _span,
                            name,
                            ty,
                        },
                    );
                    return IntrinsicResult::Err(err);
                }
                let x = a(0);
                let ty = self.val_ty(x);
                let i = match name {
                    sym::ctpop => "llvm.ctpop",
                    sym::ctlz => "llvm.ctlz",
                    sym::ctlz_nonzero => "llvm.ctlz_nz",
                    sym::cttz => "llvm.cttz",
                    _ => "llvm.cttz_nz",
                };
                let r = self.intrinsic(i, ty, &[x]);
                self.intcast(r, ret, Signedness::Unsigned)
            }
            sym::bswap | sym::bitreverse => {
                let ty = args[0].layout.ty;
                if !ty.is_integral() {
                    let err = self.tcx.dcx().emit_err(
                        rustc_codegen_ssa::diagnostics::InvalidMonomorphization::BasicIntegerType {
                            span: _span,
                            name,
                            ty,
                        },
                    );
                    return IntrinsicResult::Err(err);
                }
                let x = a(0);
                let ty = self.val_ty(x);
                let i = if name == sym::bswap {
                    "llvm.bswap"
                } else {
                    "llvm.bitreverse"
                };
                self.intrinsic(i, ty, &[x])
            }
            sym::rotate_left
            | sym::rotate_right
            | sym::unchecked_funnel_shl
            | sym::unchecked_funnel_shr => {
                let (x, y, s) = match name {
                    sym::rotate_left | sym::rotate_right => (a(0), a(0), a(1)),
                    _ => (a(0), a(1), a(2)),
                };
                let ty = self.val_ty(x);
                let s = self.intcast(s, ty, Signedness::Unsigned);
                let i = if matches!(name, sym::rotate_left | sym::unchecked_funnel_shl) {
                    "llvm.fshl"
                } else {
                    "llvm.fshr"
                };
                self.intrinsic(i, ty, &[x, y, s])
            }
            sym::saturating_add | sym::saturating_sub => {
                let (x, y) = (a(0), a(1));
                let t = args[0].layout.ty;
                let signed = t.signedness() == Signedness::Signed;
                let ty = self.val_ty(x);
                let op = if name == sym::saturating_add {
                    OverflowOp::Add
                } else {
                    OverflowOp::Sub
                };
                let (r, of) = self.checked_binop(op, t, x, y);
                let w = self.int_width(ty).expect("int type");
                let sat = if signed {
                    let min = self.const_uint_big(ty, 1u128 << (w - 1));
                    let max = self.const_uint_big(ty, (1u128 << (w - 1)) - 1);
                    let zero = self.const_null(ty);
                    let neg = if op == OverflowOp::Add {
                        self.icmp(IntPredicate::IntSLT, x, zero)
                    } else {
                        self.icmp(IntPredicate::IntSLT, x, zero)
                    };
                    self.select(neg, min, max)
                } else if op == OverflowOp::Add {
                    self.const_int(ty, -1)
                } else {
                    self.const_null(ty)
                };
                self.select(of, sat, r)
            }
            // r[impl front.intrinsic.blackbox]
            sym::black_box => {
                let layout = args[0].layout;
                // Opaque optimization barrier — LLVM's
                // `asm("" : "r,~{memory}" :: v)`. Native targets emit a
                // call to a never-defined `__pliron_bb*`/`__pliron_bbm`
                // symbol (`call_bb`): the bodiless callee is opaque to
                // every pliron pass — nowrite marks the caller writing
                // (the `~{memory}` clobber), nocapture captures the args
                // (a place's contents become unknown), retarg can't fold
                // — and lower.rs rewrites the call into the CLIF
                // `black_box` op, which emits zero machine instructions.
                // wasm deliberately keeps the alloca + volatile round-trip
                // below: it is what stock rustc emits there too (LLVM's
                // wasm `black_box` is a stack store + reload — compare
                // `k_fib` in both bench modules), and the CLIF op would
                // lower to a bare identity in `clif_emit`, which V8 folds
                // through — a cheaper, weaker barrier than LLVM's would
                // skew every wasm benchmark in our favour.
                //
                // Measured and rejected (2026-10-27-slow-kernels.md): a
                // narrow (i8/i16) scalar through the stack round trip on
                // native too, LLVM's `*m` shape with a clean `ldrb`
                // reload instead of a `uxtb` per barrier result. eqbug
                // 0.1219 → 0.1254 ms: the store→load pair costs more
                // than the extend it replaces.
                // r[impl wasm.bb]
                //
                // 2026-11-16: that round trip did not survive our own CLIF
                // pipeline (slotprom, the egraph's alias analysis and
                // licm's slot promotion each forwarded the "volatile"
                // reload: `k_fib`, `k_eqbug` and hmget's `repeat` had no
                // barrier at all). wasm now takes the opaque-call route
                // too, and `clif_emit` expands the CLIF `black_box` op
                // into the store and volatile reload at the very end.
                // `PLIRON_WASM_BBOP=0` restores the alloca form.
                let wasm = self.tcx.sess.target.is_like_wasm;
                let clif_bb = !wasm || !pliron_cfg::env_is("PLIRON_WASM_BBOP", "0");
                if layout.is_zst() {
                    if clif_bb && !wasm {
                        let p = self.const_null(self.type_ptr());
                        self.call_bb("__pliron_bbm", self.type_void(), &[p]);
                    }
                    return IntrinsicResult::Operand(OperandValue::ZeroSized);
                }
                match &args[0].val {
                    &OperandValue::Ref(p) if clif_bb => {
                        self.call_bb("__pliron_bbm", self.type_void(), &[p.llval]);
                        return IntrinsicResult::Operand(OperandValue::Ref(p));
                    }
                    &OperandValue::Immediate(v) if clif_bb => {
                        let nn = match layout.backend_repr {
                            BackendRepr::Scalar(s) => scalar_excludes_null(self, s),
                            _ => false,
                        };
                        return IntrinsicResult::Operand(OperandValue::Immediate(bb_val_nn(self, v, nn)));
                    }
                    &OperandValue::Pair(a, b) if clif_bb => {
                        let (an, bn) = match layout.backend_repr {
                            BackendRepr::ScalarPair { a, b, .. } => {
                                (scalar_excludes_null(self, a), scalar_excludes_null(self, b))
                            }
                            _ => (false, false),
                        };
                        let a = bb_val_nn(self, a, an);
                        let b = bb_val_nn(self, b, bn);
                        return IntrinsicResult::Operand(OperandValue::Pair(a, b));
                    }
                    _ => {}
                }
                let src = PlaceRef::new_sized(self.alloca_with_ty(layout), layout);
                args[0].val.store(self, src);
                let v = if matches!(
                    layout.backend_repr,
                    BackendRepr::Scalar(_)
                        | BackendRepr::ScalarPair { .. }
                        | BackendRepr::SimdVector { .. }
                ) {
                    let prev = self.tail_op();
                    let v = self.load_operand(src).val;
                    self.mark_ops_volatile(prev);
                    v
                } else {
                    // Aggregates load as a place ref, which has no ops to
                    // mark volatile. A second volatile copy keeps the
                    // returned ref opaque — reads through it see unknown
                    // memory, not a forwardable store.
                    let dst = PlaceRef::new_sized(self.alloca_with_ty(layout), layout);
                    let sz = self.const_usize(layout.size.bytes());
                    self.memcpy(
                        dst.val.llval,
                        dst.val.align,
                        src.val.llval,
                        src.val.align,
                        sz,
                        MemFlags::VOLATILE,
                        None,
                    );
                    OperandValue::Ref(dst.val)
                };
                return IntrinsicResult::Operand(v);
            }
            sym::volatile_load | sym::unaligned_volatile_load => {
                let place = PlaceRef::new_sized(a(0), result_layout);
                // `load_operand` goes through plain `load`: mark every op it
                // emits so they keep volatile semantics (no `notrap`, never
                // removable or reorderable by the memory passes).
                let prev = self.tail_op();
                let v = self.load_operand(place).val;
                self.mark_ops_volatile(prev);
                return IntrinsicResult::Operand(v);
            }
            sym::volatile_store | sym::unaligned_volatile_store => {
                let dst = PlaceRef::new_sized(a(0), args[1].layout);
                // `volatile_store` threads MemFlags::VOLATILE through every
                // emitted store/copy; plain `.store` dropped the flag, so
                // volatile writes got `notrap` at -O and were removable.
                args[1].val.volatile_store(self, dst);
                return IntrinsicResult::Operand(OperandValue::ZeroSized);
            }
            // r[impl front.eh.catch-unwind]
            sym::catch_unwind => {
                let (try_fn, data, catch_fn) = (a(0), a(1), a(2));
                let ptr = self.type_ptr();
                let void = self.type_void();
                let i32t = self.type_i32();
                let fty = self.type_func(&[ptr], void);
                if self.tcx.sess.panic_strategy() != rustc_target::spec::PanicStrategy::Unwind {
                    self.call_raw(fty, try_fn, &[data], Default::default());
                    self.const_i32(0)
                } else {
                    let a4 = rustc_abi::Align::from_bytes(4).unwrap();
                    let slot = self.alloca(rustc_abi::Size::from_bytes(4), a4);
                    let then = self.append_sibling_block("catch_unwind_ok");
                    let catch = self.append_sibling_block("catch_unwind_caught");
                    let join = self.append_sibling_block("catch_unwind_join");
                    self.st.borrow_mut().last_call = None;
                    self.call_raw(fty, try_fn, &[data], Default::default());
                    let op = self.st.borrow_mut().last_call.take().unwrap();
                    self.st.borrow_mut().invokes.insert(&self.cx.pctx.borrow(), op, (catch, true));
                    self.br(then);
                    self.switch_to_block(then);
                    let z = self.const_i32(0);
                    self.store(z, slot, a4);
                    self.br(join);
                    self.switch_to_block(catch);
                    let exn = self.intrinsic("pliron.eh.exn", ptr, &[]);
                    let cty = self.type_func(&[ptr, ptr], void);
                    self.call_raw(cty, catch_fn, &[data, exn], Default::default());
                    let one = self.const_i32(1);
                    self.store(one, slot, a4);
                    self.br(join);
                    self.switch_to_block(join);
                    self.load(i32t, slot, a4)
                }
            }
            sym::ptr_mask => {
                let isize = self.type_isize();
                let p = self.ptrtoint(a(0), isize);
                let m = self.and(p, a(1));
                self.inttoptr(m, ret)
            }
            sym::is_val_statically_known => self.const_bool(false),
            sym::compare_bytes => {
                let i32t = self.type_i32();
                let kn = crate::sroa::const_int(&self.pctx.borrow(), &self.st.borrow(), a(2));
                match kn {
                    // Small constant n: the common result is equality,
                    // so scan inline and only call memcmp for ordering
                    // when the ranges differ.
                    Some(n) if (1..=32).contains(&n) => {
                        let al = Align::from_bytes(4).unwrap();
                        let slot = self.alloca(rustc_abi::Size::from_bytes(4), al);
                        let done = self.append_sibling_block("cmpb_done");
                        let slow = self.append_sibling_block("cmpb_slow");
                        let join = self.append_sibling_block("cmpb_join");
                        let (acc, acc_ty) = eq_bytes(self, a(0), a(1), n as u64);
                        let z = self.const_int(acc_ty, 0);
                        let eq = self.icmp(IntPredicate::IntEQ, acc, z);
                        self.cond_br(eq, done, slow);
                        self.switch_to_block(done);
                        let z = self.const_i32(0);
                        self.store(z, slot, al);
                        self.br(join);
                        self.switch_to_block(slow);
                        let c = self.call_sym("memcmp", i32t, &[a(0), a(1), a(2)]);
                        self.store(c, slot, al);
                        self.br(join);
                        self.switch_to_block(join);
                        self.load(i32t, slot, al)
                    }
                    _ => self.call_sym("memcmp", i32t, &[a(0), a(1), a(2)]),
                }
            }
            sym::raw_eq => {
                let tp = instance.args.type_at(0);
                let size = self.layout_of(tp).size.bytes();
                if size == 0 {
                    self.const_bool(true)
                } else if size <= 32 {
                    let (acc, acc_ty) = eq_bytes(self, a(0), a(1), size);
                    let z = self.const_int(acc_ty, 0);
                    self.icmp(IntPredicate::IntEQ, acc, z)
                } else {
                    let i32t = self.type_i32();
                    let n = self.const_usize(size);
                    let c = self.call_sym("memcmp", i32t, &[a(0), a(1), n]);
                    let z = self.const_i32(0);
                    self.icmp(IntPredicate::IntEQ, c, z)
                }
            }
            sym::abort => {
                self.abort_immediate();
                return IntrinsicResult::Operand(OperandValue::ZeroSized);
            }
            sym::breakpoint => {
                self.abort_immediate();
                return IntrinsicResult::Operand(OperandValue::ZeroSized);
            }
            sym::prefetch_read_data
            | sym::prefetch_write_data
            | sym::prefetch_read_instruction
            | sym::prefetch_write_instruction => {
                return IntrinsicResult::Operand(OperandValue::ZeroSized);
            }
            _ => {
                return IntrinsicResult::Fallback(ty::Instance::new_raw(
                    instance.def_id(),
                    instance.args,
                ));
            }
        };
        imm(r)
    }

    // r[impl front.intrinsic.llvm]
    fn codegen_llvm_intrinsic_call(
        &mut self,
        instance: Instance<'tcx>,
        args: &[OperandRef<'tcx, Value>],
        _memory_return_place: Option<rustc_codegen_ssa::mir::place::PlaceValue<Value>>,
        _is_cleanup: bool,
    ) -> Value {
        let name = self.tcx.symbol_name(instance).name.to_string();
        // fn_abi_of_instance rejects LLVM intrinsics; use the signature directly.
        let sig = self
            .tcx
            .fn_sig(instance.def_id())
            .instantiate(self.tcx, instance.args)
            .skip_norm_wip();
        let sig = self.tcx.instantiate_bound_regions_with_erased(sig);
        let out = self.layout_of(sig.output());
        let ret = if out.is_zst() {
            self.type_void()
        } else {
            self.immediate_backend_type(out)
        };
        let vs: Vec<Value> = args.iter().map(|a| a.immediate()).collect();
        if let Some(v) = self.llvm_x86_intrinsic(&name, args, sig.output(), ret) {
            return v;
        }
        let stub = self.cx.llvm_intrinsic_stub(&name);
        self.call_sym(&stub, ret, &vs)
    }

    fn abort_immediate(&mut self) {
        let v = self.type_void();
        self.intrinsic("llvm.trap", v, &[]);
    }
    // r[impl front.intrinsic.hints]
    fn assume(&mut self, val: Value) {
        // `assume(x != null)` right after `x` is computed (rustc's
        // `assume_nonnull` when it builds a `NonNull` or a reference from a
        // raw pointer): `x` is non-null. Only when `x`'s op, the compare and
        // this call are adjacent, so every use of `x` is reached through the
        // assumption. On since the split_whitespace niche fold needed the
        // `slice::Iter::next` assume's fact (~20% there);
        // `PLIRON_ASSUMENN=0` disables.
        if crate::pass_enabled("PLIRON_ASSUMENN")
            && let Some(vop) = val.defining_op()
        {
            // `assume(!x.is_null())` arrives as `assume(xor(icmp eq x,0),
            // -1)`: peel the `not` so the compare lookup sees the `icmp`
            // op itself.
            let ctx = self.cx.pctx.borrow();
            let mut cop = vop;
            let mut peeled = false;
            if pliron::operation::Operation::is_op::<XorOp>(vop, &ctx) {
                let mut it = vop.deref(&ctx).operands(&ctx);
                if let (Some(a), Some(b)) = (it.next(), it.next()) {
                    let ones = |v: Value| {
                        self.cx.const_to_opt_uint(v).is_some_and(|k| {
                            k == u64::MAX || (k + 1).is_power_of_two()
                        })
                    };
                    let src = if ones(b) {
                        Some(a)
                    } else if ones(a) {
                        Some(b)
                    } else {
                        None
                    };
                    if let Some(io) = src.and_then(|s| s.defining_op())
                        && io.get_next(&ctx) == Some(vop)
                    {
                        cop = io;
                        peeled = true;
                    }
                }
            }
            let st = self.st.borrow();
            let x = if peeled {
                st.eq_null.get(cop).copied()
            } else {
                st.ne_null.get(cop).copied()
            };
            drop(st);
            if let Some(x) = x
                && let Some(xop) = x.defining_op()
            {
                let adjacent = cop.get_prev(&ctx) == Some(xop)
                    && (if peeled {
                        cop.get_next(&ctx) == Some(vop) && vop.get_next(&ctx).is_none()
                    } else {
                        cop.get_next(&ctx).is_none()
                    });
                if adjacent {
                    self.st.borrow_mut().nonnull.insert(xop);
                }

            }
        }
        // `assume(false)` marks the rest of the block unreachable (e.g. the
        // `unreachable_unchecked` UB-check path); `unreach` then drops the
        // branch into it.
        if crate::pass_enabled("PLIRON_UNREACH") && self.cx.const_to_opt_uint(val) == Some(0) {
            let rest = self.append_sibling_block("assume_false");
            self.unreachable();
            self.switch_to_block(rest);
        }
        assume_range(self, val);
    }
    fn retag_mem(&mut self, _place: Value, _info: &rustc_codegen_ssa::RetagInfo<Value>) {}
    fn retag_reg(&mut self, ptr: Value, _info: &rustc_codegen_ssa::RetagInfo<Value>) -> Value {
        ptr
    }
    fn expect(&mut self, cond: Value, _expected: bool) -> Value {
        cond
    }
    fn ctpop(&mut self, val: Value) -> Value {
        let ty = self.val_ty(val);
        let r = self.intrinsic("llvm.ctpop", ty, &[val]);
        let i32t = self.type_i32();
        self.intcast(r, i32t, Signedness::Unsigned)
    }
    fn type_checked_load(
        &mut self,
        _llvtable: Value,
        _vtable_byte_offset: u64,
        _typeid: &[u8],
    ) -> Value {
        panic!("type_checked_load is not supported by the pliron backend")
    }
    // r[impl front.abi.variadic]
    fn va_start(&mut self, val: Value) {
        // The variadic-argument buffer pointer, delivered by the lowering as the
        // hidden extra parameter of a C-variadic function. The VaList place is
        // initialized as the platform's `va_list` with every register area
        // exhausted, so every va_arg (ours and a forwarded foreign callee's
        // alike) walks the stack cursor, which points at the packed buffer.
        let buf = self.intrinsic("pliron.va.buf", self.type_ptr(), &[]);
        let _i8t = self.type_i8();
        let i32t = self.type_i32();
        match crate::builder::va_kind(self.tcx) {
            crate::builder::VaKind::Ptr => {
                // A single opaque pointer (wasm, Apple arm64, Windows, ...):
                // the place itself is the cursor. Writing more overruns it.
                let al = Align::from_bytes(self.tcx.data_layout.pointer_size().bytes()).unwrap();
                self.store(buf, val, al);
                return;
            }
            crate::builder::VaKind::Aapcs64 => {
                // `{ __stack, __gr_top, __vr_top, __gr_offs, __vr_offs }`:
                // offsets >= 0 send va_arg to `__stack`.
                self.store(buf, val, Align::EIGHT);
                let zero = self.const_int(i32t, 0);
                let p24 = self.ptradd(val, self.const_usize(24));
                self.store(zero, p24, Align::from_bytes(4).unwrap());
                let p28 = self.ptradd(val, self.const_usize(28));
                self.store(zero, p28, Align::from_bytes(4).unwrap());
                return;
            }
            crate::builder::VaKind::SysV => {}
        }
        // SysV `__va_list_tag`: gp/fp offsets exhausted, the cursor is
        // `overflow_arg_area` (+8).
        let gp = self.const_int(i32t, 48);
        self.store(gp, val, Align::from_bytes(4).unwrap());
        let p4 = self.ptradd(val, self.const_usize(4));
        let fp = self.const_int(i32t, 304);
        self.store(fp, p4, Align::from_bytes(4).unwrap());
        let p8 = self.ptradd(val, self.const_usize(8));
        self.store(buf, p8, Align::EIGHT);
        let p16 = self.ptradd(val, self.const_usize(16));
        self.store(buf, p16, Align::EIGHT);
    }
}

/// `call_bb` round-trip for one scalar/vector value. `__pliron_bbv_<tag>`
/// is declared `fn(T) -> T`; the per-type suffix keeps each signature's
/// FuncOp decl distinct (`declare_fn_sym` dedups by name). `lower.rs`
/// turns the call into the CLIF `black_box` op, so this is zero-cost.
// r[impl front.intrinsic.blackbox.names]
/// Does this scalar's type-level valid range exclude zero? Pointer
/// scalars only: references, `NonNull` and `Box` carry the fact in their
/// layout even when the value was bitcast or passed through a coercion
/// before `black_box`.
fn scalar_excludes_null(b: &Builder<'_, '_>, s: rustc_abi::Scalar) -> bool {
    matches!(s.primitive(), rustc_abi::Primitive::Pointer(_)) && !s.valid_range(&**b).contains(0)
}

fn bb_val(b: &mut Builder<'_, '_>, v: Value) -> Value {
    let ty = b.ty_of(v);
    let sym = format!("__pliron_bbv_{}", bb_ty_tag(b, ty));
    b.call_bb(&sym, ty, &[v])
}

/// `black_box` returns its input's exact bits. When the input leaf's own
/// type excludes null (`black_box(&s)`'s `&str` data pointer is the
/// kernel case), the barrier result is non-null even if the input value
/// was computed from memory rather than loaded as that typed reference.
/// Seed the fact on the result op: it only exists after the barrier, so
/// there is no use-before-assume hazard (`PLIRON_BBNN=1`, opt-in).
fn bb_val_nn(b: &mut Builder<'_, '_>, v: Value, nn: bool) -> Value {
    let r = bb_val(b, v);
    if nn && pliron_cfg::env_is("PLIRON_BBNN", "1") {
        if let Some(op) = r.defining_op() {
            b.st.borrow_mut().nonnull.insert(op);
        }
    }
    r
}

fn bb_ty_tag(b: &Builder<'_, '_>, ty: TypeHandle) -> String {
    match b.kind(ty) {
        TyK::Int(w) => format!("i{w}"),
        TyK::F16 => "f16".into(),
        TyK::F32 => "f32".into(),
        TyK::F64 => "f64".into(),
        TyK::F128 => "f128".into(),
        TyK::Ptr => "p".into(),
        TyK::Vector(e, n) => format!("v{n}x{}", bb_ty_tag(b, e)),
        _ => "o".into(),
    }
}
