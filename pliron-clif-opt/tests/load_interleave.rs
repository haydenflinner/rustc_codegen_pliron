//! `PLIRON_LOAD_INTERLEAVE=1`: intra-block pure-op interleaving across bunched
//! side-effecting loads (e.g., SHA-512's 80 `read_volatile` round constants
//! emitted back-to-back by Cranelift's egraph elaborator before pure math).

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, MemFlagsData, Signature, UserFuncName,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};

/// Build a straight-line block with 24 independent volatile loads bunched at
/// the top followed by a chain of pure arithmetic consuming them one by one
/// (mirroring egraph elaboration of unrolled SHA-512 rounds).
fn build_bunched_volatile_loads() -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I64));
    sig.params.push(AbiParam::new(I64));
    sig.returns.push(AbiParam::new(I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    func.layout.append_block(b0);
    let ptr = func.dfg.append_block_param(b0, I64);
    let mut acc = func.dfg.append_block_param(b0, I64);
    let mut cur = FuncCursor::new(&mut func).at_bottom(b0);

    let mut ks = Vec::new();
    for r in 0..24i32 {
        let flags = MemFlagsData::trusted().with_volatile(true);
        ks.push(cur.ins().load(I64, flags, ptr, r * 8));
    }
    for &k in &ks {
        let r1 = cur.ins().rotr_imm_u(acc, 14);
        let r2 = cur.ins().rotr_imm_u(acc, 18);
        let s = cur.ins().bxor(r1, r2);
        let t = cur.ins().iadd(s, k);
        acc = cur.ins().iadd(acc, t);
    }
    cur.ins().return_(&[acc]);
    func
}

#[test]
fn bunched_loads_interleave_with_pure_consumers() {
    if std::env::var_os("PLIRON_LOAD_INTERLEAVE").is_none() {
        unsafe { std::env::set_var("PLIRON_LOAD_INTERLEAVE", "1") };
    }
    let func = build_bunched_volatile_loads();
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap();
    let mut ctx = cranelift_codegen::Context::for_function(func);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();

    // Verify that volatile loads are now interleaved with their pure consumers
    // rather than all 24 sitting back-to-back at the top of the block.
    let blk = ctx.func.layout.entry_block().unwrap();
    let mut max_consecutive_loads = 0usize;
    let mut run = 0usize;
    for inst in ctx.func.layout.block_insts(blk) {
        if ctx.func.dfg.insts[inst].opcode().can_load() {
            run += 1;
            max_consecutive_loads = max_consecutive_loads.max(run);
        } else {
            run = 0;
        }
    }
    assert!(
        max_consecutive_loads <= 2,
        "expected volatile loads to interleave with pure consumers (max consecutive loads = {max_consecutive_loads}):\n{}",
        ctx.func.display()
    );
}
