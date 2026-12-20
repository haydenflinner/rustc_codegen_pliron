//! AArch64 vector codegen regressions from `fft_f64` (`rustfft::NeonRadix4`):
//! - indexed `fmul` (`VecFmulElem`) from `splat`, `splat(extractlane)`, and
//!   broadcast `shuffle`
//! - indexed `fmla` (`VecFmlaElem`) directly from `splat(extractlane)`
//! - `insertlane` double-overwrite eliding the zero-vector `mov.16b` init,
//!   and lane-swap (`v[1], v[0]`) lowering to `ext`
//! - `PLIRON_IVSR_INV=1` strength-reducing a multi-term invariant base with a
//!   power-of-two stride and a 16-byte offset pair into a running pointer IV.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{AbiParam, Function, InstBuilder, MachMemFlags};
use cranelift_codegen::isa::{self, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use pliron_clif_opt::pipeline::Analysis;
use std::sync::Arc;
use target_lexicon::Triple;

fn aarch64_isa() -> Arc<dyn isa::TargetIsa> {
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(flag_builder);
    let triple: Triple = "aarch64-apple-darwin".parse().unwrap();
    isa::lookup(triple).unwrap().finish(flags).unwrap()
}

fn tcfg() -> TargetFrontendConfig {
    aarch64_isa().frontend_config()
}

fn compile_text(func: Function) -> String {
    let isa = aarch64_isa();
    let mut ctx = Context::for_function(func);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut Default::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn fmul_and_fmla_elem_f64x2_from_splat_extractlane() {
    let mut func = Function::new();
    func.signature.params.push(AbiParam::new(types::F64X2));
    func.signature.params.push(AbiParam::new(types::F64X2));
    func.signature.returns.push(AbiParam::new(types::F64X2));

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let data = b.block_params(entry)[0];
        let tw = b.block_params(entry)[1];

        let t0 = b.ins().extractlane(tw, 0);
        let t1 = b.ins().extractlane(tw, 1);
        let s0 = b.ins().splat(types::F64X2, t0);
        let s1 = b.ins().splat(types::F64X2, t1);
        let prod = b.ins().fmul(data, s0);
        let acc = b.ins().fma(data, s1, prod);
        b.ins().return_(&[acc]);
        b.seal_all_blocks();
        b.finalize(tcfg());
    }

    let text = compile_text(func);
    assert!(
        text.contains("fmul ") && text.contains(".2d, ") && text.contains(".d[0]"),
        "expected indexed fmul.2d ...[0], got:\n{text}"
    );
    assert!(
        text.contains("fmla ") && text.contains(".2d, ") && text.contains(".d[1]"),
        "expected indexed fmla.2d ...[1], got:\n{text}"
    );
    assert!(
        !text.contains("dup "),
        "unexpected dup before indexed fmul/fmla:\n{text}"
    );
}

#[test]
fn fmul_elem_f32x4_from_shuffle_and_splat() {
    let mut func = Function::new();
    func.signature.params.push(AbiParam::new(types::F32X4));
    func.signature.params.push(AbiParam::new(types::F32X4));
    func.signature.params.push(AbiParam::new(types::F32));
    func.signature.returns.push(AbiParam::new(types::F32X4));

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let a = b.block_params(entry)[0];
        let x = b.block_params(entry)[1];
        let s = b.block_params(entry)[2];

        let sp = b.ins().splat(types::F32X4, s);
        let p0 = b.ins().fmul(a, sp);
        let t1 = b.ins().extractlane(x, 2);
        let s1 = b.ins().splat(types::F32X4, t1);
        let p1 = b.ins().fmul(p0, s1);
        b.ins().return_(&[p1]);
        b.seal_all_blocks();
        b.finalize(tcfg());
    }

    let text = compile_text(func);
    assert!(
        text.contains("fmul ") && text.contains(".s[0]") && text.contains(".s[2]"),
        "expected indexed fmul.4s ...[0] and ...[2], got:\n{text}"
    );
}

#[test]
fn insertlane_f64x2_rotate90_and_swap() {
    // Rotate90: vcombine_f64(-v[1], v[0]) — must not copy a zero vector first.
    let mut func = Function::new();
    func.signature.params.push(AbiParam::new(types::F64X2));
    func.signature.returns.push(AbiParam::new(types::F64X2));
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let v = b.block_params(entry)[0];
        let z0 = b.ins().f64const(0.0);
        let zero = b.ins().splat(types::F64X2, z0);
        let l1 = b.ins().extractlane(v, 1);
        let nl1 = b.ins().fneg(l1);
        let l0 = b.ins().extractlane(v, 0);
        let r0 = b.ins().insertlane(zero, nl1, 0);
        let r1 = b.ins().insertlane(r0, l0, 1);
        b.ins().return_(&[r1]);
        b.seal_all_blocks();
        b.finalize(tcfg());
    }
    let text = compile_text(func);
    assert!(
        !text.contains("movi ") && !text.contains("fmov v"),
        "expected no zero-vector init for overwritten f64x2, got:\n{text}"
    );

    // Swap: vcombine_f64(v[1], v[0]) — must lower to a single `ext`.
    let mut func2 = Function::new();
    func2.signature.params.push(AbiParam::new(types::F64X2));
    func2.signature.returns.push(AbiParam::new(types::F64X2));
    let mut fb_ctx2 = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut func2, &mut fb_ctx2);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let v = b.block_params(entry)[0];
        let z0 = b.ins().f64const(0.0);
        let zero = b.ins().splat(types::F64X2, z0);
        let l1 = b.ins().extractlane(v, 1);
        let l0 = b.ins().extractlane(v, 0);
        let r0 = b.ins().insertlane(zero, l1, 0);
        let r1 = b.ins().insertlane(r0, l0, 1);
        b.ins().return_(&[r1]);
        b.seal_all_blocks();
        b.finalize(tcfg());
    }
    let text2 = compile_text(func2);
    assert!(
        text2.contains("ext "),
        "expected ext.16b for f64x2 lane swap, got:\n{text2}"
    );
}

#[test]
fn ivsr_inv_multi_term_base_pow2_pair() {
    if std::env::var("PLIRON_IVSR_INV").as_deref() != Ok("1") {
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "ivsr_inv_multi_term_base_pow2_pair", "--nocapture"])
            .env("PLIRON_IVSR_INV", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    // Loop reading base + ((off + 2*i) << 4) and base + ((off + 2*i + 1) << 4).
    let mut func = Function::new();
    func.signature.params.push(AbiParam::new(types::I64)); // base
    func.signature.params.push(AbiParam::new(types::I64)); // off
    func.signature.params.push(AbiParam::new(types::I64)); // n
    func.signature.returns.push(AbiParam::new(types::F64X2));

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut func, &mut fb_ctx);
        let entry = b.create_block();
        let hdr = b.create_block();
        let exit = b.create_block();
        b.append_block_params_for_function_params(entry);
        let iv = b.append_block_param(hdr, types::I64);
        let acc = b.append_block_param(hdr, types::F64X2);

        b.switch_to_block(entry);
        let base = b.block_params(entry)[0];
        let off = b.block_params(entry)[1];
        let n = b.block_params(entry)[2];
        let z = b.ins().iconst(types::I64, 0);
        let zf = b.ins().f64const(0.0);
        let zv = b.ins().splat(types::F64X2, zf);
        b.ins().jump(hdr, &[z.into(), zv.into()]);

        b.switch_to_block(hdr);
        let i2 = b.ins().ishl_imm_u(iv, 1);
        let idx0 = b.ins().iadd(off, i2);
        let byte0 = b.ins().ishl_imm_u(idx0, 4);
        let addr0 = b.ins().iadd(base, byte0);
        let v0 = b.ins().load(types::F64X2, MachMemFlags::new(), addr0, 0);

        let idx1 = b.ins().iadd_imm_u(idx0, 1);
        let byte1 = b.ins().ishl_imm_u(idx1, 4);
        let addr1 = b.ins().iadd(base, byte1);
        let v1 = b.ins().load(types::F64X2, MachMemFlags::new(), addr1, 0);

        let sum = b.ins().fadd(v0, v1);
        let nacc = b.ins().fadd(acc, sum);
        let niv = b.ins().iadd_imm_u(iv, 1);
        let cond = b.ins().icmp(
            cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThan,
            niv,
            n,
        );
        b.ins().brif(cond, hdr, &[niv.into(), nacc.into()], exit, &[nacc.into()]);

        b.switch_to_block(exit);
        let ret = b.append_block_param(exit, types::F64X2);
        b.ins().return_(&[ret]);
        b.seal_all_blocks();
        b.finalize(tcfg());
    }

    let n = pliron_clif_opt::ivsr::run(&mut func, &mut Analysis::default());
    assert_eq!(n, 2, "expected both paired addresses rewritten, got {n}:\n{func}");
    assert_eq!(
        func.dfg.block_params(func.layout.blocks().nth(1).unwrap()).len(),
        3,
        "expected pointer IV added to loop header:\n{func}"
    );
}
