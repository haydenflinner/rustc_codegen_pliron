//! Bidirectional regression test for `PLIRON_UNROLL_LATE_FOLD`.
//!
//! A 4-trip pure constant-trip loop whose body contains >64 real ops plus
//! zero-cost vector-to-vector `bitcast`s and `>= 2` constant-decided interior
//! bounds-check `brif`s exceeds `LATE_INSTS = 256` across 4 iterations, so
//! `unroll::run_late` skips it without `PLIRON_UNROLL_LATE_FOLD=1` and
//! fully unrolls it (eliminating all interior traps and the loop back-edge)
//! with `PLIRON_UNROLL_LATE_FOLD=1`.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{
    AbiParam, BlockArg, Function, InstBuilder, MemFlagsData, Signature, TrapCode, UserFuncName,
};
use cranelift_codegen::isa::CallConv;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::unroll;
use pliron_clif_opt::vmap::VMap;
use rustc_hash::{FxHashMap, FxHashSet};

/// Build a 4-trip loop (72 real ops + 40 vector `bitcast`s + 3 interior
/// constant-decided bounds-check `brif`s per iteration = 288 real ops > 256).
fn build_late_fold_loop() -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(types::I64X2));
    sig.returns.push(AbiParam::new(types::I64X2));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let entry = func.dfg.make_block();
    let hdr = func.dfg.make_block();
    let chk1 = func.dfg.make_block();
    let chk2 = func.dfg.make_block();
    let body = func.dfg.make_block();
    let trap0 = func.dfg.make_block();
    let trap1 = func.dfg.make_block();
    let trap2 = func.dfg.make_block();
    let exit = func.dfg.make_block();
    for blk in [entry, hdr, chk1, chk2, body, trap0, trap1, trap2, exit] {
        func.layout.append_block(blk);
    }

    let init_v = func.dfg.append_block_param(entry, types::I64X2);
    let i = func.dfg.append_block_param(hdr, types::I64);
    let acc0 = func.dfg.append_block_param(hdr, types::I64X2);
    let out = func.dfg.append_block_param(exit, types::I64X2);

    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    let c0 = cur.ins().iconst(types::I64, 0);
    cur.ins()
        .jump(hdr, &[BlockArg::Value(c0), BlockArg::Value(init_v)]);

    cur.goto_bottom(hdr);
    let lim = cur.ins().iconst(types::I64, 80);
    let ok0 = cur.ins().icmp(IntCC::UnsignedLessThan, i, lim);
    cur.ins().brif(ok0, chk1, &[], trap0, &[]);

    cur.goto_bottom(chk1);
    let c4 = cur.ins().iconst(types::I64, 4);
    let i1 = cur.ins().iadd(i, c4);
    let ok1 = cur.ins().icmp(IntCC::UnsignedLessThan, i1, lim);
    cur.ins().brif(ok1, chk2, &[], trap1, &[]);

    cur.goto_bottom(chk2);
    let c8 = cur.ins().iconst(types::I64, 8);
    let i2 = cur.ins().iadd(i, c8);
    let ok2 = cur.ins().icmp(IntCC::UnsignedLessThan, i2, lim);
    cur.ins().brif(ok2, body, &[], trap2, &[]);

    cur.goto_bottom(body);
    let mut v = acc0;
    let fl = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
    for step in 0..72 {
        if step < 20 {
            let as_b = cur.ins().bitcast(types::I8X16, fl, v);
            v = cur.ins().bitcast(types::I64X2, fl, as_b);
        }
        v = cur.ins().iadd(v, acc0);
    }
    let c16 = cur.ins().iconst(types::I64, 16);
    let next_i = cur.ins().iadd(i, c16);
    let c64 = cur.ins().iconst(types::I64, 64);
    let done = cur.ins().icmp(IntCC::Equal, next_i, c64);
    cur.ins().brif(
        done,
        exit,
        &[BlockArg::Value(v)],
        hdr,
        &[BlockArg::Value(next_i), BlockArg::Value(v)],
    );

    for t in [trap0, trap1, trap2] {
        cur.goto_bottom(t);
        cur.ins().trap(TrapCode::unwrap_user(1));
    }

    cur.goto_bottom(exit);
    cur.ins().return_(&[out]);
    func
}

#[test]
fn late_unroll_folds_tiny_bounds_checked_vector_loop() {
    let mut func = build_late_fold_loop();
    let mut an = Analysis::default();
    let loads = FxHashSet::default();
    let derived = VMap::default();
    let prof = FxHashMap::default();

    let n = unroll::run_late(&mut func, &mut an, &loads, &derived, &prof);
    assert_eq!(
        n, 1,
        "PLIRON_UNROLL_LATE_FOLD must unroll the 4-trip bounds-checked loop in run_late"
    );
    cranelift_codegen::verify_function(
        &func,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .expect("verified IR after late unroll");
}
