//! Bidirectional test for `lower::lower_to_jit_object`:
//! - `lower_to_object(false, ...)` (native non-JIT path) keeps emitting unwind
//!   tables (`__eh_frame` / `.eh_frame` / `.pdata`).
//! - `lower_to_jit_object(...)` (explicit JIT-only non-unwinding module) omits
//!   unwind sections and their relocations completely.

use object::{Object, ObjectSection};
use pliron::builtin::op_interfaces::SingleBlockRegionInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::builtin::types::{FP32Type, IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::r#type::TypeHandle;
use pliron_clif_lower::{lower, scan};
use pliron_llvm::op_interfaces::BinArithOp;
use pliron_llvm::ops::{FAddOp, FuncOp, LoadOp, ReturnOp, StoreOp};
use pliron_llvm::types::{FuncType, PointerType};

fn build_tiny_kernel() -> (Context, pliron_ir_opt::state::State) {
    let mut ctx = Context::new();
    let ptr: TypeHandle = PointerType::get(&ctx, 0).into();
    let f32t: TypeHandle = FP32Type::get(&ctx).into();
    let _i32t: TypeHandle = IntegerType::get(&ctx, 32, Signedness::Signless).into();
    let void_ty: TypeHandle = pliron_llvm::types::VoidType::get(&ctx).into();

    let m = ModuleOp::new(&mut ctx, Identifier::try_from("jit_mod").unwrap());
    let fty = FuncType::get(&ctx, void_ty, vec![ptr, ptr], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("k_tiny").unwrap(), fty);
    f.get_operation().insert_at_back(m.get_body(&ctx, 0), &ctx);
    let blk = f.get_or_create_entry_block(&mut ctx);
    let p0 = blk.deref(&ctx).get_argument(&ctx, 0);
    let p1 = blk.deref(&ctx).get_argument(&ctx, 1);

    let ld = LoadOp::new(&mut ctx, p0, f32t).get_operation();
    ld.insert_at_back(blk, &ctx);
    let a = ld.deref(&ctx).get_result(&ctx, 0);
    let add = FAddOp::new(&mut ctx, a, a).get_operation();
    add.insert_at_back(blk, &ctx);
    let y = add.deref(&ctx).get_result(&ctx, 0);
    let st = StoreOp::new(&mut ctx, y, p1).get_operation();
    st.insert_at_back(blk, &ctx);
    let ret = ReturnOp::new(&mut ctx, None).get_operation();
    ret.insert_at_back(blk, &ctx);

    let st = scan::scan(&mut ctx, m.get_operation());
    (ctx, st)
}

fn is_eh_section(name: &str) -> bool {
    matches!(name, "__eh_frame" | ".eh_frame" | ".pdata" | ".xdata")
}

#[test]
fn jit_object_omits_eh_frame_while_native_object_keeps_it() {
    use cranelift_codegen::settings::{self, Configurable};
    let mut fb = settings::builder();
    fb.set("is_pic", "true").unwrap();
    fb.set("opt_level", "speed_and_size").unwrap();
    let flags = settings::Flags::new(fb);
    let isa = cranelift_native::builder().unwrap().finish(flags).unwrap();

    // Native non-JIT path (`unwind = false`, `emit_eh = true`): still has EH section.
    let (ctx_nat, mut st_nat) = build_tiny_kernel();
    st_nat.target = pliron_clif_opt::target::of_isa(&*isa);
    let nat_bytes = lower::lower_to_object(
        false,
        false,
        lower::CtxSlot::Ref(&ctx_nat),
        &mut st_nat,
        isa.clone(),
        "k_tiny",
        &lower::NoHost,
    );
    let nat_obj = object::File::parse(&*nat_bytes).unwrap();
    let nat_eh: Vec<String> = nat_obj
        .sections()
        .filter_map(|s| s.name().ok().map(String::from))
        .filter(|n| is_eh_section(n))
        .collect();
    assert!(
        !nat_eh.is_empty(),
        "native lower_to_object(false, ...) must keep unwind section"
    );

    // Explicit JIT-only path (`emit_eh = false`): no EH section, no relocs.
    let (ctx_jit, mut st_jit) = build_tiny_kernel();
    st_jit.target = pliron_clif_opt::target::of_isa(&*isa);
    let jit_bytes = lower::lower_to_jit_object(
        false,
        lower::CtxSlot::Ref(&ctx_jit),
        &mut st_jit,
        isa,
        "k_tiny",
        &lower::NoHost,
    );
    let jit_obj = object::File::parse(&*jit_bytes).unwrap();
    let jit_eh: Vec<String> = jit_obj
        .sections()
        .filter_map(|s| s.name().ok().map(String::from))
        .filter(|n| is_eh_section(n))
        .collect();
    assert!(
        jit_eh.is_empty(),
        "lower_to_jit_object must omit unwind sections, found {jit_eh:?}"
    );
    let jit_relocs: usize = jit_obj.sections().map(|s| s.relocations().count()).sum();
    assert_eq!(jit_relocs, 0, "tiny JIT object should have 0 relocations");
    assert!(
        jit_bytes.len() < nat_bytes.len(),
        "JIT object ({}) should be smaller than native object ({})",
        jit_bytes.len(),
        nat_bytes.len()
    );
}
