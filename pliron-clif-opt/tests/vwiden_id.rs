use cranelift_codegen::ir::types::{I8X8, I8X16, I16X8};
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, InstructionData, Opcode, Signature};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::Configurable;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use pliron_clif_opt::clifpeep::vwiden_id;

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

fn build_widen(signed: bool, high: bool, via_half: bool, wrong_lane: bool) -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I8X16));
    sig.returns.push(AbiParam::new(I16X8));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fcx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fcx);
    let blk = b.create_block();
    b.append_block_params_for_function_params(blk);
    b.switch_to_block(blk);
    b.seal_block(blk);
    let src = b.block_params(blk)[0];
    let base_off = if high { 8u8 } else { 0u8 };
    let mid = if via_half {
        let z8 = b.func.dfg.constants.insert(vec![0u8; 8].into());
        let mut m = b.ins().vconst(I8X8, z8);
        for l in 0..8u8 {
            let sl = if wrong_lane && l == 3 { l + 1 } else { l + base_off };
            let e = b.ins().extractlane(src, sl);
            m = b.ins().insertlane(m, e, l);
        }
        Some(m)
    } else {
        None
    };
    let z16 = b.func.dfg.constants.insert(vec![0u8; 16].into());
    let mut acc = b.ins().vconst(I16X8, z16);
    for l in 0..8u8 {
        let e = match mid {
            Some(m) => b.ins().extractlane(m, l),
            None => {
                let sl = if wrong_lane && l == 3 { l + 1 } else { l + base_off };
                b.ins().extractlane(src, sl)
            }
        };
        let w = if signed {
            b.ins().sextend(cranelift_codegen::ir::types::I16, e)
        } else {
            b.ins().uextend(cranelift_codegen::ir::types::I16, e)
        };
        acc = b.ins().insertlane(acc, w, l);
    }
    b.ins().return_(&[acc]);
    b.finalize(tcfg());
    func
}

fn has_op(func: &Function, op: Opcode) -> bool {
    func.layout.blocks().any(|b| {
        func.layout.block_insts(b).any(|i| {
            let InstructionData::Unary { opcode, .. } = func.dfg.insts[i] else {
                return false;
            };
            opcode == op
        })
    })
}

#[test]
fn folds_two_stage_uwiden_low_and_high() {
    let mut f = build_widen(false, false, true, false);
    assert_eq!(vwiden_id(&mut f), 1);
    assert!(has_op(&f, Opcode::UwidenLow));

    let mut f = build_widen(false, true, true, false);
    assert_eq!(vwiden_id(&mut f), 1);
    assert!(has_op(&f, Opcode::UwidenHigh));
}

#[test]
fn folds_direct_swiden_low() {
    let mut f = build_widen(true, false, false, false);
    assert_eq!(vwiden_id(&mut f), 1);
    assert!(has_op(&f, Opcode::SwidenLow));
}

#[test]
fn rejects_wrong_lane() {
    let mut f = build_widen(false, false, true, true);
    assert_eq!(vwiden_id(&mut f), 0);
}
