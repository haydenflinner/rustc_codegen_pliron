//! End-to-end check for `PLIRON_VSELECT_MASK=1` from pliron LLVM dialect
//! `SelectOp(i1, <16 x f32>, <16 x f32>)` and `SelectOp(i1, <32 x f16>, <32 x f16>)`
//! through `scalarize::run` + `lower_to_jit_object` on AArch64.

#![cfg(target_arch = "aarch64")]

use std::sync::atomic::Ordering::Relaxed;
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP16Type, FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{lower, scan, types};
use pliron_llvm::ops::{FuncOp, LoadOp, ReturnOp, SelectOp, StoreOp, ZeroOp};
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

fn compile_vselect(elem_is_f16: bool, n: u32) -> Vec<u8> {
    if std::env::var_os("PLIRON_VSELECT_MASK").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_MASK", "1") };
    }
    types::WIDE_SIMD.store(true, Relaxed);
    types::NATIVE_F16.store(true, Relaxed);
    types::F16C.store(true, Relaxed);

    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let i1t: TypeHandle = IntegerType::get(&ctx, 1, Signedness::Signless).into();
    let elem: TypeHandle = if elem_is_f16 {
        FP16Type::get(&ctx).into()
    } else {
        FP32Type::get(&ctx).into()
    };
    let vty: TypeHandle = VectorType::get(&ctx, elem, n, VectorTypeKind::Fixed).into();
    let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&ctx).into();

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("vsel_mod").unwrap());
    let fty = FuncType::get(&ctx, void_ty, vec![i1t, ptr, ptr], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k_vsel").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let c = blk.deref(&ctx).get_argument(&ctx, 0);
    let p0 = blk.deref(&ctx).get_argument(&ctx, 1);
    let p1 = blk.deref(&ctx).get_argument(&ctx, 2);

    let ld = LoadOp::new(&mut ctx, p0, vty).get_operation();
    ld.insert_at_back(blk, &ctx);
    let x = ld.deref(&ctx).get_result(&ctx, 0);
    let z = ZeroOp::new(&mut ctx, vty).get_operation();
    z.insert_at_back(blk, &ctx);
    let y = z.deref(&ctx).get_result(&ctx, 0);
    let sel = SelectOp::new(&mut ctx, c, x, y).get_operation();
    sel.insert_at_back(blk, &ctx);
    let r = sel.deref(&ctx).get_result(&ctx, 0);
    let st = StoreOp::new(&mut ctx, r, p1).get_operation();
    st.insert_at_back(blk, &ctx);
    let ret = ReturnOp::new(&mut ctx, None).get_operation();
    ret.insert_at_back(blk, &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    use cranelift_codegen::settings::{self, Configurable};
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed_and_size").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    ib.set("has_fp16", "true").unwrap();
    let isa = ib.finish(settings::Flags::new(fb)).unwrap();
    st.target = pliron_clif_opt::target::of_isa(&*isa);
    lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        isa,
        "k_vsel",
        &lower::NoHost,
    )
}

fn disasm(obj: &[u8]) -> String {
    let path = std::env::temp_dir().join(format!("vsel_test_{}.o", std::process::id()));
    std::fs::write(&path, obj).unwrap();
    let out = std::process::Command::new("llvm-objdump")
        .args(["-d", path.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn scalar_cond_vec_select_f32x16_and_f16x32() {
    let d32 = disasm(&compile_vselect(false, 16));
    assert!(!d32.contains("fcsel"), "unexpected fcsel in f32x16:\n{d32}");
    assert!(
        d32.contains("and.16b") || d32.contains("and\tv"),
        "expected vector and in f32x16:\n{d32}"
    );
    let d16 = disasm(&compile_vselect(true, 32));
    assert!(!d16.contains("fcsel"), "unexpected fcsel in f16x32:\n{d16}");
    assert!(
        d16.contains("and.16b") || d16.contains("and\tv"),
        "expected vector and in f16x32:\n{d16}"
    );
}

#[test]
fn splat_bool_vec_select_f32x16_and_f16x32() {
    use pliron::builtin::attributes::IntegerAttr;
    use pliron::utils::apint::APInt;
    use pliron_llvm::ops::{ConstantOp, InsertElementOp, PoisonOp, ShuffleVectorOp};

    if std::env::var_os("PLIRON_VSELECT_MASK").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_MASK", "1") };
    }
    types::WIDE_SIMD.store(true, Relaxed);
    types::NATIVE_F16.store(true, Relaxed);
    types::F16C.store(true, Relaxed);

    for (elem_is_f16, n) in [(false, 16u32), (true, 32u32)] {
        let mut ctx = Context::new();
        let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
        let i1t: TypeHandle = IntegerType::get(&ctx, 1, Signedness::Signless).into();
        let i32t: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();
        let elem: TypeHandle = if elem_is_f16 {
            FP16Type::get(&ctx).into()
        } else {
            FP32Type::get(&ctx).into()
        };
        let vty: TypeHandle = VectorType::get(&ctx, elem, n, VectorTypeKind::Fixed).into();
        let mty: TypeHandle = VectorType::get(&ctx, i1t, n, VectorTypeKind::Fixed).into();
        let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&ctx).into();

        let m = ModuleOp::new(&mut ctx, Identifier::try_from("vsel_splat_mod").unwrap());
        let fty = FuncType::get(&ctx, void_ty, vec![i1t, ptr, ptr], false);
        let f = FuncOp::new(&mut ctx, Identifier::try_from("k_vsel_splat").unwrap(), fty);
        f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
        let blk = f.get_or_create_entry_block(&mut ctx);
        let c = blk.deref(&ctx).get_argument(&ctx, 0);
        let p0 = blk.deref(&ctx).get_argument(&ctx, 1);
        let p1 = blk.deref(&ctx).get_argument(&ctx, 2);

        let ld = LoadOp::new(&mut ctx, p0, vty).get_operation();
        ld.insert_at_back(blk, &ctx);
        let x = ld.deref(&ctx).get_result(&ctx, 0);
        let z = ZeroOp::new(&mut ctx, vty).get_operation();
        z.insert_at_back(blk, &ctx);
        let y = z.deref(&ctx).get_result(&ctx, 0);

        let pv = PoisonOp::new(&mut ctx, mty).get_operation();
        pv.insert_at_back(blk, &ctx);
        let pvr = pv.deref(&ctx).get_result(&ctx, 0);
        let i32ty = IntegerType::get(&ctx, 32, Signedness::Signless);
        let z32 = ConstantOp::new(
            &mut ctx,
            Box::new(IntegerAttr::new(
                i32ty,
                APInt::from_u32(0, std::num::NonZero::new(32).unwrap()),
            )),
        )
        .get_operation();
        z32.insert_at_back(blk, &ctx);
        let z32r = z32.deref(&ctx).get_result(&ctx, 0);
        let ins = InsertElementOp::new(&mut ctx, pvr, c, z32r).get_operation();
        ins.insert_at_back(blk, &ctx);
        let insr = ins.deref(&ctx).get_result(&ctx, 0);
        let sh = ShuffleVectorOp::new(&mut ctx, insr, pvr, vec![0i32; n as usize]).get_operation();
        sh.insert_at_back(blk, &ctx);
        let shr = sh.deref(&ctx).get_result(&ctx, 0);

        let sel = SelectOp::new(&mut ctx, shr, x, y).get_operation();
        sel.insert_at_back(blk, &ctx);
        let r = sel.deref(&ctx).get_result(&ctx, 0);
        let st = StoreOp::new(&mut ctx, r, p1).get_operation();
        st.insert_at_back(blk, &ctx);
        let ret = ReturnOp::new(&mut ctx, None).get_operation();
        ret.insert_at_back(blk, &ctx);

        let mut st = scan::scan(&mut ctx, m.get_operation());
        use cranelift_codegen::settings::{self, Configurable};
        let mut fb = settings::builder();
        fb.set("is_pic", "true").unwrap();
        fb.set("opt_level", "speed_and_size").unwrap();
        let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
        ib.set("has_fp16", "true").unwrap();
        let isa = ib.finish(settings::Flags::new(fb)).unwrap();
        st.target = pliron_clif_opt::target::of_isa(&*isa);
        let obj = lower::lower_to_jit_object(
            false,
            lower::CtxSlot::Ref(&mut ctx),
            &mut st,
            isa,
            "k_vsel_splat",
            &lower::NoHost,
        );
        let d = disasm(&obj);
        let _ = i32t;
        assert!(
            !d.contains("fcsel"),
            "unexpected fcsel in splat-bool (f16={elem_is_f16} n={n}):\n{d}"
        );
        assert!(
            d.contains("and.16b") || d.contains("and\tv"),
            "expected vector and in splat-bool (f16={elem_is_f16} n={n}):\n{d}"
        );
    }
}
