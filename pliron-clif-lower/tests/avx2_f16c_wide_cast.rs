//! Regression tests for AVX2 + F16C (`WIDE_F32_BITS = 256`, `F16C = true`,
//! `NATIVE_F16 = false`) vector `fptrunc`/`fpext` between `<8 x f32>` /
//! `<16 x f32>` and `<8 x f16>` / `<16 x f16>` when the f16 vector has a
//! non-`half_wide_op` use (e.g. `extractelement` or `bitcast`).
//!
//! Previously `plan_wide` rejected `<n x f16>` (leaving `[F16X4; n/4]` or
//! scalar leaves) while keeping `<n x f32>` wide (`[F32X8; n/8]`), and
//! `native_leafwise` still admitted the `fptrunc`/`fpext`. `lower.rs` then hit
//! `xs.len() != rts.len()` and either panicked on `p[1]` (`n = 8`,
//! `test_quantized_view_two_level_narrow_float`) or emitted an unsupported
//! `fvdemote_f16_pair.f32x8 -> F16X16` (`n = 16`,
//! `test_vector_loop_unroll` / `test_vector_self_operand_folds`).

use std::sync::atomic::Ordering::Relaxed;

use cranelift_codegen::settings::{self, Configurable};
use pliron::builtin::attributes::IntegerAttr;
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP16Type, FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron::utils::apint::APInt;
use pliron_clif_lower::{lower, scan, types};
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::*;
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

fn test_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(fb);
    #[cfg(target_arch = "x86_64")]
    {
        let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
        isa_b.enable("has_avx").unwrap();
        isa_b.enable("has_avx2").unwrap();
        isa_b.enable("has_fma").unwrap();
        isa_b.enable("has_f16c").unwrap();
        return isa_b.finish(flags).unwrap();
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        cranelift_native::builder().unwrap().finish(flags).unwrap()
    }
}

fn lower_f32_to_f16_with_extract(n: u32) {
    types::WIDE_SIMD.store(true, Relaxed);
    types::NATIVE_F16.store(false, Relaxed);
    types::F16C.store(true, Relaxed);
    types::NATIVE_BF16.store(false, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);
    #[cfg(target_arch = "x86_64")]
    cranelift_codegen::isa::x64::WIDE_VECTOR_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let ptr_ty: TypeHandle = PointerType::get(&ctx, 0).into();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let f16t: TypeHandle = FP16Type::get(&ctx).into();
    let i32t = IntegerType::get(&ctx, 32, Signedness::Signless);
    let vf32: TypeHandle = VectorType::get(&ctx, f32t, n, VectorTypeKind::Fixed).into();
    let vf16: TypeHandle = VectorType::get(&ctx, f16t, n, VectorTypeKind::Fixed).into();

    let fty = FuncType::get(&ctx, f16t, vec![ptr_ty, ptr_ty], false);
    let fname = format!("avx2_f16c_cast_{n}");
    let func = FuncOp::new(&mut ctx, Identifier::try_from(fname.as_str()).unwrap(), fty);
    let entry = func.get_or_create_entry_block(&mut ctx);
    let src = entry.deref(&ctx).get_argument(&ctx, 0);
    let dst = entry.deref(&ctx).get_argument(&ctx, 1);

    let ld = LoadOp::new(&mut ctx, src, vf32).get_operation();
    ld.insert_at_back(entry, &ctx);
    let v32 = ld.deref(&ctx).get_result(&ctx, 0);

    let tr = FPTruncOp::new(&mut ctx, v32, vf16).get_operation();
    tr.insert_at_back(entry, &ctx);
    let v16 = tr.deref(&ctx).get_result(&ctx, 0);

    let st = StoreOp::new(&mut ctx, v16, dst).get_operation();
    st.insert_at_back(entry, &ctx);

    // Non-`half_wide_op` use on `<n x f16>` forces `plan_wide` to reject
    // `(f16, n)` while `(f32, n)` stays a candidate.
    let idx0 = ConstantOp::new(
        &mut ctx,
        Box::new(IntegerAttr::new(i32t, APInt::from_u64(0, 32.try_into().unwrap()))),
    )
    .get_operation();
    idx0.insert_at_back(entry, &ctx);
    let idx0_val = idx0.deref(&ctx).get_result(&ctx, 0);
    let ext = ExtractElementOp::new(&mut ctx, v16, idx0_val).get_operation();
    ext.insert_at_back(entry, &ctx);

    let ext_val = ext.deref(&ctx).get_result(&ctx, 0);
    let ret = ReturnOp::new(&mut ctx, Some(ext_val)).get_operation();
    ret.insert_at_back(entry, &ctx);

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
    func.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&ctx),
        &mut st,
        test_isa(),
        &fname,
        &lower::NoHost,
    );
    assert!(!obj.is_empty(), "emitted object for n={n} must be non-empty");
}

#[test]
fn avx2_f16c_fptrunc_8_and_16_with_non_wide_f16_use() {
    lower_f32_to_f16_with_extract(8);
    lower_f32_to_f16_with_extract(16);
}
