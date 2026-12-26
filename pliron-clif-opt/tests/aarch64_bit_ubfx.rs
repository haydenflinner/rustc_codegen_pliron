//! aarch64 `PLIRON_A64_BIT_UBFX=1`: `icmp ne (band x, 2^k), 0` (and its
//! `uextend`) materializes as a single `ubfx` instead of `tst; cset` / `and; cmp; cset`.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn count(asm: &str, mnem: &str) -> usize {
    asm.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

#[test]
fn icmp_band_bit_to_ubfx() {
    let val = std::env::var("PLIRON_A64_BIT_UBFX").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("icmp_band_bit_to_ubfx")
                .env("PLIRON_A64_BIT_UBFX", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_A64_BIT_UBFX={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let asm_i64 = compile(
        "
function %f64(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 32
    v2 = band v0, v1
    v10 = iconst.i64 0
    v3 = icmp ne v2, v10
    v4 = uextend.i64 v3
    return v4
}
",
    );
    let asm_i64_hi = compile(
        "
function %f64_hi(i64) -> i8 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 0x100000000
    v2 = band v1, v0
    v10 = iconst.i64 0
    v3 = icmp ne v2, v10
    return v3
}
",
    );
    let asm_i32 = compile(
        "
function %f32(i32) -> i32 apple_aarch64 {
block0(v0: i32):
    v1 = iconst.i32 16
    v2 = band v0, v1
    v10 = iconst.i32 0
    v3 = icmp.i32 ne v2, v10
    v4 = uextend.i32 v3
    return v4
}
",
    );
    // Negative: `eq` must not become bare `ubfx`.
    let asm_eq = compile(
        "
function %feq(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 32
    v2 = band v0, v1
    v10 = iconst.i64 0
    v3 = icmp eq v2, v10
    v4 = uextend.i64 v3
    return v4
}
",
    );
    // Negative: non-power-of-two mask must not become `ubfx`.
    let asm_nonpow2 = compile(
        "
function %fmask(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 48
    v2 = band v0, v1
    v10 = iconst.i64 0
    v3 = icmp ne v2, v10
    v4 = uextend.i64 v3
    return v4
}
",
    );

    if on {
        assert_eq!(count(&asm_i64, "ubfx"), 1, "expected ubfx:\n{asm_i64}");
        assert_eq!(count(&asm_i64, "cset"), 0, "unexpected cset:\n{asm_i64}");
        assert_eq!(count(&asm_i64_hi, "ubfx"), 1, "expected ubfx:\n{asm_i64_hi}");
        assert_eq!(count(&asm_i64_hi, "cset"), 0, "unexpected cset:\n{asm_i64_hi}");
        assert_eq!(count(&asm_i32, "ubfx"), 1, "expected ubfx:\n{asm_i32}");
        assert_eq!(count(&asm_i32, "cset"), 0, "unexpected cset:\n{asm_i32}");
    } else {
        assert_eq!(count(&asm_i64, "ubfx"), 0, "unexpected ubfx when off:\n{asm_i64}");
        assert_eq!(count(&asm_i64, "cset"), 1, "expected cset when off:\n{asm_i64}");
    }
    assert_eq!(count(&asm_eq, "ubfx"), 0, "eq must not emit ubfx:\n{asm_eq}");
    assert_eq!(count(&asm_nonpow2, "ubfx"), 0, "non-pow2 must not emit ubfx:\n{asm_nonpow2}");
}
