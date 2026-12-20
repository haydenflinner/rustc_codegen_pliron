//! Regression tests for `PLIRON_X64_FMADDSUB=1`.
//!
//! Verifies that alternating `fma`/`fneg`/`fma`/`x86_vblendpd_imm` patterns
//! (rustfft complex multiplies) lower to VEX.256 `vfmaddsub213pd` (`0xA6`)
//! and `vfmsubadd213pd` (`0xA7`) when `PLIRON_X64_FMADDSUB=1` and
//! `has_avx && has_fma` are enabled, stay unfused by default, and never fold
//! when the operands disagree.

#![cfg(target_arch = "x86_64")]

use core::sync::atomic::Ordering;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
use cranelift_codegen::settings::{self, Configurable};

fn avx1_fma_isa() -> std::sync::Arc<dyn TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_fma").unwrap();
    isa_b.finish(flags).unwrap()
}

fn compile_avx1(clif: &str) -> Vec<u8> {
    let isa = avx1_fma_isa();
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);
    let func: Function = cranelift_reader::parse_functions(clif)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let mut ctx = Context::for_function(func);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .expect("AVX1+FMA fmaddsub CLIF must compile");
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    ctx.compiled_code().unwrap().code_buffer().to_vec()
}

fn has_vex256_0f38(code: &[u8], op: u8) -> bool {
    code.windows(4)
        .any(|w| w[0] == 0xC4 && (w[1] & 0x1F) == 2 && (w[2] & 0x04) != 0 && w[3] == op)
}

#[test]
fn x64_fmaddsub_modes() {
    if std::env::var_os("FMADDSUB_SUB").is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("x64_fmaddsub_modes")
                .arg("--nocapture")
                .env("FMADDSUB_SUB", "1")
                .env("PLIRON_X64_FMADDSUB", mode)
                .status()
                .unwrap();
            assert!(st.success(), "mode={mode} failed");
        }
        return;
    }
    let on = std::env::var("PLIRON_X64_FMADDSUB").as_deref() == Ok("1");

    // vfmaddsub213pd (even: a*b - c, odd: a*b + c)
    let c_addsub = compile_avx1(
        "function %f(f64x4, f64x4, f64x4) -> f64x4 {
        block0(v0: f64x4, v1: f64x4, v2: f64x4):
            v3 = fma v0, v1, v2
            v4 = bitcast.i64x4 little v3
            v5 = fneg v2
            v6 = fma v0, v1, v5
            v7 = bitcast.i64x4 little v6
            v8 = x86_vblendpd_imm v4, v7, 5
            v9 = bitcast.f64x4 little v8
            return v9
        }",
    );
    // vfmsubadd213pd (even: a*b + c, odd: a*b - c)
    let c_subadd = compile_avx1(
        "function %f(f64x4, f64x4, f64x4) -> f64x4 {
        block0(v0: f64x4, v1: f64x4, v2: f64x4):
            v3 = fneg v2
            v4 = fma v0, v1, v3
            v5 = bitcast.i64x4 little v4
            v6 = fma v0, v1, v2
            v7 = bitcast.i64x4 little v6
            v8 = x86_vblendpd_imm v5, v7, 5
            v9 = bitcast.f64x4 little v8
            return v9
        }",
    );
    // Negative: mismatched multiplicand must NOT fold.
    let c_mis = compile_avx1(
        "function %f(f64x4, f64x4, f64x4) -> f64x4 {
        block0(v0: f64x4, v1: f64x4, v2: f64x4):
            v3 = fma v0, v1, v2
            v4 = bitcast.i64x4 little v3
            v5 = fneg v2
            v6 = fma v1, v0, v5
            v7 = bitcast.i64x4 little v6
            v8 = x86_vblendpd_imm v4, v7, 5
            v9 = bitcast.f64x4 little v8
            return v9
        }",
    );

    if on {
        assert!(has_vex256_0f38(&c_addsub, 0xA6), "expected vfmaddsub213pd: {c_addsub:02x?}");
        assert!(has_vex256_0f38(&c_subadd, 0xA7), "expected vfmsubadd213pd: {c_subadd:02x?}");
    } else {
        assert!(!has_vex256_0f38(&c_addsub, 0xA6), "PLIRON_X64_FMADDSUB=0 must not emit vfmaddsub213pd");
        assert!(!has_vex256_0f38(&c_subadd, 0xA7), "PLIRON_X64_FMADDSUB=0 must not emit vfmsubadd213pd");
    }
    assert!(!has_vex256_0f38(&c_mis, 0xA6), "mismatched operands must not fold");
}
