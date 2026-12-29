//! Regression test for `PLIRON_VSELECT_ZEXT_PEEL=1`: peel
//! `select(icmp ne/eq (zext <N x i1> (fcmp ...) to <N x i8>), zero, x, y)`
//! so `vselect_fuse` emits `pliron.vcmp.*.f` + `pliron.vbitselect` instead of
//! scalarizing all 16 lanes (CubeCL `relu` / `add+relu`).
//!
//! `pliron_cfg` parses env vars once per process, so this lives in its own
//! test binary and checks both `=1` and `=0`.

use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::linked_list::ContainsLinkedList;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::scalarize;
use pliron_llvm::attributes::{FCmpPredicateAttr, ICmpPredicateAttr};
use pliron_llvm::op_interfaces::CastOpInterface;
use pliron_llvm::ops::{
    CallIntrinsicOp, FCmpOp, FuncOp, ICmpOp, ReturnOp, SelectOp, ZExtOp, ZeroOp,
};
use pliron_llvm::types::{FuncType, VectorType, VectorTypeKind};

fn run_case(pred: ICmpPredicateAttr) -> (usize, usize, usize) {
    let mut ctx = Context::new();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let i1t: TypeHandle = IntegerType::get(&ctx, 1, Signedness::Signless).into();
    let i8t: TypeHandle = IntegerType::get(&ctx, 8, Signedness::Signless).into();
    let vf32: TypeHandle = VectorType::get(&ctx, f32t, 4, VectorTypeKind::Fixed).into();
    let vi1: TypeHandle = VectorType::get(&ctx, i1t, 4, VectorTypeKind::Fixed).into();
    let vi8: TypeHandle = VectorType::get(&ctx, i8t, 4, VectorTypeKind::Fixed).into();

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("zext_peel").unwrap());
    let fty = FuncType::get(&ctx, vf32, vec![vf32], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k_relu").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let x = blk.deref(&ctx).get_argument(&ctx, 0);

    let fz = ZeroOp::new(&mut ctx, vf32).get_operation();
    fz.insert_at_back(blk, &ctx);
    let fzv = fz.deref(&ctx).get_result(&ctx, 0);

    let fcmp = FCmpOp::new(&mut ctx, FCmpPredicateAttr::OLE, x, fzv).get_operation();
    fcmp.insert_at_back(blk, &ctx);
    let cv = fcmp.deref(&ctx).get_result(&ctx, 0);

    let zext = ZExtOp::new(&mut ctx, cv, vi8).get_operation();
    zext.insert_at_back(blk, &ctx);
    let zv = zext.deref(&ctx).get_result(&ctx, 0);

    let iz = ZeroOp::new(&mut ctx, vi8).get_operation();
    iz.insert_at_back(blk, &ctx);
    let izv = iz.deref(&ctx).get_result(&ctx, 0);

    let is_ne = pred == ICmpPredicateAttr::NE;
    let icmp = ICmpOp::new(&mut ctx, pred, zv, izv).get_operation();
    icmp.insert_at_back(blk, &ctx);
    let mv = icmp.deref(&ctx).get_result(&ctx, 0);

    let sel = if is_ne {
        SelectOp::new(&mut ctx, mv, fzv, x).get_operation()
    } else {
        SelectOp::new(&mut ctx, mv, x, fzv).get_operation()
    };
    sel.insert_at_back(blk, &ctx);
    let sv = sel.deref(&ctx).get_result(&ctx, 0);

    let ret = ReturnOp::new(&mut ctx, Some(sv)).get_operation();
    ret.insert_at_back(blk, &ctx);

    let _ = vi1;
    scalarize::vselect_fuse(&mut ctx, f.get_operation());

    let mut vcmp = 0usize;
    let mut vbsel = 0usize;
    let mut zexts = 0usize;
    for op in blk.deref(&ctx).iter(&ctx) {
        if let Some(c) = Operation::get_op::<CallIntrinsicOp>(op, &ctx) {
            let n = String::from(c.get_attr_llvm_intrinsic_name(&ctx).unwrap().clone());
            if n == "pliron.vcmp.le.f" {
                vcmp += 1;
            } else if n == "pliron.vbitselect" {
                vbsel += 1;
                if !is_ne {
                    let o = op.deref(&ctx);
                    assert_eq!(o.get_operand(&ctx, 1), fzv, "EQ must swap arms");
                    assert_eq!(o.get_operand(&ctx, 2), x, "EQ must swap arms");
                } else {
                    let o = op.deref(&ctx);
                    assert_eq!(o.get_operand(&ctx, 1), fzv);
                    assert_eq!(o.get_operand(&ctx, 2), x);
                }
            }
        }
        if Operation::get_op::<ZExtOp>(op, &ctx).is_some() {
            zexts += 1;
        }
    }
    (vcmp, vbsel, zexts)
}

#[test]
fn vselect_zext_peel_ne_and_eq() {
    if std::env::var_os("PLIRON_VSELECT").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT", "1") };
    }
    if std::env::var_os("PLIRON_VSELECT_ZEXT_PEEL").is_none() {
        unsafe { std::env::set_var("PLIRON_VSELECT_ZEXT_PEEL", "1") };
    }
    let want_on = std::env::var("PLIRON_VSELECT_ZEXT_PEEL").as_deref() == Ok("1");
    for pred in [ICmpPredicateAttr::NE, ICmpPredicateAttr::EQ] {
        let (vcmp, vbsel, zexts) = run_case(pred.clone());
        if want_on {
            assert_eq!((vcmp, vbsel, zexts), (1, 1, 0), "pred={pred:?}");
        } else {
            assert_eq!((vcmp, vbsel, zexts), (0, 0, 1), "pred={pred:?}");
        }
    }
}
