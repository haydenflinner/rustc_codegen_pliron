//! Regression test for `clifpeep::addrdist_inv` (`PLIRON_ADDRDIST_INV=1`).
//!
//! Shape from `rustfft::avx::MixedRadix8xnAvx::transpose`:
//! inside the loop body, every row load computes `base + ((row_off + (i << 1)) << 4)`.
//! Distributing `<< 4` across the loop-invariant `row_off` hoists
//! `base + (row_off << 4)` into the preheader and shares a single `i << 5`
//! shift across all rows in the loop body.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, InstructionData, MemFlagsData, Opcode, Signature,
    UserFuncName, types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::verifier::verify_function;
use pliron_cfg::target::Target;
use pliron_clif_opt::clifpeep;
use pliron_clif_opt::pipeline::Analysis;

#[test]
fn hoists_invariant_row_offset_and_shares_loop_shift() {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64)); // base
    sig.params.push(AbiParam::new(types::I64)); // row1
    sig.params.push(AbiParam::new(types::I64)); // row2
    sig.params.push(AbiParam::new(types::I64)); // n
    sig.returns.push(AbiParam::new(types::F64X4));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let entry = func.dfg.make_block();
    let pre = func.dfg.make_block();
    let hdr = func.dfg.make_block();
    let exit_b = func.dfg.make_block();
    for b in [entry, pre, hdr, exit_b] {
        func.layout.append_block(b);
    }
    let base = func.dfg.append_block_param(entry, types::I64);
    let row1 = func.dfg.append_block_param(entry, types::I64);
    let row2 = func.dfg.append_block_param(entry, types::I64);
    let n = func.dfg.append_block_param(entry, types::I64);
    let i = func.dfg.append_block_param(hdr, types::I64);
    let acc = func.dfg.append_block_param(hdr, types::F64X4);
    let nt = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    let has = cur.ins().icmp_imm_u(IntCC::NotEqual, n, 0);
    let z = cur.ins().f64const(0.0);
    let zv = cur.ins().splat(types::F64X4, z);
    cur.ins().brif(has, pre, &[], exit_b, &[zv.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(pre);
    let zero = cur.ins().iconst(types::I64, 0);
    cur.ins().jump(hdr, &[zero.into(), zv.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(hdr);
    let sh1 = cur.ins().iconst(types::I64, 1);
    let sh4 = cur.ins().iconst(types::I64, 4);
    let i2 = cur.ins().ishl(i, sh1);
    let s1 = cur.ins().iadd(row1, i2);
    let o1 = cur.ins().ishl(s1, sh4);
    let a1 = cur.ins().iadd(base, o1);
    let v1 = cur.ins().load(types::F64X4, nt, a1, 0);
    let s2 = cur.ins().iadd(row2, i2);
    let o2 = cur.ins().ishl(s2, sh4);
    let a2 = cur.ins().iadd(base, o2);
    let v2 = cur.ins().load(types::F64X4, nt, a2, 0);
    let sum = cur.ins().fadd(v1, v2);
    let acc2 = cur.ins().fadd(acc, sum);
    let one = cur.ins().iconst(types::I64, 1);
    let inext = cur.ins().iadd(i, one);
    let cont = cur.ins().icmp(IntCC::UnsignedLessThan, inext, n);
    cur.ins().brif(cont, hdr, &[inext.into(), acc2.into()], exit_b, &[acc2.into()]);

    let ret_p = func.dfg.append_block_param(exit_b, types::F64X4);
    let mut cur = FuncCursor::new(&mut func).at_bottom(exit_b);
    cur.ins().return_(&[ret_p]);

    let mut an = Analysis::default();
    let k = clifpeep::addrdist_inv(&mut func, &mut an, &Target::host());
    assert_eq!(k, 2, "expected both row loads to rewrite:\n{}", func.display());

    // Preheader must carry both hoisted row bases (`ishl` by 4).
    let pre_shls = func
        .layout
        .block_insts(pre)
        .filter(|&inst| func.dfg.insts[inst].opcode() == Opcode::Ishl)
        .count();
    assert_eq!(pre_shls, 2, "expected 2 preheader shifts:\n{}", func.display());

    // Header loads must now read from `iadd(base2, i << 5)` using a single shared shift.
    let mut load_shifts = Vec::new();
    for inst in func.layout.block_insts(hdr) {
        if let InstructionData::Load { arg, .. } = func.dfg.insts[inst] {
            let ai = func.dfg.value_def(arg).inst().unwrap();
            let InstructionData::Binary { opcode: Opcode::Iadd, args } = func.dfg.insts[ai] else {
                panic!("expected iadd load address: {}", func.display());
            };
            let si = func.dfg.value_def(args[1]).inst().unwrap();
            let InstructionData::Binary { opcode: Opcode::Ishl, .. } = func.dfg.insts[si] else {
                panic!("expected shared ishl operand: {}", func.display());
            };
            load_shifts.push(args[1]);
        }
    }
    assert_eq!(load_shifts.len(), 2);
    assert_eq!(load_shifts[0], load_shifts[1], "both loads must share one shift:\n{}", func.display());

    let mut flags = cranelift_codegen::settings::builder();
    cranelift_codegen::settings::Configurable::enable(&mut flags, "enable_verifier").unwrap();
    verify_function(&func, &cranelift_codegen::settings::Flags::new(flags))
        .unwrap_or_else(|e| panic!("{e}\n{}", func.display()));
}

#[test]
fn splits_brif_edge_and_folds_doubled_index() {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::I64)); // base
    sig.params.push(AbiParam::new(types::I64)); // row1
    sig.params.push(AbiParam::new(types::I64)); // row2
    sig.params.push(AbiParam::new(types::I64)); // n
    sig.returns.push(AbiParam::new(types::F64X4));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let entry = func.dfg.make_block();
    let hdr = func.dfg.make_block();
    let exit_b = func.dfg.make_block();
    for b in [entry, hdr, exit_b] {
        func.layout.append_block(b);
    }
    let base = func.dfg.append_block_param(entry, types::I64);
    let row1 = func.dfg.append_block_param(entry, types::I64);
    let row2 = func.dfg.append_block_param(entry, types::I64);
    let n = func.dfg.append_block_param(entry, types::I64);
    let i = func.dfg.append_block_param(hdr, types::I64);
    let acc = func.dfg.append_block_param(hdr, types::F64X4);
    let nt = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    let has = cur.ins().icmp_imm_u(IntCC::NotEqual, n, 0);
    let z = cur.ins().f64const(0.0);
    let zv = cur.ins().splat(types::F64X4, z);
    let zero = cur.ins().iconst(types::I64, 0);
    // Direct brif to loop header (no dedicated Jump preheader).
    cur.ins().brif(has, hdr, &[zero.into(), zv.into()], exit_b, &[zv.into()]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(hdr);
    let sh4 = cur.ins().iconst(types::I64, 4);
    // `i * 2` emitted as `iadd i, i` (matching MixedRadix8xnAvx::transpose).
    let i2 = cur.ins().iadd(i, i);
    let s1 = cur.ins().iadd(row1, i2);
    let o1 = cur.ins().ishl(s1, sh4);
    let a1 = cur.ins().iadd(base, o1);
    let v1 = cur.ins().load(types::F64X4, nt, a1, 0);
    let s2 = cur.ins().iadd(row2, i2);
    let o2 = cur.ins().ishl(s2, sh4);
    let a2 = cur.ins().iadd(base, o2);
    let v2 = cur.ins().load(types::F64X4, nt, a2, 0);
    let sum = cur.ins().fadd(v1, v2);
    let acc2 = cur.ins().fadd(acc, sum);
    let one = cur.ins().iconst(types::I64, 1);
    let inext = cur.ins().iadd(i, one);
    let cont = cur.ins().icmp(IntCC::UnsignedLessThan, inext, n);
    cur.ins().brif(cont, hdr, &[inext.into(), acc2.into()], exit_b, &[acc2.into()]);

    let ret_p = func.dfg.append_block_param(exit_b, types::F64X4);
    let mut cur = FuncCursor::new(&mut func).at_bottom(exit_b);
    cur.ins().return_(&[ret_p]);

    let mut an = Analysis::default();
    let k = clifpeep::addrdist_inv(&mut func, &mut an, &Target::host());
    assert_eq!(k, 2, "expected both row loads to rewrite:\n{}", func.display());

    // A fresh preheader block must be inserted between entry and hdr.
    assert_eq!(func.layout.blocks().count(), 4, "{}", func.display());

    let mut flags = cranelift_codegen::settings::builder();
    cranelift_codegen::settings::Configurable::enable(&mut flags, "enable_verifier").unwrap();
    verify_function(&func, &cranelift_codegen::settings::Flags::new(flags))
        .unwrap_or_else(|e| panic!("{e}\n{}", func.display()));
}
