//! IR-level tests (no rustc, no codegen) for two pliron-IR rewrites in
//! `scalarize`: `vselect_fuse` (PLIRON_VSELECT, default on) and the
//! `fpext(fptrunc(x))` fold of promoted f16 lane ops (PLIRON_F16SPLAT).

use std::sync::Once;
use std::sync::atomic::Ordering::Relaxed;

use pliron::basic_block::BasicBlock;
use pliron::builtin::attributes::IntegerAttr;
use pliron::builtin::types::{FP16Type, FP32Type, FP64Type, IntegerType, Signedness};
use pliron::context::{Context, Ptr};
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::TypeHandle;
use pliron::utils::apint::APInt;
use pliron::value::Value;
use pliron_clif_lower::{scalarize, types};
use pliron_llvm::attributes::{FCmpPredicateAttr, ICmpPredicateAttr};
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::*;
use pliron_llvm::types::{FuncType, VectorType, VectorTypeKind};

fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Before anything reads the one-shot config.
        if std::env::var_os("PLIRON_F16SPLAT").is_none() {
            unsafe { std::env::set_var("PLIRON_F16SPLAT", "1") };
        }
        if std::env::var_os("PLIRON_VSPLAT").is_none() {
            unsafe { std::env::set_var("PLIRON_VSPLAT", "1") };
        }
        types::WIDE_SIMD.store(true, Relaxed);
        types::NATIVE_F16.store(true, Relaxed);
    });
}

fn vec(ctx: &mut Context, e: TypeHandle, n: u32) -> TypeHandle {
    VectorType::get(ctx, e, n, VectorTypeKind::Fixed).into()
}

struct F {
    ctx: Context,
    func: Ptr<Operation>,
    blk: Ptr<BasicBlock>,
}

impl F {
    fn new(args: impl FnOnce(&mut Context) -> (Vec<TypeHandle>, TypeHandle)) -> Self {
        init();
        let mut ctx = Context::new();
        let (a, r) = args(&mut ctx);
        let ty = FuncType::get(&ctx, r, a, false);
        let f = FuncOp::new(&mut ctx, Identifier::try_from("t").unwrap(), ty);
        let blk = f.get_or_create_entry_block(&mut ctx);
        F { func: f.get_operation(), ctx, blk }
    }
    fn arg(&self, i: usize) -> Value {
        self.blk.deref(&self.ctx).get_argument(&self.ctx, i)
    }
    fn push(&mut self, op: Ptr<Operation>) -> Value {
        op.insert_at_back(self.blk, &self.ctx);
        op.deref(&self.ctx).get_result(&self.ctx, 0)
    }
    fn idx(&mut self, i: u64) -> Value {
        let t = IntegerType::get(&mut self.ctx, 32, Signedness::Signless);
        let a = IntegerAttr::new(t, APInt::from_u64(i, 32.try_into().unwrap()));
        let c = ConstantOp::new(&mut self.ctx, Box::new(a)).get_operation();
        self.push(c)
    }
    fn ret(&mut self, v: Value) {
        let r = ReturnOp::new(&mut self.ctx, Some(v)).get_operation();
        r.insert_at_back(self.blk, &self.ctx);
    }
    fn ops(&self) -> Vec<Ptr<Operation>> {
        self.blk.deref(&self.ctx).iter(&self.ctx).collect()
    }
    fn count<T: Op>(&self) -> usize {
        self.ops().into_iter().filter(|&o| Operation::get_op::<T>(o, &self.ctx).is_some()).count()
    }
    fn intrinsics(&self) -> Vec<String> {
        self.ops()
            .into_iter()
            .filter_map(|o| Operation::get_op::<CallIntrinsicOp>(o, &self.ctx))
            .map(|c| String::from(c.get_attr_llvm_intrinsic_name(&self.ctx).unwrap().clone()))
            .collect()
    }
}

/// `select(fcmp pred a, b), x, y` on `n` lanes of `e`; returns the function
/// and the compare's value so a test can add a second user.
fn select_fn(
    e: impl FnOnce(&mut Context) -> TypeHandle,
    n: u32,
    pred: Option<FCmpPredicateAttr>,
    ipred: Option<ICmpPredicateAttr>,
    other_user: bool,
) -> F {
    let mut f = F::new(|ctx| {
        let et = e(ctx);
        let v = vec(ctx, et, n);
        (vec![v, v, v, v], v)
    });
    let (a, b, x, y) = (f.arg(0), f.arg(1), f.arg(2), f.arg(3));
    let c = if let Some(p) = pred {
        let o = FCmpOp::new(&mut f.ctx, p, a, b).get_operation();
        f.push(o)
    } else {
        let o = ICmpOp::new(&mut f.ctx, ipred.unwrap(), a, b).get_operation();
        f.push(o)
    };
    let s = SelectOp::new(&mut f.ctx, c, x, y).get_operation();
    let r = f.push(s);
    if other_user {
        // A second user of the mask keeps the compare alive.
        let z = FreezeOp::new(&mut f.ctx, c).get_operation();
        f.push(z);
    }
    f.ret(r);
    f
}

fn f32t(ctx: &mut Context) -> TypeHandle {
    FP32Type::get(ctx).into()
}

#[test]
fn vselect_fuses_f32x4_ordered_compares_and_erases_the_compare() {
    use FCmpPredicateAttr as P;
    for p in [P::OEQ, P::UNE, P::OLT, P::OLE, P::OGT, P::OGE] {
        let mut f = select_fn(f32t, 4, Some(p.clone()), None, false);
        scalarize::vselect_fuse(&mut f.ctx, f.func);
        assert_eq!(f.count::<SelectOp>(), 0, "{p:?}: select not fused");
        assert_eq!(f.count::<FCmpOp>(), 0, "{p:?}: dead compare not erased");
        let i = f.intrinsics();
        assert_eq!(i.len(), 2, "{i:?}");
        assert!(i[0].starts_with("pliron.vcmp.") && i[0].ends_with(".f"), "{i:?}");
        assert_eq!(i[1], "pliron.vbitselect");
    }
}

#[test]
fn vselect_fuses_i32x4_all_int_predicates() {
    use ICmpPredicateAttr as P;
    for p in [P::EQ, P::NE, P::SLT, P::SLE, P::SGT, P::SGE, P::ULT, P::ULE, P::UGT, P::UGE] {
        let mut f = select_fn(
            |ctx| IntegerType::get(ctx, 32, Signedness::Signless).into(),
            4,
            None,
            Some(p.clone()),
            false,
        );
        scalarize::vselect_fuse(&mut f.ctx, f.func);
        assert_eq!(f.count::<SelectOp>(), 0, "{p:?}");
        assert_eq!(f.count::<ICmpOp>(), 0, "{p:?}");
        assert_eq!(f.intrinsics().len(), 2, "{p:?}");
    }
}

#[test]
fn vselect_keeps_compare_with_another_user() {
    let mut f = select_fn(f32t, 4, Some(FCmpPredicateAttr::OGT), None, true);
    scalarize::vselect_fuse(&mut f.ctx, f.func);
    assert_eq!(f.count::<SelectOp>(), 0);
    assert_eq!(f.count::<FCmpOp>(), 1, "compare with a second user must stay");
}

#[test]
fn vselect_leaves_unfusable_selects_alone() {
    use FCmpPredicateAttr as P;
    // Predicates whose NaN behavior differs from the vector compares.
    for p in [P::ORD, P::UNO, P::UGT, P::UGE, P::ULT, P::ULE, P::UEQ, P::ONE] {
        let mut f = select_fn(f32t, 4, Some(p.clone()), None, false);
        scalarize::vselect_fuse(&mut f.ctx, f.func);
        assert_eq!(f.count::<SelectOp>(), 1, "{p:?} must not fuse");
        assert!(f.intrinsics().is_empty());
    }
    // 64-bit lanes and 64-bit vectors (no native 128-bit leaf pair / no ISLE).
    let mut f = select_fn(|c| FP64Type::get(c).into(), 2, Some(P::OGT), None, false);
    scalarize::vselect_fuse(&mut f.ctx, f.func);
    assert_eq!(f.count::<SelectOp>(), 1, "f64x2 must not fuse");
    let mut f = select_fn(f32t, 2, Some(P::OGT), None, false);
    scalarize::vselect_fuse(&mut f.ctx, f.func);
    assert_eq!(f.count::<SelectOp>(), 1, "f32x2 must not fuse");
}

/// CubeCL's f16 line broadcast: `insertelement(zero, h, 0)` then a splat
/// `shufflevector`. `promote` wraps each in fpext/fptrunc; the second fpext
/// of the first fptrunc must fold away (every lane is an exact f16).
#[test]
fn f16_splat_folds_ext_of_trunc() {
    let mut f = F::new(|ctx| {
        let h: TypeHandle = FP16Type::get(ctx).into();
        let v = vec(ctx, h, 8);
        (vec![h], v)
    });
    let h = f.arg(0);
    let v8 = {
        let h16: TypeHandle = FP16Type::get(&mut f.ctx).into();
        vec(&mut f.ctx, h16, 8)
    };
    let z = ZeroOp::new(&mut f.ctx, v8).get_operation();
    let z = f.push(z);
    let i0 = f.idx(0);
    let ins = InsertElementOp::new(&mut f.ctx, z, h, i0).get_operation();
    let ins = f.push(ins);
    let sh = ShuffleVectorOp::new(&mut f.ctx, ins, ins, vec![0; 8]).get_operation();
    let sh = f.push(sh);
    f.ret(sh);
    scalarize::promote(&mut f.ctx, f.func);
    // insert: ext(z), (scalar h is widened by the lowerer, not here); shuffle:
    // its operand is the insert's trunc. Folded => no ext of that trunc.
    let ext_of_trunc = f
        .ops()
        .into_iter()
        .filter(|&o| Operation::get_op::<FPExtOp>(o, &f.ctx).is_some())
        .filter(|&o| {
            let src = o.deref(&f.ctx).get_operand(&f.ctx, 0);
            src.defining_op()
                .is_some_and(|d| Operation::get_op::<FPTruncOp>(d, &f.ctx).is_some())
        })
        .count();
    assert_eq!(ext_of_trunc, 0, "fpext(fptrunc(exact)) not folded");
    assert_eq!(f.count::<ShuffleVectorOp>(), 1);
}

/// A one-lane broadcast of f32 lanes into 128-bit leaves is a `pliron.vsplat`
/// (one `dup` per leaf), not an insertelement chain. Goes through the full
/// `scalarize::run`.
#[test]
fn f32_splat_shuffle_becomes_vsplat() {
    let mut f = F::new(|ctx| {
        let e: TypeHandle = FP32Type::get(ctx).into();
        let v = vec(ctx, e, 8);
        (vec![v], v)
    });
    let a = f.arg(0);
    let sh = ShuffleVectorOp::new(&mut f.ctx, a, a, vec![0; 8]).get_operation();
    let sh = f.push(sh);
    f.ret(sh);
    scalarize::run(&mut f.ctx, f.func);
    assert!(f.intrinsics().iter().any(|n| n == "pliron.vsplat"), "{:?}", f.intrinsics());
    assert_eq!(f.count::<InsertElementOp>(), 0, "lane inserts left");
    assert_eq!(f.count::<ShuffleVectorOp>(), 0);
}

/// `PLIRON_VSPLAT=1`: `<8 x half>` scalar broadcast (`insertelement(zero, h, 0)`
/// + splat `shufflevector`) becomes `pliron.vsplat(h)` directly, with zero
/// `fpext`/`fptrunc`/`insertelement`/`extractelement` ops.
#[test]
fn vsplat_f16_direct_without_f32_promote() {
    let mut f = F::new(|ctx| {
        let h: TypeHandle = FP16Type::get(ctx).into();
        let v = vec(ctx, h, 8);
        (vec![h], v)
    });
    let h = f.arg(0);
    let v8 = {
        let h16: TypeHandle = FP16Type::get(&mut f.ctx).into();
        vec(&mut f.ctx, h16, 8)
    };
    let z = ZeroOp::new(&mut f.ctx, v8).get_operation();
    let z = f.push(z);
    let i0 = f.idx(0);
    let ins = InsertElementOp::new(&mut f.ctx, z, h, i0).get_operation();
    let ins = f.push(ins);
    let sh = ShuffleVectorOp::new(&mut f.ctx, ins, ins, vec![0; 8]).get_operation();
    let sh = f.push(sh);
    f.ret(sh);
    scalarize::run(&mut f.ctx, f.func);
    assert_eq!(f.intrinsics(), vec!["pliron.vsplat"]);
    assert_eq!(f.count::<FPExtOp>(), 0, "f16 splat should not widen to f32");
    assert_eq!(f.count::<FPTruncOp>(), 0, "f16 splat should not narrow from f32");
    assert_eq!(f.count::<InsertElementOp>(), 0, "dead insertelement should be erased");
    assert_eq!(f.count::<ExtractElementOp>(), 0, "should trace scalar directly");
}

/// `PLIRON_VSPLAT=1`: `trunc(<16 x i64> splat(x))` -> `vsplat(trunc(x))`
/// (CubeCL max-pool index broadcast: 1 `dup.4s` instead of 13 `mov.d`/`mov.s`).
#[test]
fn vsplat_commutes_trunc_i64_to_i32() {
    let mut f = F::new(|ctx| {
        let i64t: TypeHandle = IntegerType::get(ctx, 64, Signedness::Signless).into();
        let i32t: TypeHandle = IntegerType::get(ctx, 32, Signedness::Signless).into();
        (vec![i64t], vec(ctx, i32t, 16))
    });
    let x = f.arg(0);
    let v64 = {
        let t: TypeHandle = IntegerType::get(&mut f.ctx, 64, Signedness::Signless).into();
        vec(&mut f.ctx, t, 16)
    };
    let v32 = {
        let t: TypeHandle = IntegerType::get(&mut f.ctx, 32, Signedness::Signless).into();
        vec(&mut f.ctx, t, 16)
    };
    let p = PoisonOp::new(&mut f.ctx, v64).get_operation();
    let p = f.push(p);
    let i0 = f.idx(0);
    let ins = InsertElementOp::new(&mut f.ctx, p, x, i0).get_operation();
    let ins = f.push(ins);
    let sh = ShuffleVectorOp::new(&mut f.ctx, ins, ins, vec![0; 16]).get_operation();
    let sh = f.push(sh);
    let tr = TruncOp::new(&mut f.ctx, sh, v32).get_operation();
    let tr = f.push(tr);
    f.ret(tr);
    scalarize::run(&mut f.ctx, f.func);
    assert_eq!(f.intrinsics(), vec!["pliron.vsplat"]);
    assert_eq!(f.count::<TruncOp>(), 1, "should be one scalar trunc before vsplat");
    assert_eq!(f.count::<InsertElementOp>(), 0);
    assert_eq!(f.count::<ExtractElementOp>(), 0);
}

/// `PLIRON_VSPLAT=1`: `uitofp(<32 x i32> splat(n))` -> `vsplat(uitofp(n))`
/// (CubeCL avg-pool backward count broadcast: `ucvtf; dup.4s` instead of 20 insns).
#[test]
fn vsplat_commutes_uitofp_i32_to_f32() {
    let mut f = F::new(|ctx| {
        let i32t: TypeHandle = IntegerType::get(ctx, 32, Signedness::Signless).into();
        let f32t: TypeHandle = FP32Type::get(ctx).into();
        (vec![i32t], vec(ctx, f32t, 32))
    });
    let n = f.arg(0);
    let vi = {
        let t: TypeHandle = IntegerType::get(&mut f.ctx, 32, Signedness::Signless).into();
        vec(&mut f.ctx, t, 32)
    };
    let vf = {
        let t: TypeHandle = FP32Type::get(&mut f.ctx).into();
        vec(&mut f.ctx, t, 32)
    };
    let p = PoisonOp::new(&mut f.ctx, vi).get_operation();
    let p = f.push(p);
    let i0 = f.idx(0);
    let ins = InsertElementOp::new(&mut f.ctx, p, n, i0).get_operation();
    let ins = f.push(ins);
    let sh = ShuffleVectorOp::new(&mut f.ctx, ins, ins, vec![0; 32]).get_operation();
    let sh = f.push(sh);
    let cvt = UIToFPOp::new(&mut f.ctx, sh, vf).get_operation();
    let cvt = f.push(cvt);
    f.ret(cvt);
    scalarize::run(&mut f.ctx, f.func);
    assert_eq!(f.intrinsics(), vec!["pliron.vsplat"]);
    assert_eq!(f.count::<UIToFPOp>(), 1, "should be one scalar uitofp before vsplat");
    assert_eq!(f.count::<InsertElementOp>(), 0);
    assert_eq!(f.count::<ExtractElementOp>(), 0);
}

/// `PLIRON_VSPLAT=1`: CubeCL's f16-evaluation widened splat pattern
/// `fptrunc(shufflevector(fpext(insertelement(zero, h, 0)), <0..0>))` collapses
/// directly to `pliron.vsplat(h)` with zero `fpext`/`fptrunc`/`insert`/`extract`.
#[test]
fn vsplat_f16_through_fpext_fptrunc() {
    let mut f = F::new(|ctx| {
        let h: TypeHandle = FP16Type::get(ctx).into();
        (vec![h], vec(ctx, h, 8))
    });
    let h = f.arg(0);
    let vh = {
        let t: TypeHandle = FP16Type::get(&mut f.ctx).into();
        vec(&mut f.ctx, t, 8)
    };
    let vf = {
        let t: TypeHandle = FP32Type::get(&mut f.ctx).into();
        vec(&mut f.ctx, t, 8)
    };
    let z = ZeroOp::new(&mut f.ctx, vh).get_operation();
    let z = f.push(z);
    let i0 = f.idx(0);
    let ins = InsertElementOp::new(&mut f.ctx, z, h, i0).get_operation();
    let ins = f.push(ins);
    let ext = FPExtOp::new(&mut f.ctx, ins, vf).get_operation();
    let ext = f.push(ext);
    let sh = ShuffleVectorOp::new(&mut f.ctx, ext, ext, vec![0; 8]).get_operation();
    let sh = f.push(sh);
    let tr = FPTruncOp::new(&mut f.ctx, sh, vh).get_operation();
    let tr = f.push(tr);
    f.ret(tr);
    scalarize::run(&mut f.ctx, f.func);
    assert_eq!(f.intrinsics(), vec!["pliron.vsplat"]);
    assert_eq!(f.count::<FPExtOp>(), 0, "fpext should fold away");
    assert_eq!(f.count::<FPTruncOp>(), 0, "fptrunc should fold away");
    assert_eq!(f.count::<InsertElementOp>(), 0);
    assert_eq!(f.count::<ExtractElementOp>(), 0);
}

/// Regression for cubecl-cpu `bf16_conversion::half_precision_exhaustive`:
/// both `f16` and `bf16` lower to Cranelift `clt::F16`, so `lower.rs`'s
/// `fdemote(fpromote(h)) -> h` peephole under `PLIRON_VSPLAT=1` must NOT fold
/// `f16 -> f32 -> bf16` into the identity.
#[test]
fn vsplat_f16_to_bf16_does_not_fold_identity() {
    init();
    use object::{Object, ObjectSection, ObjectSymbol};
    use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron::builtin::types::BF16Type;
    let mut ctx = Context::new();
    let f16t: TypeHandle = FP16Type::get(&mut ctx).into();
    let f32t: TypeHandle = FP32Type::get(&mut ctx).into();
    let bf16t: TypeHandle = BF16Type::get(&mut ctx).into();
    let fty = FuncType::get(&mut ctx, bf16t, vec![f16t], false);
    let func = FuncOp::new(&mut ctx, Identifier::try_from("f16_to_bf16").unwrap(), fty);
    let entry = func.get_or_create_entry_block(&mut ctx);
    let h = entry.deref(&ctx).get_argument(&ctx, 0);
    let ext = FPExtOp::new(&mut ctx, h, f32t).get_operation();
    ext.insert_at_back(entry, &mut ctx);
    let ext_v = ext.deref(&ctx).get_result(&ctx, 0);
    let tr = FPTruncOp::new(&mut ctx, ext_v, bf16t).get_operation();
    tr.insert_at_back(entry, &mut ctx);
    let tr_v = tr.deref(&ctx).get_result(&ctx, 0);
    let r = ReturnOp::new(&mut ctx, Some(tr_v)).get_operation();
    r.insert_at_back(entry, &mut ctx);
    let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
    func.get_operation().insert_at_back(m.get_body(&ctx, 0), &mut ctx);
    let mut st = pliron_clif_lower::scan::scan(&mut ctx, m.get_operation());
    let mut fb = cranelift_codegen::settings::builder();
    cranelift_codegen::settings::Configurable::set(&mut fb, "opt_level", "speed").unwrap();
    let isa = cranelift_native::builder()
        .unwrap()
        .finish(cranelift_codegen::settings::Flags::new(fb))
        .unwrap();
    let obj = pliron_clif_lower::lower::lower_to_object(
        false,
        false,
        pliron_clif_lower::lower::CtxSlot::Ref(&ctx),
        &mut st,
        isa,
        "f16_to_bf16",
        &pliron_clif_lower::lower::NoHost,
    );
    let parsed = object::File::parse(&*obj).expect("parse object");
    let sym = parsed
        .symbols()
        .find(|s| s.name().is_ok_and(|n| n.ends_with("f16_to_bf16")))
        .expect("f16_to_bf16 symbol");
    let sec = parsed.section_by_index(sym.section_index().unwrap()).unwrap();
    let text = sec.data().unwrap();
    assert!(
        text.len() >= 16,
        "f16 -> f32 -> bf16 must emit real conversion code (not fold to 4-byte ret), got {} bytes",
        text.len()
    );
}

/// Regression for cubecl-cpu `test_ldexp` (upstream CubeCL `feat(ir): add ldexp`):
/// `llvm.ldexp.{f32,f64,f16}.i32` must lower to libm `ldexpf`/`ldexp` calls
/// instead of panicking with "unsupported intrinsic llvm.ldexp".
#[test]
fn ldexp_lowers_f32_f64_f16() {
    init();
    use object::{Object, ObjectSymbol};
    use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
    use pliron::builtin::ops::ModuleOp;
    use pliron_llvm::ops::CallIntrinsicOp;

    for (fname, intr, expect_sym, mk_ft) in [
        (
            "ldexp_f32",
            "llvm.ldexp.f32.i32",
            "ldexpf",
            (|c: &mut Context| TypeHandle::from(FP32Type::get(c))) as fn(&mut Context) -> TypeHandle,
        ),
        (
            "ldexp_f64",
            "llvm.ldexp.f64.i32",
            "ldexp",
            (|c: &mut Context| TypeHandle::from(FP64Type::get(c))) as fn(&mut Context) -> TypeHandle,
        ),
        (
            "ldexp_f16",
            "llvm.ldexp.f16.i32",
            "ldexpf",
            (|c: &mut Context| TypeHandle::from(FP16Type::get(c))) as fn(&mut Context) -> TypeHandle,
        ),
    ] {
        let mut ctx = Context::new();
        let ft = mk_ft(&mut ctx);
        let i32t: TypeHandle = IntegerType::get(&mut ctx, 32, Signedness::Signless).into();
        let fty = FuncType::get(&mut ctx, ft, vec![ft, i32t], false);
        let func = FuncOp::new(&mut ctx, Identifier::try_from(fname).unwrap(), fty);
        let entry = func.get_or_create_entry_block(&mut ctx);
        let x = entry.deref(&ctx).get_argument(&ctx, 0);
        let e = entry.deref(&ctx).get_argument(&ctx, 1);
        let call = CallIntrinsicOp::new(&mut ctx, intr.into(), fty, vec![x, e]).get_operation();
        call.insert_at_back(entry, &mut ctx);
        let res = call.deref(&ctx).get_result(&ctx, 0);
        let r = ReturnOp::new(&mut ctx, Some(res)).get_operation();
        r.insert_at_back(entry, &mut ctx);
        let m = ModuleOp::new(&mut ctx, Identifier::try_from("m").unwrap());
        func.get_operation().insert_at_back(m.get_body(&ctx, 0), &mut ctx);
        let mut st = pliron_clif_lower::scan::scan(&mut ctx, m.get_operation());
        let mut fb = cranelift_codegen::settings::builder();
        cranelift_codegen::settings::Configurable::set(&mut fb, "opt_level", "speed").unwrap();
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(cranelift_codegen::settings::Flags::new(fb))
            .unwrap();
        let obj = pliron_clif_lower::lower::lower_to_object(
            false,
            false,
            pliron_clif_lower::lower::CtxSlot::Ref(&ctx),
            &mut st,
            isa,
            fname,
            &pliron_clif_lower::lower::NoHost,
        );
        let parsed = object::File::parse(&*obj).expect("parse object");
        assert!(
            parsed.symbols().any(|s| s.name().is_ok_and(|n| n.ends_with(expect_sym))),
            "{intr} should emit reference to {expect_sym}"
        );
    }
}
