//! `PLIRON_ALIGN16_SPILLVEC_X64=1`: internal `spill_vec` scratch slots for
//! dynamic `extractelement`/`insertelement` on >16-byte vectors (e.g. AVX2
//! `<8 x f32>` / `f32x8`) cap alignment at 16 B on x86-64, avoiding
//! `band(iadd(stack_addr, 31), -32)` so `slotprom`/`loadfwd`/`dse` can
//! eliminate dead scratch stores once `unroll` exposes constant lane indices.
//! Every x86-64 vector load/store lowers to unaligned `movdqu`/`vmovups`.

#![cfg(target_arch = "x86_64")]

use std::sync::atomic::Ordering::Relaxed;
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{lower, scan, types};
use pliron_llvm::ops::{ExtractElementOp, FuncOp, LoadOp, ReturnOp};
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

#[test]
fn x64_spill_vec_dyn_extract_caps_align16() {
    if std::env::var_os("PLIRON_ALIGN16_SPILLVEC_X64").is_none() {
        unsafe { std::env::set_var("PLIRON_ALIGN16_SPILLVEC_X64", "1") };
    }
    types::WIDE_SIMD.store(true, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);
    cranelift_codegen::isa::x64::WIDE_VECTOR_BITS.store(256, Relaxed);
    pliron_clif_opt::pipeline::X64_WIDE_VECTOR_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let i32ty: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();
    let f32ty: TypeHandle = FP32Type::get(&ctx).into();
    let vty: TypeHandle = VectorType::get(&ctx, f32ty, 8, VectorTypeKind::Fixed).into();

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("x64_spv_mod").unwrap());
    let fty = FuncType::get(&ctx, f32ty, vec![ptr, i32ty], false);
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
    let mut ib = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    ib.set("has_avx", "true").unwrap();
    ib.set("has_avx2", "true").unwrap();
    let isa = ib.finish(settings::Flags::new(fb)).unwrap();
    st.target = pliron_clif_opt::target::of_isa(&*isa);
    let obj = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&mut ctx),
        &mut st,
        isa,
        "k_spv",
        &lower::NoHost,
    );
    let path = std::env::temp_dir().join(format!("x64_spv_test_{}.o", std::process::id()));
    std::fs::write(&path, obj).unwrap();
    let out = std::process::Command::new("objdump")
        .args(["-d", path.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    let dis = String::from_utf8(out.stdout).unwrap();
    assert!(
        !dis.contains("0xffffffffffffffe0") && !dis.contains("$-0x20"),
        "x64 spill_vec for <8 x f32> must not emit dynamic 32-byte realign:\n{dis}"
    );
}
