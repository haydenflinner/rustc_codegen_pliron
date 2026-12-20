use cranelift_codegen::ir::types::I32X4;
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, InstructionData, Opcode, Signature};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::Configurable;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use pliron_clif_opt::clifpeep::vrebuild_id;

fn tcfg() -> TargetFrontendConfig {
    let mut b = cranelift_codegen::settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = cranelift_codegen::settings::Flags::new(b);
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap()
        .frontend_config()
}

fn build_rebuild(swapped: bool) -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I32X4));
    sig.params.push(AbiParam::new(I32X4));
    sig.returns.push(AbiParam::new(I32X4));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fcx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fcx);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    b.seal_block(blk);
    let src = b.block_params(blk)[0];
    let other = b.block_params(blk)[1];
    let zc = b.func.dfg.constants.insert(vec![0u8; 16].into());
    let mut acc = b.ins().vconst(I32X4, zc);
    for l in 0..4u8 {
        let from = if swapped && l == 2 { other } else { src };
        let e = b.ins().extractlane(from, l);
        acc = b.ins().insertlane(acc, e, l);
    }
    b.ins().return_(&[acc]);
    b.finalize(tcfg());
    func
}

#[test]
fn folds_identity_lane_rebuild() {
    let mut func = build_rebuild(false);
    let n = vrebuild_id(&mut func);
    assert_eq!(n, 1);
    let blk = func.layout.entry_block().unwrap();
    let ret = func.layout.last_inst(blk).unwrap();
    let InstructionData::MultiAry {
        opcode: Opcode::Return,
        args,
    } = func.dfg.insts[ret]
    else {
        panic!("expected return");
    };
    let rv = func.dfg.resolve_aliases(args.as_slice(&func.dfg.value_lists)[0]);
    assert_eq!(rv, func.dfg.block_params(blk)[0]);
}

#[test]
fn rejects_mixed_source_rebuild() {
    let mut func = build_rebuild(true);
    let n = vrebuild_id(&mut func);
    assert_eq!(n, 0);
}
