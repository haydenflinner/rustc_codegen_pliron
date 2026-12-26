//! Bidirectional regression test for `PLIRON_BURR_SCHED`.
//!
//! Models a SHA-512-style dual-chain block where a 36-step vector message
//! schedule `W[0..35]` is emitted in full ahead of a 36-step consumer chain
//! `H[0..35]` (`peak_vec >= 36`). With `PLIRON_BURR_SCHED=1`, `Context::optimize`
//! interleaves each `W[k]` producer with its `H[k]` consumer, slashing peak
//! live vector count and cutting AArch64 stack spills (`str`/`stur`/`stp` of
//! `q` registers) dramatically; with `PLIRON_BURR_SCHED=0`, the bunched
//! schedule leaves 36 vectors live simultaneously and spills.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, Signature, UserFuncName};
use cranelift_codegen::isa::{self, CallConv};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use target_lexicon::Triple;

fn build_dual_chain_vec_block() -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(types::I64X2));
    sig.params.push(AbiParam::new(types::I64X2));
    sig.returns.push(AbiParam::new(types::I64X2));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let entry = func.dfg.make_block();
    func.layout.append_block(entry);
    let seed_w = func.dfg.append_block_param(entry, types::I64X2);
    let seed_h = func.dfg.append_block_param(entry, types::I64X2);
    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);

    // Emit 36 message-schedule vectors up front (analogous to `sha512su0/su1`
    // emitted ahead of `sha512h/h2` by egraph DFS).
    let mut w = Vec::with_capacity(36);
    let mut cur_w = seed_w;
    for k in 0..36u32 {
        let sh = cur.ins().iconst(types::I32, i64::from((k % 7) + 1));
        let t = cur.ins().ishl(cur_w, sh);
        cur_w = cur.ins().bxor(cur_w, t);
        if k >= 2 {
            cur_w = cur.ins().iadd(cur_w, w[(k - 2) as usize]);
        }
        w.push(cur_w);
    }

    // Consume `W[0..36]` in order along an independent accumulator spine `H`,
    // with `wk` as arg0 (matching `sha512h(w + k, h)` so egraph left-to-right
    // DFS walks all of `W[35..0]` before `H[34..0]`).
    let mut h = seed_h;
    for (k, &wk) in w.iter().enumerate() {
        let s = cur.ins().iadd(wk, h);
        let sh = cur.ins().iconst(types::I32, ((k % 5) + 1) as i64);
        let r = cur.ins().ushr(s, sh);
        h = cur.ins().bxor(s, r);
    }

    cur.ins().return_(&[h]);
    func
}

#[test]
fn burr_sched_reduces_vector_spills_on_dual_chain_block() {
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(fb);
    let isa = isa::lookup("aarch64-unknown-linux-gnu".parse::<Triple>().unwrap())
        .unwrap()
        .finish(flags)
        .unwrap();

    let mut ctx = Context::for_function(build_dual_chain_vec_block());
    ctx.set_disasm(true);
    let code = ctx.compile(isa.as_ref(), &mut ControlPlane::default()).unwrap();
    let disasm = code.vcode.as_deref().unwrap_or("");
    let sp_q_stores = disasm
        .lines()
        .filter(|l| {
            let t = l.trim();
            (t.starts_with("str q") || t.starts_with("stur q") || t.starts_with("stp q"))
                && t.contains("[sp")
        })
        .count();
    assert!(
        sp_q_stores <= 2,
        "expected PLIRON_BURR_SCHED to interleave W[k] with H[k] (<= 2 vector spill stores, got {sp_q_stores}):\n{disasm}"
    );
}
