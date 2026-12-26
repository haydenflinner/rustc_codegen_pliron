//! `PLIRON_BAND_EQ_BIT=1`: canonicalize `(x & m) == m` / `(x & m) != m` to
//! `(x & m) != 0` / `(x & m) == 0` when `m` is a single bit (`2^k` or
//! `1 << b`). The knob is read once per process, so each test passes it via
//! subprocess env or runs with `=1` / `=0`.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_with(clif: &str, opt: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", opt).unwrap();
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
fn band_eq_pow2_and_shl1() {
    let val = std::env::var("PLIRON_BAND_EQ_BIT").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("band_eq_pow2_and_shl1")
                .env("PLIRON_BAND_EQ_BIT", mode)
                .env("PLIRON_TBZ_SHL1", "1")
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_BAND_EQ_BIT={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    // 1. (x & 0x20) == 0x20 -> tbnz (not and; cmp; b.eq)
    let asm_pow2_eq = compile_with(
        "
function %f(i32) -> i64 apple_aarch64 {
block0(v0: i32):
    v1 = iconst.i32 32
    v2 = band v0, v1
    v3 = icmp eq v2, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i64 11
    return v4
block2:
    v5 = iconst.i64 22
    return v5
}
",
        "speed",
    );

    // 2. (x & 0x4) != 0x4 -> tbz (not and; cmp; b.ne)
    let asm_pow2_ne = compile_with(
        "
function %g(i32) -> i64 apple_aarch64 {
block0(v0: i32):
    v1 = iconst.i32 4
    v2 = band v0, v1
    v3 = icmp ne v2, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i64 11
    return v4
block2:
    v5 = iconst.i64 22
    return v5
}
",
        "speed",
    );

    // 3. (x & (1 << b)) != (1 << b) -> lsr; tbz (with PLIRON_TBZ_SHL1)
    let asm_shl1_ne = compile_with(
        "
function %h(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = ishl v2, v1
    v4 = band v0, v3
    v5 = icmp ne v4, v3
    brif v5, block1, block2
block1:
    v6 = iconst.i64 11
    return v6
block2:
    v7 = iconst.i64 22
    return v7
}
",
        "speed",
    );

    if on {
        assert_eq!(count(&asm_pow2_eq, "tbnz"), 1, "expected tbnz:\n{asm_pow2_eq}");
        assert_eq!(count(&asm_pow2_eq, "and"), 0, "unexpected and:\n{asm_pow2_eq}");
        assert_eq!(count(&asm_pow2_ne, "tbz"), 1, "expected tbz:\n{asm_pow2_ne}");
        assert_eq!(count(&asm_pow2_ne, "and"), 0, "unexpected and:\n{asm_pow2_ne}");
        assert_eq!(count(&asm_shl1_ne, "tbz"), 1, "expected tbz:\n{asm_shl1_ne}");
        assert_eq!(count(&asm_shl1_ne, "lsl"), 0, "unexpected lsl:\n{asm_shl1_ne}");
    } else {
        assert_eq!(count(&asm_pow2_eq, "and"), 1, "expected baseline and:\n{asm_pow2_eq}");
        assert_eq!(count(&asm_pow2_ne, "and"), 1, "expected baseline and:\n{asm_pow2_ne}");
        assert_eq!(count(&asm_shl1_ne, "lsl"), 1, "expected baseline lsl:\n{asm_shl1_ne}");
    }

    // 4. Negative check: non-power-of-two mask (0x6) must NOT rewrite!
    let asm_neg = compile_with(
        "
function %neg(i32) -> i64 apple_aarch64 {
block0(v0: i32):
    v1 = iconst.i32 6
    v2 = band v0, v1
    v3 = icmp eq v2, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i64 11
    return v4
block2:
    v5 = iconst.i64 22
    return v5
}
",
        "speed",
    );
    assert_eq!(count(&asm_neg, "tbnz"), 0, "must not rewrite 0x6:\n{asm_neg}");
    assert_eq!(count(&asm_neg, "and"), 1, "must keep and for 0x6:\n{asm_neg}");
}
