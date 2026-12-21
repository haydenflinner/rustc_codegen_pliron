use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{AbiParam, BlockArg, Function, InstBuilder, Signature, TrapCode};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::Configurable;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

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

/// Loop with a middle-block `i + 1 != n` exit (not in header or latch),
/// an in-loop bounds check `i < len -> trap`, and a plain `jump` latch.
/// Standard `bcheck` bails with `no counting iv`; `PLIRON_BCHECK_SCEV=1`
/// versions the loop and folds the check in the clone.
fn build_mid_exit_loop(undominated_latch: bool, cold_trap: bool) -> Function {
    let mut sig = Signature::new(CallConv::SystemV);
    sig.params.push(AbiParam::new(I64)); // n
    sig.params.push(AbiParam::new(I64)); // len
    sig.returns.push(AbiParam::new(I32));
    let mut func = Function::with_name_signature(Default::default(), sig);
    let mut fcx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut func, &mut fcx);

    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    let h = b.create_block();
    let ok = b.create_block();
    let mid = b.create_block();
    let latch = b.create_block();
    let alt_latch = b.create_block();
    let exit = b.create_block();
    let trap = b.create_block();

    b.switch_to_block(entry);
    let n = b.block_params(entry)[0];
    let len = b.block_params(entry)[1];
    let z64 = b.ins().iconst(I64, 0);
    let z32 = b.ins().iconst(I32, 0);
    b.ins().jump(h, &[BlockArg::from(z64), BlockArg::from(z32)]);

    b.switch_to_block(h);
    let i = b.append_block_param(h, I64);
    let acc = b.append_block_param(h, I32);
    let in_bounds = b.ins().icmp(IntCC::UnsignedLessThan, i, len);
    b.ins().brif(in_bounds, ok, &[], trap, &[]);

    b.switch_to_block(ok);
    let one32 = b.ins().iconst(I32, 1);
    let acc2 = b.ins().iadd(acc, one32);
    if undominated_latch {
        let odd = b.ins().band_imm_u(i, 1);
        b.ins().brif(odd, alt_latch, &[], mid, &[]);
    } else {
        b.ins().jump(mid, &[]);
    }

    b.switch_to_block(mid);
    let one64 = b.ins().iconst(I64, 1);
    let next = b.ins().iadd(i, one64);
    let keep = b.ins().icmp(IntCC::NotEqual, next, n);
    b.ins().brif(keep, latch, &[], exit, &[]);

    b.switch_to_block(latch);
    b.ins().jump(h, &[BlockArg::from(next), BlockArg::from(acc2)]);

    if undominated_latch {
        b.switch_to_block(alt_latch);
        let one64_b = b.ins().iconst(I64, 1);
        let next_b = b.ins().iadd(i, one64_b);
        b.ins().jump(h, &[BlockArg::from(next_b), BlockArg::from(acc2)]);
    }

    b.switch_to_block(exit);
    b.ins().return_(&[acc2]);

    b.switch_to_block(trap);
    b.ins().trap(TrapCode::user(1).unwrap());
    if cold_trap {
        b.func.layout.set_cold(trap);
    }

    b.seal_all_blocks();
    b.finalize(tcfg());
    func
}

#[test]
fn bcheck_scev_handles_mid_block_exit() {
    let mut f_off = build_mid_exit_loop(false, true);
    let mut an_off = pliron_clif_opt::pipeline::Analysis::default();
    let k_off = pliron_clif_opt::bcheck::run_with_scev(&mut f_off, &mut an_off, "mid", false, false);
    assert_eq!(k_off, 0, "baseline bcheck should not version mid-block exit");

    let mut f_on = build_mid_exit_loop(false, true);
    let mut an_on = pliron_clif_opt::pipeline::Analysis::default();
    let k_on = pliron_clif_opt::bcheck::run_with_scev(&mut f_on, &mut an_on, "mid", false, true);
    assert_eq!(k_on, 1, "PLIRON_BCHECK_SCEV should version mid-block exit:\n{f_on}");
    cranelift_codegen::verify_function(&f_on, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder())).unwrap();
}

#[test]
fn bcheck_scev_rejects_undominated_latch() {
    let mut f = build_mid_exit_loop(true, true);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let k = pliron_clif_opt::bcheck::run_with_scev(&mut f, &mut an, "undom", false, true);
    assert_eq!(k, 0);
}

#[test]
fn bcheck_scev_rejects_non_cold_only_check() {
    let mut f = build_mid_exit_loop(false, false);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let k = pliron_clif_opt::bcheck::run_with_scev(&mut f, &mut an, "noncold", false, true);
    assert_eq!(k, 0, "scev must not version loop with total_checks == 0:\n{f}");
}
