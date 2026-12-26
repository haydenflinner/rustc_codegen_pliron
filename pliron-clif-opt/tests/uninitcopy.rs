//! `PLIRON_UNINITCOPY=1`: erases `store(load(uninit_slot), dst)` pairs when
//! the loaded byte range of an `explicit_slot` was never written on any path
//! from function entry, while keeping overlapping ranges and post-call reads.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    AbiParam, ExternalName, ExtFuncData, Function, InstBuilder, MemFlagsData, Signature,
    StackSlotData, StackSlotKind, UserExternalName, UserFuncName, types,
};
use cranelift_codegen::isa::CallConv;

#[test]
fn drops_uninit_i64x2_copy_and_keeps_written_or_escaped() {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let ss = func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 96, 3));
    let b0 = func.dfg.make_block();
    func.layout.append_block(b0);
    let dst = func.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let addr = cur.ins().stack_addr(types::I64, ss, 0);
        let z8 = cur.ins().iconst(types::I8, 0);
        // Only byte 89 is initialized!
        cur.ins().store(flags, z8, addr, 89);
        // Uninit [0, 16), [16, 32) -> MUST BE ERASED.
        let l0 = cur.ins().load(types::I64X2, flags, addr, 0);
        cur.ins().store(flags, l0, dst, 0);
        let l1 = cur.ins().load(types::I64X2, flags, addr, 16);
        cur.ins().store(flags, l1, dst, 16);
        // Overlaps byte 89 -> MUST BE KEPT.
        let l2 = cur.ins().load(types::I64X2, flags, addr, 80);
        cur.ins().store(flags, l2, dst, 80);
        cur.ins().return_(&[]);
    }
    let cfg = ControlFlowGraph::with_function(&func);
    let killed = pliron_clif_opt::uninitcopy::run(&mut func, &cfg);
    assert_eq!(killed, 2, "expected 2 dead uninit copies erased, got {killed}");

    // Negative: call passing `ss` BEFORE copy poisons `ss` -> 0 killed!
    let mut sig2 = Signature::new(CallConv::Fast);
    sig2.params.push(AbiParam::new(types::I64));
    let mut func2 = Function::with_name_signature(UserFuncName::user(0, 0), sig2);
    let mut csig = Signature::new(CallConv::Fast);
    csig.params.push(AbiParam::new(types::I64));
    let csig_ref = func2.import_signature(csig);
    let uref = func2.declare_imported_user_function(UserExternalName::new(0, 1));
    let fref = func2.import_function(ExtFuncData {
        name: ExternalName::user(uref),
        signature: csig_ref,
        colocated: false,
        patchable: false,
    });
    let ss2 = func2.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 96, 3));
    let bb = func2.dfg.make_block();
    func2.layout.append_block(bb);
    let dst2 = func2.dfg.append_block_param(bb, types::I64);
    {
        let mut cur = FuncCursor::new(&mut func2).at_bottom(bb);
        let addr = cur.ins().stack_addr(types::I64, ss2, 0);
        cur.ins().call(fref, &[addr]);
        let l0 = cur.ins().load(types::I64X2, flags, addr, 0);
        cur.ins().store(flags, l0, dst2, 0);
        cur.ins().return_(&[]);
    }
    let cfg2 = ControlFlowGraph::with_function(&func2);
    let killed2 = pliron_clif_opt::uninitcopy::run(&mut func2, &cfg2);
    assert_eq!(killed2, 0, "post-call copy must stay live");
}
