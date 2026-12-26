//! `PLIRON_DSE_PARTIAL=1`: subtracting partial writes from a wider backward
//! read demand kills dead byte stores overwritten on all paths before a wide
//! load (tokio `PollFn::poll` / `chan::Rx::recv` `Option<Poll<RestoreOnPending>>`).

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind,
    UserFuncName, types,
};
use cranelift_codegen::isa::CallConv;

fn build_poll_shape() -> Function {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I8));
    sig.params.push(AbiParam::new(types::I16));
    sig.params.push(AbiParam::new(types::I8));
    sig.returns.push(AbiParam::new(types::I32));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 4, 2));
    let b0 = func.dfg.make_block();
    let b_then = func.dfg.make_block();
    let b_else = func.dfg.make_block();
    let b_join = func.dfg.make_block();
    func.layout.append_block(b0);
    func.layout.append_block(b_then);
    func.layout.append_block(b_else);
    func.layout.append_block(b_join);
    let cond = func.dfg.append_block_param(b0, types::I8);
    let v16 = func.dfg.append_block_param(b0, types::I16);
    let v8 = func.dfg.append_block_param(b0, types::I8);
    let flags = MemFlagsData::new().with_notrap();
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let z8 = cur.ins().iconst(types::I8, 0);
        // Three dead byte stores: both arms overwrite [0, 2) and [2, 3) before b_join loads [0, 4).
        cur.ins().store(flags, z8, addr, 0);
        cur.ins().store(flags, z8, addr, 1);
        cur.ins().store(flags, z8, addr, 2);
        let c = cur.ins().icmp_imm_s(IntCC::Equal, cond, 2);
        cur.ins().brif(c, b_then, &[], b_else, &[]);
    }
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b_then);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let z16 = cur.ins().iconst(types::I16, 0);
        let z8 = cur.ins().iconst(types::I8, 0);
        cur.ins().store(flags, z16, addr, 0);
        cur.ins().store(flags, z8, addr, 2);
        cur.ins().jump(b_join, &[]);
    }
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b_else);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        cur.ins().store(flags, v16, addr, 0);
        cur.ins().store(flags, v8, addr, 2);
        cur.ins().jump(b_join, &[]);
    }
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b_join);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let r = cur.ins().load(types::I32, flags, addr, 0);
        cur.ins().return_(&[r]);
    }
    func
}

#[test]
fn partial_overwrite_kills_dead_byte_stores() {
    let val = std::env::var("PLIRON_DSE_PARTIAL").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("partial_overwrite_kills_dead_byte_stores")
                .env("PLIRON_DSE_PARTIAL", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_DSE_PARTIAL={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");
    let mut func = build_poll_shape();
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let empty_v = rustc_hash::FxHashSet::default();
    let empty_nw = rustc_hash::FxHashMap::default();
    let empty_cf = rustc_hash::FxHashMap::default();
    let empty_nu = rustc_hash::FxHashSet::default();
    let killed = pliron_clif_opt::dse::run(
        &mut func,
        &empty_v,
        &empty_v,
        &empty_nw,
        &empty_cf,
        &empty_nu,
        &mut an,
        "dse",
        "partial_shape",
    );
    if on {
        assert_eq!(killed, 3, "expected all 3 dead byte stores killed, got {killed}");
    } else {
        assert_eq!(killed, 0, "expected baseline 0 killed, got {killed}");
    }
}

#[test]
fn non_iso_slot_killed_when_overwritten_before_alias_read() {
    let val = std::env::var("PLIRON_DSE_PARTIAL").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("non_iso_slot_killed_when_overwritten_before_alias_read")
                .env("PLIRON_DSE_PARTIAL", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_DSE_PARTIAL={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64));
    sig.params.push(AbiParam::new(types::I8));
    sig.returns.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let mut ext_sig = Signature::new(CallConv::Fast);
    ext_sig.params.push(AbiParam::new(types::I64));
    let ext_sig_ref = func.import_signature(ext_sig);
    let uref = func.declare_imported_user_function(cranelift_codegen::ir::UserExternalName::new(0, 1));
    let fref = func.import_function(cranelift_codegen::ir::ExtFuncData {
        name: cranelift_codegen::ir::ExternalName::user(uref),
        signature: ext_sig_ref,
        colocated: false,
        patchable: false,
    });
    let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 4, 2));
    let b0 = func.dfg.make_block();
    func.layout.append_block(b0);
    let ext_ptr = func.dfg.append_block_param(b0, types::I64);
    let cond = func.dfg.append_block_param(b0, types::I8);
    let flags = MemFlagsData::new().with_notrap();
    let _ = cond;
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let z8 = cur.ins().iconst(types::I8, 0);
        let z16 = cur.ins().iconst(types::I16, 0);
        // Dead: overwritten before `load ext_ptr` and `call fref(ss)`.
        cur.ins().store(flags, z8, addr, 0);
        cur.ins().store(flags, z8, addr, 1);
        cur.ins().store(flags, z8, addr, 2);
        // Overwrites [0, 3) before alias read.
        cur.ins().store(flags, z16, addr, 0);
        cur.ins().store(flags, z8, addr, 2);
        let v = cur.ins().load(types::I64, flags, ext_ptr, 0);
        cur.ins().call(fref, &[addr]);
        cur.ins().return_(&[v]);
    }
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let empty_v = rustc_hash::FxHashSet::default();
    let empty_nw = rustc_hash::FxHashMap::default();
    let empty_cf = rustc_hash::FxHashMap::default();
    let empty_nu = rustc_hash::FxHashSet::default();
    let killed = pliron_clif_opt::dse::run(
        &mut func, &empty_v, &empty_v, &empty_nw, &empty_cf, &empty_nu, &mut an, "dse", "cov_alias",
    );
    if on {
        assert_eq!(killed, 3, "expected 3 dead byte stores killed, got {killed}");
    } else {
        assert_eq!(killed, 0, "expected baseline 0 killed, got {killed}");
    }

    // Negative: `load ext_ptr` BETWEEN dead-candidate and overwrite must keep stores live!
    let mut func2 = Function::with_name_signature(UserFuncName::user(0, 0), func.signature.clone());
    let sig_clone = func.dfg.signatures[ext_sig_ref].clone();
    let ext_sig_ref2 = func2.import_signature(sig_clone);
    let uref2 = func2.declare_imported_user_function(cranelift_codegen::ir::UserExternalName::new(0, 1));
    let fref2 = func2.import_function(cranelift_codegen::ir::ExtFuncData {
        name: cranelift_codegen::ir::ExternalName::user(uref2),
        signature: ext_sig_ref2,
        colocated: false,
        patchable: false,
    });
    let ss2 = func2.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 4, 2));
    let bb = func2.dfg.make_block();
    func2.layout.append_block(bb);
    let ep2 = func2.dfg.append_block_param(bb, types::I64);
    let _c2 = func2.dfg.append_block_param(bb, types::I8);
    {
        let mut cur = FuncCursor::new(&mut func2).at_bottom(bb);
        let addr = cur.ins().stack_addr(types::I64, ss2, 0);
        let z8 = cur.ins().iconst(types::I8, 0);
        let z16 = cur.ins().iconst(types::I16, 0);
        cur.ins().store(flags, z8, addr, 0);
        let v = cur.ins().load(types::I64, flags, ep2, 0);
        cur.ins().store(flags, z16, addr, 0);
        cur.ins().call(fref2, &[addr]);
        cur.ins().return_(&[v]);
    }
    let mut an2 = pliron_clif_opt::pipeline::Analysis::default();
    let killed2 = pliron_clif_opt::dse::run(
        &mut func2, &empty_v, &empty_v, &empty_nw, &empty_cf, &empty_nu, &mut an2, "dse", "neg",
    );
    assert_eq!(killed2, 0, "must keep store live across intervening alias read");
}
