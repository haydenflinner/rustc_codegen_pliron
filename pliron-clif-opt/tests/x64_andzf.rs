//! x86-64 `PLIRON_X64_ANDZF` (HD §2-1 / §5-2): when a 32/64-bit `band`
//! (including BMI1 `blsr`) is both tested against zero and used again in
//! the same block (e.g. Kernighan/parity loop `while (x &= x - 1) != 0`),
//! emit `blsr`/`and` directly as the ZF flag producer with
//! `produces_flags_opportunistic_def` instead of emitting a redundant
//! `test` (and dead `lea -1`) alongside it.
//!
//! Narrow `i8`/`i16` forms are excluded because widened `andl`/`blsrl`
//! can reflect dirty upper bits in ZF.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile_vcode(clif: &str, bmi1: bool) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let mut isa_b = cranelift_codegen::isa::lookup(t).unwrap();
    if bmi1 {
        isa_b.enable("has_bmi1").unwrap();
    }
    let isa = isa_b.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// HD §5-2 parity loop: `while x != 0 { p ^= 1; x &= x - 1; }`.
const PARITY_LOOP_I64: &str = "
function %parity(i64) -> i32 system_v {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = icmp ne v0, v1
    brif v2, block1, block3
block1:
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v4: i64, v5: i32):
    v6 = iconst.i64 1
    v7 = isub v4, v6
    v8 = band v4, v7
    v9 = iconst.i32 1
    v10 = bxor v5, v9
    v11 = icmp ne v8, v1
    brif v11, block2(v8, v10), block4(v10)
block3:
    v12 = iconst.i32 0
    return v12
block4(v13: i32):
    return v13
}
";

/// Single-use `band`: `(x & (x - 1)) == 0` should still use `testq`, not
/// materialize a discarded `blsrq`.
const IS_POW2_I64: &str = "
function %is_pow2(i64) -> i8 system_v {
block0(v0: i64):
    v1 = iconst.i64 1
    v2 = isub v0, v1
    v3 = band v0, v2
    v4 = iconst.i64 0
    v5 = icmp eq v3, v4
    return v5
}
";

/// Narrow `i8` `band` loop: must NOT use `andl`/`blsrl` ZF because upper
/// bits of the 32-bit register may be non-zero.
const NARROW_I8_LOOP: &str = "
function %narrow_i8(i8) -> i32 system_v {
block0(v0: i8):
    v1 = iconst.i8 0
    v2 = icmp ne v0, v1
    brif v2, block1, block3
block1:
    v3 = iconst.i32 0
    jump block2(v0, v3)
block2(v4: i8, v5: i32):
    v6 = iconst.i8 1
    v7 = isub v4, v6
    v8 = band v4, v7
    v9 = iconst.i32 1
    v10 = bxor v5, v9
    v11 = icmp ne v8, v1
    brif v11, block2(v8, v10), block4(v10)
block3:
    v12 = iconst.i32 0
    return v12
block4(v13: i32):
    return v13
}
";

fn child_run(flag: &str) {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .env("PLIRON_X64_ANDZF", flag)
        .arg("--exact")
        .arg("verify_inner")
        .arg("--nocapture")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "flag={flag} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn verify_inner() {
    // Only asserts when invoked via the subprocess wrapper (with explicit flag).
    let Ok(flag) = std::env::var("PLIRON_X64_ANDZF") else {
        return;
    };
    let on = flag == "1";

    let v_bmi = compile_vcode(PARITY_LOOP_I64, true);
    let v_base = compile_vcode(PARITY_LOOP_I64, false);
    let v_pow2 = compile_vcode(IS_POW2_I64, true);
    let v_i8 = compile_vcode(NARROW_I8_LOOP, true);

    if on {
        assert!(v_bmi.contains("blsrq"), "expected blsrq in:\n{v_bmi}");
        assert!(
            !v_bmi.contains("leaq    -1(") && !v_bmi.contains("leaq -1("),
            "expected dead lea eliminated in bmi1 parity loop:\n{v_bmi}"
        );
        // Exactly one testq in the whole function (the entry `v0 != 0` guard),
        // zero inside the loop body.
        let bmi_tests = v_bmi.matches("testq").count();
        assert_eq!(bmi_tests, 1, "expected only entry testq in bmi1 parity loop:\n{v_bmi}");

        let base_tests = v_base.matches("testq").count();
        assert_eq!(base_tests, 1, "expected only entry testq in baseline parity loop:\n{v_base}");

        // Single-use `(x & (x - 1)) == 0` stays on `testq`, never `blsrq`.
        assert!(v_pow2.contains("testq"), "single-use band must stay on testq:\n{v_pow2}");
        assert!(!v_pow2.contains("blsrq"), "single-use band must not emit blsrq:\n{v_pow2}");

        // Narrow i8 must NOT fuse into widened blsrl ZF: keep the 8-bit testb.
        assert!(
            v_i8.matches("testb").count() >= 2,
            "narrow i8 must keep its 8-bit testb (not fuse via blsrl ZF):\n{v_i8}"
        );
        eprintln!("=== BMI1 ===\n{v_bmi}\n=== BASE ===\n{v_base}");
    } else {
        assert!(
            v_bmi.matches("testq").count() >= 2,
            "expected redundant loop testq when PLIRON_X64_ANDZF=0:\n{v_bmi}"
        );
    }
}

#[test]
fn x64_andzf_flag_fusion() {
    child_run("1");
    child_run("0");
}
