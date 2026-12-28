//! Regression test for x86-64 AVX2 (`WIDE_F32_BITS = 256`,
//! `NATIVE_BF16 = false`) vector `fpext`/`fptrunc` between `<8 x bf16>` /
//! `<16 x bf16>` and `<8 x f32>` / `<16 x f32>` paired with `fma` on the
//! widened `f32` vector.
//!
//! Previously `scalarize::plan_wide` skipped locking `(f32, n)` when
//! `NATIVE_BF16` was false, so `<8 x f32>` / `<16 x f32>` widened to `f32x8`
//! leaves while `<n x bf16>` stayed `i16x8` and `lower::vcast_bf16`
//! unconditionally emitted `f32x4` leaves — causing mismatched `fma(f32x8,
//! f32x4, f32x8)` operands and a Cranelift panic (`put_in_xmm_mem_128:
//! expected a 128-bit value, got value of type f32x8`).

use std::sync::atomic::Ordering::Relaxed;

use cranelift_codegen::settings::{self, Configurable};
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{BF16Type, FP32Type};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{lower, scan, types};
use pliron_llvm::op_interfaces::{BinArithOp, CastOpInterface};
use pliron_llvm::ops::*;
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

fn test_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(fb);
    #[cfg(target_arch = "x86_64")]
    {
        let mut ib = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
        ib.set("has_avx", "true").unwrap();
        ib.set("has_avx2", "true").unwrap();
        ib.set("has_fma", "true").unwrap();
        return ib.finish(flags).unwrap();
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        cranelift_native::builder().unwrap().finish(flags).unwrap()
    }
}

fn lower_bf16_fma(n: u32) {
    types::WIDE_SIMD.store(true, Relaxed);
    types::NATIVE_F16.store(false, Relaxed);
    types::F16C.store(true, Relaxed);
    types::NATIVE_BF16.store(false, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);
    #[cfg(target_arch = "x86_64")]
    cranelift_codegen::isa::x64::WIDE_VECTOR_BITS.store(256, Relaxed);
    pliron_clif_opt::pipeline::X64_WIDE_VECTOR_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let ptr_ty: TypeHandle = PointerType::get(&ctx, 0).into();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let bf16t: TypeHandle = BF16Type::get(&ctx).into();
    let vf32: TypeHandle = VectorType::get(&ctx, f32t, n, VectorTypeKind::Fixed).into();
    let vbf16: TypeHandle = VectorType::get(&ctx, bf16t, n, VectorTypeKind::Fixed).into();

    let fname = format!("avx2_bf16_fma_{n}");
    let fty = FuncType::get(
        &ctx,
        pliron_llvm::types::VoidType::get(&ctx).into(),
        vec![ptr_ty, ptr_ty, ptr_ty],
        false,
    );
    let func = FuncOp::new(&mut ctx, Identifier::try_from(fname.as_str()).unwrap(), fty);
    let entry = func.get_or_create_entry_block(&mut ctx);
    let a_ptr = entry.deref(&ctx).get_argument(&ctx, 0);
    let b_ptr = entry.deref(&ctx).get_argument(&ctx, 1);
    let out_ptr = entry.deref(&ctx).get_argument(&ctx, 2);

    let lda = LoadOp::new(&mut ctx, a_ptr, vbf16).get_operation();
    lda.insert_at_back(entry, &ctx);
    let a_bf = lda.deref(&ctx).get_result(&ctx, 0);

    let ext = FPExtOp::new(&mut ctx, a_bf, vf32).get_operation();
    ext.insert_at_back(entry, &ctx);
    let a_f32 = ext.deref(&ctx).get_result(&ctx, 0);

    let ldb = LoadOp::new(&mut ctx, b_ptr, vf32).get_operation();
    ldb.insert_at_back(entry, &ctx);
    let b_f32 = ldb.deref(&ctx).get_result(&ctx, 0);

    let ldc = LoadOp::new(&mut ctx, out_ptr, vf32).get_operation();
    ldc.insert_at_back(entry, &ctx);
    let c_f32 = ldc.deref(&ctx).get_result(&ctx, 0);

    let mul = FMulOp::new(&mut ctx, a_f32, b_f32).get_operation();
    mul.insert_at_back(entry, &ctx);
    let mv = mul.deref(&ctx).get_result(&ctx, 0);

    let add = FAddOp::new(&mut ctx, mv, c_f32).get_operation();
    add.insert_at_back(entry, &ctx);
    let av = add.deref(&ctx).get_result(&ctx, 0);

    let st = StoreOp::new(&mut ctx, av, out_ptr).get_operation();
    st.insert_at_back(entry, &ctx);

    let tr = FPTruncOp::new(&mut ctx, av, vbf16).get_operation();
    tr.insert_at_back(entry, &ctx);
    let tv = tr.deref(&ctx).get_result(&ctx, 0);

    let stb = StoreOp::new(&mut ctx, tv, a_ptr).get_operation();
    stb.insert_at_back(entry, &ctx);

    let ret = ReturnOp::new(&mut ctx, None).get_operation();
    ret.insert_at_back(entry, &ctx);

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
    func.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        test_isa(),
        &fname,
        &lower::NoHost,
    );
    assert!(!obj.is_empty(), "emitted object for n={n} must be non-empty");
}

#[test]
fn avx2_bf16_fpext_fptrunc_8_and_16_match_f32_leaf_width() {
    lower_bf16_fma(8);
    lower_bf16_fma(16);
}
