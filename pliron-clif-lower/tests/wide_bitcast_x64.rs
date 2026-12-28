//! Regression test for `PLIRON_VSELECT_WIDE_BITCAST=1`: a same-length
//! `<n x f32> <-> <n x i32>` `BitcastOp` must NOT force `scalarize::plan_wide`
//! to drop `<n x i32>` / `<n x f32>` from 256-bit `ymm` leaves back to 128-bit
//! (`max_pool2d_with_indices_backward`: 341 -> 93 ms on x86-64 AVX2).
//!
//! Negative case: a bitcast between mismatched lane widths (`<64 x i32>` <->
//! `<32 x i64>`) must still be rejected by `plan_wide`.

use std::sync::atomic::Ordering::Relaxed;

use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{scalarize, types};
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::{BitcastOp, FuncOp, LoadOp, ReturnOp, StoreOp};
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

fn run_plan(wide_same_elem: bool) -> bool {
    types::WIDE_SIMD.store(true, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let i32t: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();
    let i64t: TypeHandle = IntegerType::get(&ctx, 64, Signedness::Signless).into();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&ctx).into();

    let v64i32: TypeHandle = VectorType::get(&ctx, i32t, 64, VectorTypeKind::Fixed).into();
    let vdst: TypeHandle = if wide_same_elem {
        VectorType::get(&ctx, f32t, 64, VectorTypeKind::Fixed).into()
    } else {
        VectorType::get(&ctx, i64t, 32, VectorTypeKind::Fixed).into()
    };

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
    let fty = FuncType::get(&ctx, void_ty, vec![ptr, ptr], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let p_in = blk.deref(&ctx).get_argument(&ctx, 0);
    let p_out = blk.deref(&ctx).get_argument(&ctx, 1);

    let ld = LoadOp::new(&mut ctx, p_in, v64i32).get_operation();
    ld.insert_at_back(blk, &ctx);
    let ld_v = ld.deref(&ctx).get_result(&ctx, 0);
    let bc = BitcastOp::new(&mut ctx, ld_v, vdst).get_operation();
    bc.insert_at_back(blk, &ctx);
    let bc_v = bc.deref(&ctx).get_result(&ctx, 0);
    let st = StoreOp::new(&mut ctx, bc_v, p_out).get_operation();
    st.insert_at_back(blk, &ctx);
    ReturnOp::new(&mut ctx, None)
        .get_operation()
        .insert_at_back(blk, &ctx);

    let func = f.get_operation();
    scalarize::plan_wide(&mut ctx, &[func]);
    // With `wide_bitcast` enabled, `<64 x i32>` gets 256-bit (8-lane) leaves,
    // so 64 lanes fit in 8 leaves instead of 16.
    types::leaves(&ctx, v64i32).len() == 8
}

#[test]
fn wide_bitcast_f32_i32_same_length_only() {
    if std::env::var_os("PLIRON_VSELECT_WIDE").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_WIDE", "1") };
    }
    if std::env::var_os("PLIRON_VSELECT_WIDE_BITCAST").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_WIDE_BITCAST", "1") };
    }
    let want_on = std::env::var("PLIRON_VSELECT_WIDE_BITCAST").as_deref() == Ok("1");
    assert_eq!(
        run_plan(true),
        want_on,
        "expected <64 x i32> <-> <64 x f32> wide={want_on}"
    );
    assert!(
        !run_plan(false),
        "mismatched <64 x i32> <-> <32 x i64> bitcast must stay narrow"
    );
}
