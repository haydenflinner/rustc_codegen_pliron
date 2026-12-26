//! Tests for the three x86-64 CubeCL tail fixes:
//! 1. `PLIRON_VSELECT_WIDE`: 256-bit `I32X8`/`F32X8` `icmp`+`select` + `splat`
//!    (`max_pool2d_with_indices_backward`, 3.08x).
//! 2. `PLIRON_F16_EXACT_DEEP`: O(N) memoized `exact_in` over deep `insertelement`
//!    chains (`compute_direct_f16` n=16/32), preserving IEEE 754 rounding
//!    between consecutive arithmetic ops.
//! 3. `PLIRON_FMULADD_SPLIT`: split `llvm.fmuladd` into `fmul + fadd` on no-FMA
//!    targets (SSE2) while keeping `llvm.fma` single-rounded (`fmaf` libcall).

use std::sync::atomic::Ordering::Relaxed;

use pliron::builtin::attributes::{IntegerAttr, StringAttr};
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP16Type, FP32Type, IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::{TypeHandle, Typed};
use pliron::utils::apint::APInt;
use pliron::value::Value;
use pliron_clif_lower::{scalarize, scan, types};
use pliron_llvm::attributes::ICmpPredicateAttr;
use pliron_llvm::op_interfaces::BinArithOp;
use pliron_llvm::ops::*;
use pliron_llvm::types::{FuncType, PointerType, VectorType, VectorTypeKind};

fn set_env_default(k: &str, v: &str) {
    if std::env::var_os(k).is_none() {
        unsafe { std::env::set_var(k, v) };
    }
}

fn init_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        set_env_default("PLIRON_VSELECT", "1");
        set_env_default("PLIRON_VSPLAT", "1");
        set_env_default("PLIRON_F16SPLAT", "1");
        set_env_default("PLIRON_VSELECT_WIDE", "1");
        set_env_default("PLIRON_F16_EXACT_DEEP", "1");
        set_env_default("PLIRON_FMULADD_SPLIT", "1");
    });
}

fn vec_ty(ctx: &mut Context, e: TypeHandle, n: u32) -> TypeHandle {
    VectorType::get(ctx, e, n, VectorTypeKind::Fixed).into()
}

fn const_i32(ctx: &mut Context, blk: Ptr<pliron::basic_block::BasicBlock>, v: u64) -> Value {
    let i32t = IntegerType::get(ctx, 32, Signedness::Signless);
    let a = IntegerAttr::new(i32t, APInt::from_u64(v, 32.try_into().unwrap()));
    let op = ConstantOp::new(ctx, Box::new(a)).get_operation();
    op.insert_at_back(blk, ctx);
    op.deref(ctx).get_result(ctx, 0)
}

#[test]
fn vselect_wide_i32x8_f32x8_fuses_and_stays_wide() {
    init_env();
    types::WIDE_SIMD.store(true, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let ptr = PointerType::get(&mut ctx, 0).into();
    let i32t: TypeHandle = IntegerType::get(&mut ctx, 32, Signedness::Signless).into();
    let f32t: TypeHandle = FP32Type::get(&mut ctx).into();
    let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&mut ctx).into();
    let v64i32 = vec_ty(&mut ctx, i32t, 64);
    let v64f32 = vec_ty(&mut ctx, f32t, 64);

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
    let fty = FuncType::get(&ctx, void_ty, vec![ptr, ptr, ptr, i32t], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("pool_bwd").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let p_idx = blk.deref(&ctx).get_argument(&ctx, 0);
    let p_grad = blk.deref(&ctx).get_argument(&ctx, 1);
    let p_out = blk.deref(&ctx).get_argument(&ctx, 2);
    let target = blk.deref(&ctx).get_argument(&ctx, 3);

    let ld_idx = LoadOp::new(&mut ctx, p_idx, v64i32).get_operation();
    ld_idx.insert_at_back(blk, &ctx);
    let idx_v = ld_idx.deref(&ctx).get_result(&ctx, 0);

    let ld_grad = LoadOp::new(&mut ctx, p_grad, v64f32).get_operation();
    ld_grad.insert_at_back(blk, &ctx);
    let grad_v = ld_grad.deref(&ctx).get_result(&ctx, 0);

    let p_vec = PoisonOp::new(&mut ctx, v64i32).get_operation();
    p_vec.insert_at_back(blk, &ctx);
    let pv1 = p_vec.deref(&ctx).get_result(&ctx, 0);
    let c0 = const_i32(&mut ctx, blk, 0);
    let ins = InsertElementOp::new(&mut ctx, pv1, target, c0).get_operation();
    ins.insert_at_back(blk, &ctx);
    let ins_v = ins.deref(&ctx).get_result(&ctx, 0);
    let p_vec2 = PoisonOp::new(&mut ctx, v64i32).get_operation();
    p_vec2.insert_at_back(blk, &ctx);
    let pv2 = p_vec2.deref(&ctx).get_result(&ctx, 0);
    let shuf = ShuffleVectorOp::new(&mut ctx, ins_v, pv2, vec![0i32; 64]).get_operation();
    shuf.insert_at_back(blk, &ctx);
    let splat_v = shuf.deref(&ctx).get_result(&ctx, 0);

    let cmp = ICmpOp::new(&mut ctx, ICmpPredicateAttr::EQ, idx_v, splat_v).get_operation();
    cmp.insert_at_back(blk, &ctx);
    let cmp_v = cmp.deref(&ctx).get_result(&ctx, 0);
    let zf = ZeroOp::new(&mut ctx, v64f32).get_operation();
    zf.insert_at_back(blk, &ctx);
    let zf_v = zf.deref(&ctx).get_result(&ctx, 0);
    let sel = SelectOp::new(&mut ctx, cmp_v, grad_v, zf_v).get_operation();
    sel.insert_at_back(blk, &ctx);
    let sel_v = sel.deref(&ctx).get_result(&ctx, 0);

    let st = StoreOp::new(&mut ctx, sel_v, p_out).get_operation();
    st.insert_at_back(blk, &ctx);
    let ret = ReturnOp::new(&mut ctx, None).get_operation();
    ret.insert_at_back(blk, &ctx);

    let mut st = scan::scan(&mut ctx, m.get_operation());
    let leaves_i32 = types::leaves(&ctx, v64i32);
    let leaves_f32 = types::leaves(&ctx, v64f32);
    assert_eq!(leaves_i32.len(), 8, "expected 8x I32X8 leaves, got {leaves_i32:?}");
    assert_eq!(leaves_f32.len(), 8, "expected 8x F32X8 leaves, got {leaves_f32:?}");
    assert_eq!(leaves_i32[0].1, cranelift_codegen::ir::types::I32X8);
    assert_eq!(leaves_f32[0].1, cranelift_codegen::ir::types::F32X8);

    let ops: Vec<_> = blk.deref(&ctx).iter(&ctx).collect();
    let intrs: Vec<String> = ops
        .iter()
        .filter_map(|&o| Operation::get_op::<CallIntrinsicOp>(o, &ctx))
        .map(|c| String::from(c.get_attr_llvm_intrinsic_name(&ctx).unwrap().clone()))
        .collect();
    assert!(intrs.iter().any(|n| n == "pliron.vsplat"), "expected pliron.vsplat, got {intrs:?}");
    assert!(intrs.iter().any(|n| n == "pliron.vcmp.eq.s"), "expected pliron.vcmp.eq.s, got {intrs:?}");
    assert!(intrs.iter().any(|n| n == "pliron.vbitselect"), "expected pliron.vbitselect, got {intrs:?}");
    assert_eq!(
        ops.iter().filter(|&&o| Operation::get_op::<SelectOp>(o, &ctx).is_some()).count(),
        0,
        "SelectOp should not be scalarized"
    );

    #[cfg(any(target_arch = "x86_64", feature = "cross-x86"))]
    {
        use cranelift_codegen::settings::{self, Configurable};
        use object::{Object, ObjectSection};
        use pliron_clif_lower::lower;
        cranelift_codegen::isa::x64::WIDE_VECTOR_BITS.store(256, Relaxed);
        pliron_clif_opt::pipeline::X64_WIDE_VECTOR_BITS.store(256, Relaxed);
        let mut fb = settings::builder();
        fb.set("is_pic", "true").unwrap();
        fb.set("opt_level", "speed_and_size").unwrap();
        let flags = settings::Flags::new(fb);
        let triple: target_lexicon::Triple = "x86_64-unknown-linux-gnu".parse().unwrap();
        let mut ib = cranelift_codegen::isa::lookup(triple).unwrap();
        for feat in ["has_avx", "has_avx2", "has_fma"] {
            ib.enable(feat).unwrap();
        }
        let isa = ib.finish(flags).unwrap();
        st.target = pliron_clif_opt::target::of_isa(&*isa);
        let bytes = lower::lower_to_object(
            false,
            false,
            lower::CtxSlot::Ref(&ctx),
            &mut st,
            isa,
            "pool_bwd",
            &lower::NoHost,
        );
        let obj = object::File::parse(&*bytes).unwrap();
        let text_len: usize = obj
            .sections()
            .filter(|s| s.name() == Ok(".text") || s.name().is_ok_and(|n| n.starts_with(".text.")))
            .map(|s| s.size() as usize)
            .sum();
        assert!(
            text_len > 0 && text_len < 600,
            "expected compact AVX2 8x vpcmpeqd+blend code (< 600 B), got {text_len} B"
        );
    }
    types::WIDE_F32_BITS.store(0, Relaxed);
}

#[test]
fn f16_exact_deep_folds_32_lane_insert_chain_and_keeps_arith_rounding() {
    init_env();
    types::WIDE_SIMD.store(true, Relaxed);
    types::NATIVE_F16.store(false, Relaxed);
    types::F16C.store(true, Relaxed);
    types::WIDE_F32_BITS.store(256, Relaxed);

    let mut ctx = Context::new();
    let f16t: TypeHandle = FP16Type::get(&mut ctx).into();
    let v32f16 = vec_ty(&mut ctx, f16t, 32);
    let fty = FuncType::get(&ctx, v32f16, vec![f16t, v32f16], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("t").unwrap(), fty);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let s = blk.deref(&ctx).get_argument(&ctx, 0);
    let other = blk.deref(&ctx).get_argument(&ctx, 1);

    // 32-lane insertelement chain (exceeds legacy depth 8).
    let z = ZeroOp::new(&mut ctx, v32f16).get_operation();
    z.insert_at_back(blk, &ctx);
    let mut cur = z.deref(&ctx).get_result(&ctx, 0);
    for lane in 0..32u64 {
        let idx = const_i32(&mut ctx, blk, lane);
        let ins = InsertElementOp::new(&mut ctx, cur, s, idx).get_operation();
        ins.insert_at_back(blk, &ctx);
        cur = ins.deref(&ctx).get_result(&ctx, 0);
    }
    // Two consecutive f16 adds: rounding between add1 and add2 MUST stay.
    let add1 = FAddOp::new(&mut ctx, cur, other).get_operation();
    add1.insert_at_back(blk, &ctx);
    let r1 = add1.deref(&ctx).get_result(&ctx, 0);
    let add2 = FAddOp::new(&mut ctx, r1, other).get_operation();
    add2.insert_at_back(blk, &ctx);
    let r2 = add2.deref(&ctx).get_result(&ctx, 0);
    let ret = ReturnOp::new(&mut ctx, Some(r2)).get_operation();
    ret.insert_at_back(blk, &ctx);

    scalarize::promote(&mut ctx, f.get_operation());
    let ops: Vec<_> = blk.deref(&ctx).iter(&ctx).collect();
    let vec_exts = ops
        .iter()
        .filter(|&&o| {
            Operation::get_op::<FPExtOp>(o, &ctx).is_some()
                && o.deref(&ctx)
                    .get_result(&ctx, 0)
                    .get_type(&ctx)
                    .deref(&ctx)
                    .downcast_ref::<VectorType>()
                    .is_some()
        })
        .count();
    // Without PLIRON_F16_EXACT_DEEP, lanes 8..31 add 24 redundant vector FPExtOps
    // (total 28). With it, only 4 vector FPExtOps remain: initial `zero` at lane 0,
    // `other` for add1, `add1`'s rounded result for add2, and `other` for add2.
    assert_eq!(
        vec_exts, 4,
        "expected exactly 4 vector FPExtOps after deep exact_in folding, got {vec_exts}"
    );
    // Exactness check: add2's first operand MUST still be an FPExtOp(FPTruncOp(add1)),
    // preserving IEEE 754 f16 rounding between consecutive additions.
    let fadds: Vec<_> = ops
        .iter()
        .copied()
        .filter(|&o| Operation::get_op::<FAddOp>(o, &ctx).is_some())
        .collect();
    assert_eq!(fadds.len(), 2);
    let add2_lhs = fadds[1].deref(&ctx).get_operand(&ctx, 0);
    let lhs_op = add2_lhs.defining_op().expect("add2 lhs def");
    assert!(
        Operation::get_op::<FPExtOp>(lhs_op, &ctx).is_some(),
        "IEEE 754 rounding between consecutive f16 fadds must be preserved"
    );
    types::WIDE_F32_BITS.store(0, Relaxed);
}

#[cfg(any(target_arch = "x86_64", feature = "cross-x86"))]
#[test]
fn fmuladd_splits_on_x64_sse2_while_fma_keeps_libcall() {
    use cranelift_codegen::settings::{self, Configurable};
    use object::{Object, ObjectSection, ObjectSymbol};
    use pliron_clif_lower::lower;

    init_env();
    types::WIDE_SIMD.store(true, Relaxed);
    types::WIDE_F32_BITS.store(0, Relaxed);

    let compile_intr = |intr_name: &str, enable_fma: bool| -> Vec<String> {
        let mut ctx = Context::new();
        let ptr = PointerType::get(&mut ctx, 0).into();
        let f32t: TypeHandle = FP32Type::get(&mut ctx).into();
        let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&mut ctx).into();
        let v4f32 = vec_ty(&mut ctx, f32t, 4);

        let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
        let fty = FuncType::get(&ctx, void_ty, vec![ptr, ptr, ptr, ptr], false);
        let f = FuncOp::new(&mut ctx, Identifier::try_from("k").unwrap(), fty);
        f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
        let blk = f.get_or_create_entry_block(&mut ctx);
        let pa = blk.deref(&ctx).get_argument(&ctx, 0);
        let pb = blk.deref(&ctx).get_argument(&ctx, 1);
        let pc = blk.deref(&ctx).get_argument(&ctx, 2);
        let po = blk.deref(&ctx).get_argument(&ctx, 3);

        let la = LoadOp::new(&mut ctx, pa, v4f32).get_operation();
        let lb = LoadOp::new(&mut ctx, pb, v4f32).get_operation();
        let lc = LoadOp::new(&mut ctx, pc, v4f32).get_operation();
        for o in [la, lb, lc] {
            o.insert_at_back(blk, &ctx);
        }
        let va = la.deref(&ctx).get_result(&ctx, 0);
        let vb = lb.deref(&ctx).get_result(&ctx, 0);
        let vc = lc.deref(&ctx).get_result(&ctx, 0);
        let cty = FuncType::get(&ctx, v4f32, vec![v4f32, v4f32, v4f32], false);
        let call = CallIntrinsicOp::new(
            &mut ctx,
            StringAttr::new(intr_name.to_string()),
            cty,
            vec![va, vb, vc],
        )
        .get_operation();
        call.insert_at_back(blk, &ctx);
        let call_v = call.deref(&ctx).get_result(&ctx, 0);
        let st = StoreOp::new(&mut ctx, call_v, po).get_operation();
        st.insert_at_back(blk, &ctx);
        let ret = ReturnOp::new(&mut ctx, None).get_operation();
        ret.insert_at_back(blk, &ctx);

        let mut fb = settings::builder();
        fb.set("is_pic", "true").unwrap();
        fb.set("opt_level", "speed_and_size").unwrap();
        let flags = settings::Flags::new(fb);
        let triple: target_lexicon::Triple = "x86_64-unknown-linux-gnu".parse().unwrap();
        let mut ib = cranelift_codegen::isa::lookup(triple).unwrap();
        if enable_fma {
            ib.enable("has_avx").unwrap();
            ib.enable("has_fma").unwrap();
        }
        let isa = ib.finish(flags).unwrap();

        let mut state = scan::scan(&mut ctx, m.get_operation());
        state.target = pliron_clif_opt::target::of_isa(&*isa);
        let bytes = lower::lower_to_object(
            false,
            false,
            lower::CtxSlot::Ref(&ctx),
            &mut state,
            isa,
            "k",
            &lower::NoHost,
        );
        let obj = object::File::parse(&*bytes).unwrap();
        let mut reloc_syms = Vec::new();
        for sec in obj.sections() {
            if sec.name() == Ok(".text") || sec.name().is_ok_and(|n| n.starts_with(".text.")) {
                for (_, rel) in sec.relocations() {
                    if let object::RelocationTarget::Symbol(idx) = rel.target()
                        && let Ok(sym) = obj.symbol_by_index(idx)
                        && let Ok(name) = sym.name()
                    {
                        reloc_syms.push(name.to_string());
                    }
                }
            }
        }
        reloc_syms
    };

    // No-FMA SSE2: `llvm.fmuladd` splits to mulps+addps (zero fmaf calls).
    let sse2_fmuladd = compile_intr("llvm.fmuladd.v4f32", false);
    assert!(
        !sse2_fmuladd.iter().any(|s| s.contains("fmaf")),
        "llvm.fmuladd on SSE2 should not call fmaf, got relocs: {sse2_fmuladd:?}"
    );
    // No-FMA SSE2: strict `llvm.fma` MUST keep fmaf libcall (single rounding).
    let sse2_fma = compile_intr("llvm.fma.v4f32", false);
    assert!(
        sse2_fma.iter().any(|s| s.contains("fmaf")),
        "strict llvm.fma on SSE2 must still call fmaf, got relocs: {sse2_fma:?}"
    );
    // Haswell (with FMA): `llvm.fmuladd` keeps hardware FMA (zero libcalls).
    let haswell_fmuladd = compile_intr("llvm.fmuladd.v4f32", true);
    assert!(
        !haswell_fmuladd.iter().any(|s| s.contains("fmaf")),
        "llvm.fmuladd on Haswell should use hardware FMA, got relocs: {haswell_fmuladd:?}"
    );
}
