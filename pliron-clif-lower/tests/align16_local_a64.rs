//! `PLIRON_ALIGN16_LOCAL_A64=1`: non-escaping over-aligned (>16 B) local
//! allocas on AArch64 lower to plain 16-byte-aligned `stack_addr` slots
//! instead of `band(iadd(stack_addr, align-1), -align)`, letting `slotprom`,
//! `loadfwd`, and `dse` eliminate dead scratch stores (CubeCL tile-DSL
//! `hold_in_f32` `<8 x f32>` scratch alloca).

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::Ordering::Relaxed;
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{lower, scan, types};
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::{
    AllocaOp, FuncOp, GepIndex, GetElementPtrOp, LoadOp, PtrToIntOp, ReturnOp, StoreOp,
};
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};
use pliron::builtin::attributes::IntegerAttr;
use pliron::utils::apint::APInt;

fn compile_alloca(escape: bool, align: u64) -> String {
    if std::env::var_os("PLIRON_ALIGN16_LOCAL_A64").is_none() {
        unsafe { std::env::set_var("PLIRON_ALIGN16_LOCAL_A64", "1") };
    }
    types::WIDE_SIMD.store(true, Relaxed);

    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let i32ty = IntegerType::get(&ctx, 32, Signedness::Signless);
    let i64ty: TypeHandle = IntegerType::get(&ctx, 64, Signedness::Signless).into();
    let f32ty: TypeHandle = FP32Type::get(&ctx).into();
    let vty: TypeHandle = VectorType::get(&ctx, f32ty, 8, VectorTypeKind::Fixed).into();
    let v4ty: TypeHandle = VectorType::get(&ctx, f32ty, 4, VectorTypeKind::Fixed).into();
    let ret_ty: TypeHandle = if escape { i64ty } else { v4ty };

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("a16_mod").unwrap());
    let fty = FuncType::get(&ctx, ret_ty, vec![ptr], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k_a16").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let src = blk.deref(&ctx).get_argument(&ctx, 0);

    let ld_in = LoadOp::new(&mut ctx, src, vty).get_operation();
    ld_in.insert_at_back(blk, &ctx);
    let val = ld_in.deref(&ctx).get_result(&ctx, 0);

    let one = pliron_llvm::ops::ConstantOp::new(
        &mut ctx,
        Box::new(IntegerAttr::new(
            i32ty,
            APInt::from_u32(1, std::num::NonZero::new(32).unwrap()),
        )),
    )
    .get_operation();
    one.insert_at_back(blk, &ctx);
    let one_r = one.deref(&ctx).get_result(&ctx, 0);

    let alloca = AllocaOp::new(&mut ctx, vty, one_r, 0).get_operation();
    alloca.insert_at_back(blk, &ctx);
    let aptr = alloca.deref(&ctx).get_result(&ctx, 0);

    let st_tmp = StoreOp::new(&mut ctx, val, aptr).get_operation();
    st_tmp.insert_at_back(blk, &ctx);

    let ret_v = if escape {
        let p2i = PtrToIntOp::new(&mut ctx, aptr, i64ty).get_operation();
        p2i.insert_at_back(blk, &ctx);
        p2i.deref(&ctx).get_result(&ctx, 0)
    } else {
        let gep = GetElementPtrOp::new(
            &mut ctx,
            aptr,
            vec![GepIndex::Constant(0)],
            f32ty,
        )
        .get_operation();
        gep.insert_at_back(blk, &ctx);
        let gep_r = gep.deref(&ctx).get_result(&ctx, 0);
        let ld = LoadOp::new(&mut ctx, gep_r, v4ty).get_operation();
        ld.insert_at_back(blk, &ctx);
        ld.deref(&ctx).get_result(&ctx, 0)
    };
    let ret = ReturnOp::new(&mut ctx, Some(ret_v)).get_operation();
    ret.insert_at_back(blk, &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    st.allocas.insert(aptr, (32, align));

    use cranelift_codegen::settings::{self, Configurable};
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(fb))
        .unwrap();
    st.target = pliron_clif_opt::target::of_isa(&*isa);
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        isa,
        "k_a16",
        &lower::NoHost,
    );
    let path = std::env::temp_dir().join(format!("a16_test_{}_{}.o", std::process::id(), escape));
    std::fs::write(&path, obj).unwrap();
    let out = std::process::Command::new("llvm-objdump")
        .args(["-d", path.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn aarch64_non_escaping_align32_lowers_to_plain_slot_and_drops_dead_stores() {
    let dis = compile_alloca(false, 32);
    assert!(
        !dis.contains("0xffffffffffffffe0") && !dis.contains("#-0x20") && !dis.contains("#-32"),
        "expected dynamic 32-byte realign to be eliminated:\n{dis}"
    );
    assert!(
        !dis.contains("str\tq") && !dis.contains("stp\tq"),
        "expected dead scratch vector stores to be eliminated:\n{dis}"
    );
}

#[test]
fn aarch64_escaping_align32_keeps_dynamic_realign() {
    let dis = compile_alloca(true, 32);
    assert!(
        dis.contains("0xffffffffffffffe0") || dis.contains("#-0x20") || dis.contains("#-32"),
        "escaping align-32 alloca must preserve dynamic 32-byte alignment:\n{dis}"
    );
}

#[test]
fn aarch64_spill_vec_dyn_extract_caps_align16() {
    use pliron_llvm::ops::ExtractElementOp;
    if std::env::var_os("PLIRON_ALIGN16_LOCAL_A64").is_none() {
        unsafe { std::env::set_var("PLIRON_ALIGN16_LOCAL_A64", "1") };
    }
    types::WIDE_SIMD.store(true, Relaxed);

    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let i32ty: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();
    let f32ty: TypeHandle = FP32Type::get(&ctx).into();
    let vty: TypeHandle = VectorType::get(&ctx, f32ty, 8, VectorTypeKind::Fixed).into();

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("spv_mod").unwrap());
    let fty = FuncType::get(&mut ctx, f32ty, vec![ptr, i32ty], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k_spv").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let src = blk.deref(&ctx).get_argument(&ctx, 0);
    let idx = blk.deref(&ctx).get_argument(&ctx, 1);

    let ld = LoadOp::new(&mut ctx, src, vty).get_operation();
    ld.insert_at_back(blk, &ctx);
    let val = ld.deref(&ctx).get_result(&ctx, 0);

    let ext = ExtractElementOp::new(&mut ctx, val, idx).get_operation();
    ext.insert_at_back(blk, &ctx);
    let er = ext.deref(&ctx).get_result(&ctx, 0);

    let ret = ReturnOp::new(&mut ctx, Some(er)).get_operation();
    ret.insert_at_back(blk, &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    use cranelift_codegen::settings::{self, Configurable};
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(fb))
        .unwrap();
    st.target = pliron_clif_opt::target::of_isa(&*isa);
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        isa,
        "k_spv",
        &lower::NoHost,
    );
    let path = std::env::temp_dir().join(format!("spv_test_{}.o", std::process::id()));
    std::fs::write(&path, obj).unwrap();
    let out = std::process::Command::new("llvm-objdump")
        .args(["-d", path.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    let dis = String::from_utf8(out.stdout).unwrap();
    assert!(
        !dis.contains("0xffffffffffffffe0") && !dis.contains("#-0x20") && !dis.contains("#-32"),
        "spill_vec for <8 x f32> must not emit dynamic 32-byte realign:\n{dis}"
    );
}
