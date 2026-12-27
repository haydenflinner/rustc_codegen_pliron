//! `PLIRON_A64_MADD_1USE=1`: avoid folding a multi-use `imul` into `madd`,
//! keeping `1x mul + Nx add` instead of duplicating the multiply at every use
//! (e.g. `k * stride` in GEMM inner loops). Single-use `imul` still folds.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn words(clif: &str) -> Vec<u32> {
    if std::env::var_os("PLIRON_A64_MADD_1USE").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_MADD_1USE", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code()
        .unwrap()
        .buffer
        .data()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// On AArch64, `MADD` is `sf 00 11011 000 Rm 0 Ra Rn Rd`.
/// When `Ra == 31` (`xzr`/`wzr`), it is the `MUL` alias.
fn is_madd(w: u32) -> bool {
    (w & 0x7FE0_8000) == 0x1B00_0000
}

fn is_mul_alias(w: u32) -> bool {
    is_madd(w) && ((w >> 10) & 0x1F) == 31
}

fn is_non_mul_madd(w: u32) -> bool {
    is_madd(w) && ((w >> 10) & 0x1F) != 31
}

#[test]
fn multi_use_imul_stays_mul_plus_adds() {
    let w = words(
        "
function %f(i64, i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):
    v10 = imul v0, v1
    v11 = iadd v10, v2
    v12 = iadd v10, v3
    v13 = iadd v10, v4
    v14 = bxor v11, v12
    v15 = bxor v14, v13
    return v15
}",
    );
    let muls = w.iter().copied().filter(|&x| is_mul_alias(x)).count();
    let madds = w.iter().copied().filter(|&x| is_non_mul_madd(x)).count();
    assert_eq!(muls, 1, "expected 1 mul alias in {w:08x?}");
    assert_eq!(madds, 0, "expected 0 madds for multi-use imul in {w:08x?}");
}

#[test]
fn single_use_imul_still_folds_to_madd() {
    let w = words(
        "
function %f(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v10 = imul v0, v1
    v11 = iadd v10, v2
    return v11
}",
    );
    let madds = w.iter().copied().filter(|&x| is_non_mul_madd(x)).count();
    assert_eq!(madds, 1, "expected 1 madd for single-use imul in {w:08x?}");
}
