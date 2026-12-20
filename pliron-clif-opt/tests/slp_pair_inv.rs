//! Regression test for `PLIRON_SLP_PAIR_INV=1` in `pliron_clif_opt::slp`.
//!
//! Shape from `alloc::vec::spec_from_elem::SpecFromElem::from_elem` for
//! `Complex<f64>`: an unrolled loop writes 8 adjacent pairs of loop-invariant
//! `(re, im)` `f64` values (`store re, p; store im, p+8`). Packing them into
//! 128-bit `store.f64x2` sharing one `splat + insertlane` halves the stores.

use std::sync::OnceLock;

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, InstructionData, MemFlagsData, Opcode, Signature,
    UserFuncName, types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::slp;
use rustc_hash::FxHashSet;

fn on() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| pliron_cfg::env_is("PLIRON_SLP_PAIR_INV", "1"))
}

fn build_complex_fill(pairs: usize) -> Function {
    let mut sig = Signature::new(CallConv::Fast);
    sig.params.push(AbiParam::new(types::F64));
    sig.params.push(AbiParam::new(types::F64));
    sig.params.push(AbiParam::new(types::I64));
    let mut func = Function::with_name_signature(UserFuncName::user(0, 0), sig);

    let entry = func.dfg.make_block();
    let body = func.dfg.make_block();
    func.layout.append_block(entry);
    func.layout.append_block(body);

    let re = func.dfg.append_block_param(entry, types::F64);
    let im = func.dfg.append_block_param(entry, types::F64);
    let base = func.dfg.append_block_param(entry, types::I64);
    let nt = MemFlagsData::new().with_notrap();

    let mut cur = FuncCursor::new(&mut func).at_bottom(entry);
    cur.ins().jump(body, &[]);

    let mut cur = FuncCursor::new(&mut func).at_bottom(body);
    for k in 0..pairs {
        let p = cur.ins().iadd_imm_s(base, (k * 16) as i64);
        cur.ins().store(nt, re, p, 0);
        cur.ins().store(nt, im, p, 8);
    }
    cur.ins().return_(&[]);
    func
}

#[test]
fn packs_repeated_invariant_f64_store_pairs() {
    let mut func = build_complex_fill(4);
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let k = slp::run_stores(&mut func, &mut an, &na, true, true);
    let body = func.layout.blocks().nth(1).unwrap();
    let mut vec_stores = 0;
    let mut scalar_stores = 0;
    let mut splats = 0;
    let mut inserts = 0;
    for inst in func.layout.block_insts(body) {
        match func.dfg.insts[inst] {
            InstructionData::Store {
                opcode: Opcode::Store,
                args,
                ..
            } => {
                if func.dfg.value_type(args[0]) == types::F64X2 {
                    vec_stores += 1;
                } else {
                    scalar_stores += 1;
                }
            }
            InstructionData::Unary { opcode: Opcode::Splat, .. } => splats += 1,
            InstructionData::TernaryImm8 { opcode: Opcode::Insertlane, .. } => inserts += 1,
            _ => {}
        }
    }
    if on() {
        assert_eq!(k, 4, "expected 4 packed pairs:\n{}", func.display());
        assert_eq!((vec_stores, scalar_stores, splats, inserts), (4, 0, 1, 1), "{}", func.display());
    } else {
        assert_eq!((vec_stores, scalar_stores), (0, 8), "{}", func.display());
    }
    let mut flags = cranelift_codegen::settings::builder();
    cranelift_codegen::settings::Configurable::enable(&mut flags, "enable_verifier").unwrap();
    verify_function(&func, &cranelift_codegen::settings::Flags::new(flags))
        .unwrap_or_else(|e| panic!("{e}\n{}", func.display()));
}

#[test]
fn leaves_single_pair_unpacked() {
    let mut func = build_complex_fill(1);
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let k = slp::run_stores(&mut func, &mut an, &na, true, true);
    assert_eq!(k, 0, "single pair should stay scalar:\n{}", func.display());
}
