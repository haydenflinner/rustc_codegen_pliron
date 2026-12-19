//! Regression tests for `clifpeep::addrdist` (`PLIRON_ADDRDIST=1`).
//!
//! `shifts.isle:321` factors `iadd(ishl(x, K), ishl(C, K))` into
//! `ishl(iadd(x, C), K)`, causing `rustfft::Butterfly512Avx64::row_butterflies`
//! to recompute `leaq 0x10(%rbx,%rbx), %r12; shlq $0x4, %r12` 49 times.
//! `addrdist` distributes `C << K` back into the load/store displacement so
//! all accesses share one `base + (x << K)` pointer.

use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, InstructionData, MachMemFlags, Opcode, Signature,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use pliron_cfg::target::Target;
use target_lexicon::PointerWidth;

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn verify(func: &Function) {
    let flags = settings::Flags::new(settings::builder());
    verify_function(func, &flags).unwrap_or_else(|e| panic!("verify failed: {e}\n{func}"));
}

fn row_butterfly_shape(base_arg: bool) -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(types::I64)); // base
    sig.params.push(AbiParam::new(types::I64)); // columnset
    sig.returns.push(AbiParam::new(types::F64));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fbc);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let base = b.block_params(blk)[0];
    let col = b.block_params(blk)[1];
    let c2 = b.ins().iadd(col, col); // col * 2
    let _pre = if base_arg { Some(b.ins().ishl_imm_s(col, 5)) } else { None };
    let k16 = b.ins().iconst(types::I64, 16);
    let k144 = b.ins().iconst(types::I64, 144);
    let k272 = b.ins().iconst(types::I64, 272);
    let i1 = b.ins().iadd(c2, k16);
    let s1 = b.ins().ishl_imm_s(i1, 4);
    let a1 = b.ins().iadd(s1, base);
    let v1 = b.ins().load(types::F64, MachMemFlags::new(), a1, 0);
    let i2 = b.ins().iadd(c2, k144);
    let s2 = b.ins().ishl_imm_s(i2, 4);
    let a2 = b.ins().iadd(s2, base);
    let v2 = b.ins().load(types::F64, MachMemFlags::new(), a2, 0);
    let i3 = b.ins().iadd(c2, k272);
    let s3 = b.ins().ishl_imm_s(i3, 4);
    let a3 = b.ins().iadd(s3, base);
    b.ins().store(MachMemFlags::new(), v1, a3, 0);
    let sum = b.ins().fadd(v1, v2);
    b.ins().return_(&[sum]);
    b.seal_all_blocks();
    b.finalize(tcfg());
    func
}

#[test]
fn addrdist_shares_base_and_folds_offsets() {
    let mut func = row_butterfly_shape(true);
    let n = pliron_clif_opt::clifpeep::addrdist(&mut func, &Target::host());
    verify(&func);
    assert_eq!(n, 3, "expected all 3 accesses rewritten:\n{func}");
    let mut offsets = Vec::new();
    let mut bases = Vec::new();
    let mut shl_count = 0;
    for blk in func.layout.blocks() {
        for inst in func.layout.block_insts(blk) {
            match func.dfg.insts[inst] {
                InstructionData::Load { arg, offset, .. } => {
                    bases.push(arg);
                    offsets.push(i64::from(offset));
                }
                InstructionData::Store { args, offset, .. } => {
                    bases.push(args[1]);
                    offsets.push(i64::from(offset));
                }
                InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    ..
                } => {
                    shl_count += 1;
                }
                _ => {}
            }
        }
    }
    assert_eq!(offsets, vec![256, 2304, 4352], "offsets should be C << 4");
    assert_eq!(bases[0], bases[1]);
    assert_eq!(bases[1], bases[2]);
    // Reuses the existing `ishl col, 5` (no new shift emitted; old 3 remain
    // only until DCE cleans them up).
    assert_eq!(shl_count, 4, "should reuse existing ishl(col, 5):\n{func}");
}

#[test]
fn addrdist_emits_single_shift_when_missing() {
    let mut func = row_butterfly_shape(false);
    let n = pliron_clif_opt::clifpeep::addrdist(&mut func, &Target::host());
    verify(&func);
    assert_eq!(n, 3, "expected all 3 accesses rewritten:\n{func}");
    let mut bases = Vec::new();
    let mut shl_count = 0;
    for blk in func.layout.blocks() {
        for inst in func.layout.block_insts(blk) {
            match func.dfg.insts[inst] {
                InstructionData::Load { arg, .. } => bases.push(arg),
                InstructionData::Store { args, .. } => bases.push(args[1]),
                InstructionData::Binary {
                    opcode: Opcode::Ishl,
                    ..
                } => shl_count += 1,
                _ => {}
            }
        }
    }
    assert_eq!(bases[0], bases[1]);
    assert_eq!(bases[1], bases[2]);
    // 1 new `ishl col, 5` + 3 old dead shifts (removed by DCE).
    assert_eq!(shl_count, 4, "expected one new shift:\n{func}");
}

#[test]
fn addrdist_distributes_nested_two_term_shift() {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(types::I64)); // base
    sig.params.push(AbiParam::new(types::I64)); // row (rbp)
    sig.params.push(AbiParam::new(types::I64)); // col (rbx)
    sig.returns.push(AbiParam::new(types::F64));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fbc);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    let base = b.block_params(blk)[0];
    let row = b.block_params(blk)[1];
    let col = b.block_params(blk)[2];
    let _pre_col = b.ins().ishl_imm_s(col, 5);
    let c2 = b.ins().iadd(col, col);
    let mut vals = Vec::new();
    for c in [0i64, 4, 8, 12] {
        let rc = if c == 0 {
            row
        } else {
            let kc = b.ins().iconst(types::I64, c);
            b.ins().iadd(row, kc)
        };
        let rs = b.ins().ishl_imm_s(rc, 4);
        let sum = b.ins().iadd(rs, c2);
        let s = b.ins().ishl_imm_s(sum, 4);
        let addr = b.ins().iadd(base, s);
        vals.push(b.ins().load(types::F64, MachMemFlags::new(), addr, 0));
    }
    let a = b.ins().fadd(vals[0], vals[1]);
    let c = b.ins().fadd(vals[2], vals[3]);
    let r = b.ins().fadd(a, c);
    b.ins().return_(&[r]);
    b.seal_all_blocks();
    b.finalize(tcfg());

    let n = pliron_clif_opt::clifpeep::addrdist(&mut func, &Target::host());
    verify(&func);
    assert_eq!(n, 4, "expected all 4 nested accesses rewritten:\n{func}");
    let mut offsets = Vec::new();
    let mut bases = Vec::new();
    for blk in func.layout.blocks() {
        for inst in func.layout.block_insts(blk) {
            if let InstructionData::Load { arg, offset, .. } = func.dfg.insts[inst] {
                bases.push(arg);
                offsets.push(i64::from(offset));
            }
        }
    }
    assert_eq!(offsets, vec![0, 1024, 2048, 3072]);
    assert!(bases.iter().all(|&x| x == bases[0]));
}
