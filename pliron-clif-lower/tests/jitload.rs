//! End-to-end execution tests for `pliron_clif_lower::jitload::LoadedObject`:
//! compiles pliron LLVM-dialect modules via `lower_to_jit_object`, maps and
//! relocates the resulting native ELF/Mach-O object in memory with zero LLVM,
//! and calls the JIT-compiled functions directly.

use cranelift_codegen::settings::{self, Configurable};
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, FP64Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{jitload::LoadedObject, lower, scan};
use pliron_llvm::ops::*;
use pliron_llvm::types::FuncType;

fn native_isa() -> std::sync::Arc<dyn cranelift_codegen::isa::TargetIsa> {
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(fb);
    cranelift_native::builder().unwrap().finish(flags).unwrap()
}

#[test]
fn jitload_executes_arith_and_libm_calls() {
    let mut ctx = Context::new();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let f64t: TypeHandle = FP64Type::get(&ctx).into();
    let i32t: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();

    // fn jit_ldexp_f32(x: f32, e: i32) -> f32 { ldexpf(x, e) }
    let fty1 = FuncType::get(&ctx, f32t, vec![f32t, i32t], false);
    let f1 = FuncOp::new(&mut ctx, Identifier::try_from("jit_ldexp_f32").unwrap(), fty1);
    let b1 = f1.get_or_create_entry_block(&mut ctx);
    let x1 = b1.deref(&ctx).get_argument(&ctx, 0);
    let e1 = b1.deref(&ctx).get_argument(&ctx, 1);
    let c1 = CallIntrinsicOp::new(&mut ctx, "llvm.ldexp.f32.i32".into(), fty1, vec![x1, e1])
        .get_operation();
    c1.insert_at_back(b1, &ctx);
    let r1 = c1.deref(&ctx).get_result(&ctx, 0);
    ReturnOp::new(&mut ctx, Some(r1))
        .get_operation()
        .insert_at_back(b1, &ctx);

    // fn jit_sin_f64(x: f64) -> f64 { sin(x) }
    let fty2 = FuncType::get(&ctx, f64t, vec![f64t], false);
    let f2 = FuncOp::new(&mut ctx, Identifier::try_from("jit_sin_f64").unwrap(), fty2);
    let b2 = f2.get_or_create_entry_block(&mut ctx);
    let x2 = b2.deref(&ctx).get_argument(&ctx, 0);
    let c2 = CallIntrinsicOp::new(&mut ctx, "llvm.sin.f64".into(), fty2, vec![x2]).get_operation();
    c2.insert_at_back(b2, &ctx);
    let r2 = c2.deref(&ctx).get_result(&ctx, 0);
    ReturnOp::new(&mut ctx, Some(r2))
        .get_operation()
        .insert_at_back(b2, &ctx);

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("jit_mod").unwrap());
    f1.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    f2.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&ctx),
        &mut st,
        native_isa(),
        "jit_mod",
        &lower::NoHost,
    );

    let loaded = LoadedObject::load(&obj).expect("LoadedObject::load should succeed");

    let addr1 = loaded.lookup("jit_ldexp_f32").expect("jit_ldexp_f32 symbol");
    let fn1: extern "C" fn(f32, i32) -> f32 = unsafe { std::mem::transmute(addr1) };
    assert_eq!(fn1(1.5, 4), 24.0);
    assert_eq!(fn1(3.0, -2), 0.75);

    let addr2 = loaded.lookup("jit_sin_f64").expect("jit_sin_f64 symbol");
    let fn2: extern "C" fn(f64) -> f64 = unsafe { std::mem::transmute(addr2) };
    let y = fn2(std::f64::consts::FRAC_PI_2);
    assert!((y - 1.0).abs() < 1e-12, "sin(pi/2) got {y}");

    // Non-existent symbol returns None cleanly.
    assert!(loaded.lookup("no_such_symbol").is_none());
}

#[test]
fn jitload_executes_float_consts_and_loop() {
    use pliron::builtin::attributes::FPDoubleAttr;
    use pliron_llvm::op_interfaces::BinArithOp;
    use pliron_llvm::ops::{FAddOp, FMulOp};
    use rustc_apfloat::{Float, ieee::Double};

    let mut ctx = Context::new();
    let f64t: TypeHandle = FP64Type::get(&ctx).into();
    let fty = FuncType::get(&ctx, f64t, vec![f64t], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("jit_fma_const").unwrap(), fty);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let x = blk.deref(&ctx).get_argument(&ctx, 0);

    // Non-trivial f64 constants force constant-pool / .rodata PC-relative relocs.
    let c_pi = ConstantOp::new(
        &mut ctx,
        Box::new(FPDoubleAttr(Double::from_bits(
            std::f64::consts::PI.to_bits() as u128,
        ))),
    )
    .get_operation();
    c_pi.insert_at_back(blk, &ctx);
    let pi = c_pi.deref(&ctx).get_result(&ctx, 0);

    let c_e = ConstantOp::new(
        &mut ctx,
        Box::new(FPDoubleAttr(Double::from_bits(
            std::f64::consts::E.to_bits() as u128,
        ))),
    )
    .get_operation();
    c_e.insert_at_back(blk, &ctx);
    let e = c_e.deref(&ctx).get_result(&ctx, 0);

    let mul = FMulOp::new(&mut ctx, x, pi).get_operation();
    mul.insert_at_back(blk, &ctx);
    let mval = mul.deref(&ctx).get_result(&ctx, 0);

    let add = FAddOp::new(&mut ctx, mval, e).get_operation();
    add.insert_at_back(blk, &ctx);
    let aval = add.deref(&ctx).get_result(&ctx, 0);

    ReturnOp::new(&mut ctx, Some(aval))
        .get_operation()
        .insert_at_back(blk, &ctx);

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("jit_const").unwrap());
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&ctx),
        &mut st,
        native_isa(),
        "jit_const",
        &lower::NoHost,
    );

    let loaded = LoadedObject::load(&obj).expect("LoadedObject::load should succeed");
    let addr = loaded.lookup("jit_fma_const").expect("jit_fma_const symbol");
    let func: extern "C" fn(f64) -> f64 = unsafe { std::mem::transmute(addr) };
    let got = func(2.5);
    let expect = 2.5 * std::f64::consts::PI + std::f64::consts::E;
    assert!((got - expect).abs() < 1e-12, "got {got}, expected {expect}");
}
