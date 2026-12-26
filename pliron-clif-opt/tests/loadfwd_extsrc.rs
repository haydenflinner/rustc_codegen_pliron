//! `PLIRON_LOADFWD_EXTSRC=1`: record `uloadN`/`sloadN` results under their
//! memory width `mty` so later `load.<mty>` / `uloadN` / `sloadN` at the same
//! location reuse them, while never forwarding to a wider load or mis-matching
//! signedness.

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, MemFlagsData, Opcode, types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings::{self, Flags};
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::{loadfwd, proots};
use rustc_hash::{FxHashMap, FxHashSet};

fn run_loadfwd(f: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(f);
    let pf = proots::facts_cfg(f, &cfg);
    let ps = proots::alias_of(&pf);
    let k = loadfwd::run(
        f,
        &cfg,
        &pf,
        &ps,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
    );
    verify_function(f, &Flags::new(settings::builder())).unwrap();
    k
}

fn count_loads(f: &Function) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode().can_load())
        .count()
}

fn has_op(f: &Function, op: Opcode) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == op)
}

fn make_uload8_then_load8_cross_block() -> Function {
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64));
    f.signature.returns.push(AbiParam::new(types::I64));

    let b0 = f.dfg.make_block();
    let b1 = f.dfg.make_block();
    let b2 = f.dfg.make_block();
    f.layout.append_block(b0);
    f.layout.append_block(b1);
    f.layout.append_block(b2);
    let p = f.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();

    let mut c = FuncCursor::new(&mut f).at_bottom(b0);
    let u = c.ins().uload8(types::I64, flags, p, 0);
    let z = c.ins().iconst(types::I64, 0);
    let cond = c
        .ins()
        .icmp(cranelift_codegen::ir::condcodes::IntCC::Equal, u, z);
    c.ins().brif(cond, b1, &[], b2, &[]);

    c.goto_bottom(b1);
    let b = c.ins().load(types::I8, flags, p, 0);
    let be = c.ins().uextend(types::I64, b);
    c.ins().return_(&[be]);

    c.goto_bottom(b2);
    c.ins().return_(&[u]);
    f
}

#[test]
fn forwards_uload8_to_load8_across_blocks() {
    let mut f = make_uload8_then_load8_cross_block();
    assert_eq!(count_loads(&f), 2);
    let k = run_loadfwd(&mut f);
    assert!(k >= 1, "expected forwarding:\n{f}");
    assert_eq!(count_loads(&f), 1, "expected second load eliminated:\n{f}");
    assert!(has_op(&f, Opcode::Ireduce), "expected ireduce:\n{f}");
}

#[test]
fn forwards_uload8_to_sload8_with_sextend() {
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64));
    f.signature.returns.push(AbiParam::new(types::I64));

    let b0 = f.dfg.make_block();
    f.layout.append_block(b0);
    let p = f.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();
    let mut c = FuncCursor::new(&mut f).at_bottom(b0);
    let u = c.ins().uload8(types::I64, flags, p, 0);
    let s = c.ins().sload8(types::I64, flags, p, 0);
    let r = c.ins().iadd(u, s);
    c.ins().return_(&[r]);

    run_loadfwd(&mut f);
    assert_eq!(count_loads(&f), 1, "expected sload8 forwarded:\n{f}");
    assert!(has_op(&f, Opcode::Ireduce), "expected ireduce:\n{f}");
    assert!(has_op(&f, Opcode::Sextend), "expected sextend:\n{f}");
}

#[test]
fn forwards_uload8_to_same_uload8_without_reextend() {
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64));
    f.signature.returns.push(AbiParam::new(types::I64));

    let b0 = f.dfg.make_block();
    f.layout.append_block(b0);
    let p = f.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();
    let mut c = FuncCursor::new(&mut f).at_bottom(b0);
    let u1 = c.ins().uload8(types::I64, flags, p, 0);
    let u2 = c.ins().uload8(types::I64, flags, p, 0);
    let r = c.ins().iadd(u1, u2);
    c.ins().return_(&[r]);

    run_loadfwd(&mut f);
    assert_eq!(count_loads(&f), 1, "expected second uload8 forwarded:\n{f}");
    assert!(!has_op(&f, Opcode::Ireduce), "unexpected ireduce:\n{f}");
}

#[test]
fn never_forwards_uload8_to_wider_load() {
    for wider in [types::I16, types::I32, types::I64] {
        let mut f = Function::new();
        f.signature.call_conv = CallConv::SystemV;
        f.signature.params.push(AbiParam::new(types::I64));
        f.signature.returns.push(AbiParam::new(types::I64));

        let b0 = f.dfg.make_block();
        f.layout.append_block(b0);
        let p = f.dfg.append_block_param(b0, types::I64);
        let flags = MemFlagsData::new().with_notrap();
        let mut c = FuncCursor::new(&mut f).at_bottom(b0);
        let u = c.ins().uload8(types::I64, flags, p, 0);
        let w = c.ins().load(wider, flags, p, 0);
        let we = if wider == types::I64 {
            w
        } else {
            c.ins().uextend(types::I64, w)
        };
        let r = c.ins().iadd(u, we);
        c.ins().return_(&[r]);

        run_loadfwd(&mut f);
        assert_eq!(
            count_loads(&f),
            2,
            "uload8 must NEVER forward to load.{wider}:\n{f}"
        );
    }

    // Also uload8 -> uload16 must NOT forward.
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64));
    f.signature.returns.push(AbiParam::new(types::I64));
    let b0 = f.dfg.make_block();
    f.layout.append_block(b0);
    let p = f.dfg.append_block_param(b0, types::I64);
    let flags = MemFlagsData::new().with_notrap();
    let mut c = FuncCursor::new(&mut f).at_bottom(b0);
    let u8v = c.ins().uload8(types::I64, flags, p, 0);
    let u16v = c.ins().uload16(types::I64, flags, p, 0);
    let r = c.ins().iadd(u8v, u16v);
    c.ins().return_(&[r]);
    run_loadfwd(&mut f);
    assert_eq!(count_loads(&f), 2, "uload8 must NEVER forward to uload16:\n{f}");
}

#[test]
fn store_invalidates_recorded_uload8() {
    let mut f = Function::new();
    f.signature.call_conv = CallConv::SystemV;
    f.signature.params.push(AbiParam::new(types::I64));
    f.signature.params.push(AbiParam::new(types::I8));
    f.signature.returns.push(AbiParam::new(types::I8));

    let b0 = f.dfg.make_block();
    f.layout.append_block(b0);
    let p = f.dfg.append_block_param(b0, types::I64);
    let x = f.dfg.append_block_param(b0, types::I8);
    let flags = MemFlagsData::new().with_notrap();
    let mut c = FuncCursor::new(&mut f).at_bottom(b0);
    let _u = c.ins().uload8(types::I64, flags, p, 0);
    c.ins().store(flags, x, p, 0);
    let after = c.ins().load(types::I8, flags, p, 0);
    c.ins().return_(&[after]);

    run_loadfwd(&mut f);
    // Should forward `x`, NOT `ireduce(_u)`.
    assert!(!has_op(&f, Opcode::Ireduce), "store must kill uload8:\n{f}");
    assert_eq!(count_loads(&f), 1, "load after store should forward x:\n{f}");
}
