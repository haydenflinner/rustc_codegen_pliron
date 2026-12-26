//! `PLIRON_SUBSUME_USES=1`: propagate `orig_use_count` across egraph `subsume`
//! so a multi-use subsumed `iadd` cannot drop to `orig_use_count == 0` and be
//! reassociated/duplicated into every consumer by `PLIRON_ADD_REASSOC_DOM`.
//!
//! Mirrors SHA-512's unrolled round: `t1 = ((x + y) + z)` is subsumed by
//! `PLIRON_ADD_REASSOC_DOM` into `((x + z) + y)` when `x` and `z` dominate `y`,
//! and `t1` is used TWICE (`t1 + d` and `t1 + t2`). Without `PLIRON_SUBSUME_USES=1`,
//! the subsumed `t1` drops to 0 recorded uses, so both consumers treat it as
//! single-use and duplicate the inner `iadd` (4 adds instead of 3).

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, MemFlagsData, Opcode, Signature, UserFuncName,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};

fn build_multi_use_subsumed_add() -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    for _ in 0..5 {
        sig.params.push(AbiParam::new(I64));
    }
    sig.returns.push(AbiParam::new(I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    let b1 = func.dfg.make_block();
    let b2 = func.dfg.make_block();
    func.layout.append_block(b0);
    func.layout.append_block(b1);
    func.layout.append_block(b2);

    // b0: a, c, d, e, k all live in dominating block b0.
    let a = func.dfg.append_block_param(b0, I64);
    let c = func.dfg.append_block_param(b0, I64);
    let d = func.dfg.append_block_param(b0, I64);
    let e = func.dfg.append_block_param(b0, I64);
    let k = func.dfg.append_block_param(b0, I64);
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        cur.ins().jump(b1, &[]);
    }
    // b1: `y = load.i64 notrap a` is a skeleton op pinned in b1 (strictly dominated by b0).
    let (t1, y);
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b1);
        y = cur.ins().load(I64, MemFlagsData::trusted(), a, 0);
        // `inner = a + y` is single-use; `t1 = inner + c` has 2 uses (in b2).
        // `PLIRON_ADD_REASSOC_DOM` subsumes `t1` into `(a + c) + y`.
        let inner = cur.ins().iadd(a, y);
        t1 = cur.ins().iadd(inner, c);
        cur.ins().jump(b2, &[]);
    }
    // b2: two distinct consumers of `t1` with dominating terms `d` and `e`
    // (plus a mix with `k` so neither is dead). If `t1` lost its use count of 2
    // across `subsume`, both `u1` and `u2` reassociate `(a + c) + y` into
    // `((a + c) + d) + y` and `((a + c) + e) + y`, duplicating `+ y`!
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b2);
        let u1 = cur.ins().iadd(t1, d);
        let u2 = cur.ins().iadd(t1, e);
        let m = cur.ins().bxor(u1, u2);
        let out = cur.ins().bxor(m, k);
        cur.ins().return_(&[out]);
    }
    func
}

fn count_iadds(func: &Function) -> usize {
    let mut n = 0;
    for b in func.layout.blocks() {
        for i in func.layout.block_insts(b) {
            if func.dfg.insts[i].opcode() == Opcode::Iadd {
                n += 1;
            }
        }
    }
    n
}

#[test]
fn multi_use_subsumed_add_not_duplicated() {
    if std::env::var_os("PLIRON_SUBSUME_USES").is_none() {
        unsafe { std::env::set_var("PLIRON_SUBSUME_USES", "1") };
    }
    let func = build_multi_use_subsumed_add();
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap();
    let mut ctx = cranelift_codegen::Context::for_function(func);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    let iadds = count_iadds(&ctx.func);
    // Original has 4 iadds: `inner`, `t1`, `u1`, `u2`.
    // Preserving `t1` as shared keeps 4 iadds (`(a+c)`, `t1=(a+c)+y`, `t1+d`, `t1+e`).
    // Without `PLIRON_SUBSUME_USES=1`, `t1` is duplicated into `u1` and `u2` -> 5 iadds!
    assert_eq!(
        iadds, 4,
        "multi-use subsumed add must not be duplicated into both consumers (got {iadds} iadds):\n{}",
        ctx.func.display()
    );
}
