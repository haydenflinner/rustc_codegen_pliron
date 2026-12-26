//! `PLIRON_BITMUX=1`: fold bitwise mux `(c & x) ^ (~c & y)` and `(c & x) | (~c & y)`
//! to `((x ^ y) & c) ^ y` (3 ops, cost 9 < 12) on scalar integers, beating upstream
//! `bitops.isle:694`'s 4-op expansion `(c & y) ^ ((c & x) ^ y)`, and fold 128-bit
//! vector `bxor` muxes to `bitselect`.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::types::{I64, I64X2};
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, Opcode, Signature, UserFuncName};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Configurable};

fn optimize(func: Function) -> Function {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap();
    let mut ctx = cranelift_codegen::Context::for_function(func);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.func
}

#[test]
fn scalar_ch_mux_folds_to_three_ops() {
    if std::env::var_os("PLIRON_BITMUX").is_none() {
        unsafe { std::env::set_var("PLIRON_BITMUX", "1") };
    }
    let mut sig = Signature::new(CallConv::SystemV);
    for _ in 0..3 {
        sig.params.push(AbiParam::new(I64));
    }
    sig.returns.push(AbiParam::new(I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    func.layout.append_block(b0);
    let e = func.dfg.append_block_param(b0, I64);
    let f = func.dfg.append_block_param(b0, I64);
    let g = func.dfg.append_block_param(b0, I64);
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        // SHA-512 ch(e, f, g) = (e & f) ^ ((e ^ -1) & g)
        let ef = cur.ins().band(e, f);
        let m1 = cur.ins().iconst(I64, -1);
        let ne = cur.ins().bxor(e, m1);
        let neg = cur.ins().band(g, ne);
        let ch = cur.ins().bxor(ef, neg);
        cur.ins().return_(&[ch]);
    }
    let out = optimize(func);
    let mut ops = 0usize;
    let mut bands = 0usize;
    let mut bxors = 0usize;
    for b in out.layout.blocks() {
        for i in out.layout.block_insts(b) {
            match out.dfg.insts[i].opcode() {
                Opcode::Band => {
                    bands += 1;
                    ops += 1;
                }
                Opcode::Bxor => {
                    bxors += 1;
                    ops += 1;
                }
                Opcode::Bnot => {
                    ops += 1;
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        (ops, bands, bxors),
        (3, 1, 2),
        "expected 3-op ((f ^ g) & e) ^ g (1 band, 2 bxor), got ops={ops}, bands={bands}, bxors={bxors}:\n{}",
        out.display()
    );
}

#[test]
fn vec128_bxor_mux_folds_to_bitselect() {
    if std::env::var_os("PLIRON_BITMUX").is_none() {
        unsafe { std::env::set_var("PLIRON_BITMUX", "1") };
    }
    let mut sig = Signature::new(CallConv::SystemV);
    for _ in 0..3 {
        sig.params.push(AbiParam::new(I64X2));
    }
    sig.returns.push(AbiParam::new(I64X2));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
    let b0 = func.dfg.make_block();
    func.layout.append_block(b0);
    let c = func.dfg.append_block_param(b0, I64X2);
    let x = func.dfg.append_block_param(b0, I64X2);
    let y = func.dfg.append_block_param(b0, I64X2);
    {
        let mut cur = FuncCursor::new(&mut func).at_bottom(b0);
        let cx = cur.ins().band(c, x);
        let nc = cur.ins().bnot(c);
        let ncy = cur.ins().band(nc, y);
        let res = cur.ins().bxor(cx, ncy);
        cur.ins().return_(&[res]);
    }
    let out = optimize(func);
    let has_bsel = out.layout.blocks().any(|b| {
        out.layout
            .block_insts(b)
            .any(|i| out.dfg.insts[i].opcode() == Opcode::Bitselect)
    });
    assert!(
        has_bsel,
        "expected 128-bit vector bxor mux to fold to bitselect:\n{}",
        out.display()
    );
}
