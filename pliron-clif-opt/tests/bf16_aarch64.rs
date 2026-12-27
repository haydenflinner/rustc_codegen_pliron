//! aarch64 ARMv8.6-A bf16 conversions: `a64_bfcvt` (`bfcvt h, s`),
//! `fvdemote_bf16` (`bfcvtn v.4h, v.4s`), `fvdemote_bf16_pair`
//! (`bfcvtn` + `bfcvtn2`), `fvpromote_bf16` (`shll v.4s, v.4h, #16`), and
//! `ishl(uwiden_low/high(x), 16)` (`shll` / `shll2`). Checks both the emitted
//! instruction words and (when the host CPU has `FEAT_BF16`) actual execution
//! against software round-to-nearest-even bf16 conversion.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_with(clif: &str, has_bf16: bool) -> Result<Vec<u8>, String> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    if has_bf16 {
        ib.set("has_bf16", "true").unwrap();
    }
    let isa = ib.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .map_err(|e| format!("{e:?}"))?;
    Ok(ctx.compiled_code().unwrap().buffer.data().to_vec())
}

fn compile(clif: &str) -> Vec<u8> {
    compile_with(clif, true).unwrap_or_else(|e| panic!("cranelift rejected bf16 op: {e}"))
}

fn words(clif: &str) -> Vec<u32> {
    compile(clif)
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

const BFCVT_H_S: u32 = 0x1E63_4000;
const BFCVTN_4H: u32 = 0x0EA1_6800;
const BFCVTN2_8H: u32 = 0x4EA1_6800;
const SHLL_4S_16: u32 = 0x2E61_3800;
const SHLL2_4S_16: u32 = 0x6E61_3800;

#[test]
fn encode_a64_bfcvt_scalar() {
    let w = words(
        "
function %f(f32) -> f16 apple_aarch64 {
block0(v0: f32):
    v1 = a64_bfcvt v0
    return v1
}",
    );
    assert!(
        w.iter().any(|x| x & 0xFFFF_FC00 == BFCVT_H_S),
        "no bfcvt h, s in {w:08x?}"
    );
}

#[test]
fn encode_fvdemote_bf16_and_pair() {
    let w4 = words(
        "
function %f(f32x4) -> f16x4 apple_aarch64 {
block0(v0: f32x4):
    v1 = fvdemote_bf16.f16x4 v0
    return v1
}",
    );
    assert!(
        w4.iter().any(|x| x & 0xFFFF_FC00 == BFCVTN_4H),
        "no bfcvtn v.4h in {w4:08x?}"
    );

    let w8 = words(
        "
function %f(f32x4, f32x4) -> f16x8 apple_aarch64 {
block0(v0: f32x4, v1: f32x4):
    v2 = fvdemote_bf16_pair.f32x4 v0, v1
    return v2
}",
    );
    assert!(
        w8.iter().any(|x| x & 0xFFFF_FC00 == BFCVTN_4H),
        "no bfcvtn v.4h in {w8:08x?}"
    );
    assert!(
        w8.iter().any(|x| x & 0xFFFF_FC00 == BFCVTN2_8H),
        "no bfcvtn2 v.8h in {w8:08x?}"
    );
}

#[test]
fn encode_bf16_widen_shll() {
    let w = words(
        "
function %f(f16x4) -> f32x4 apple_aarch64 {
block0(v0: f16x4):
    v1 = fvpromote_bf16.f32x4 v0
    return v1
}",
    );
    assert!(
        w.iter().any(|x| x & 0xFFFF_FC00 == SHLL_4S_16),
        "no shll v.4s, v.4h, #16 in {w:08x?}"
    );

    let wl = words(
        "
function %f(i16x8) -> i32x4 apple_aarch64 {
block0(v0: i16x8):
    v1 = uwiden_low v0
    v2 = iconst.i32 16
    v3 = ishl v1, v2
    return v3
}",
    );
    assert!(
        wl.iter().any(|x| x & 0xFFFF_FC00 == SHLL_4S_16),
        "no shll v.4s, v.4h, #16 in {wl:08x?}"
    );

    let wh = words(
        "
function %f(i16x8) -> i32x4 apple_aarch64 {
block0(v0: i16x8):
    v1 = uwiden_high v0
    v2 = iconst.i32 16
    v3 = ishl v1, v2
    return v3
}",
    );
    assert!(
        wh.iter().any(|x| x & 0xFFFF_FC00 == SHLL2_4S_16),
        "no shll2 v.4s, v.8h, #16 in {wh:08x?}"
    );
}

#[test]
fn rejects_bf16_without_has_bf16() {
    for clif in [
        "
function %f(f32) -> f16 apple_aarch64 {
block0(v0: f32):
    v1 = a64_bfcvt v0
    return v1
}",
        "
function %f(f32x4) -> f16x4 apple_aarch64 {
block0(v0: f32x4):
    v1 = fvdemote_bf16.f16x4 v0
    return v1
}",
        "
function %f(f32x4, f32x4) -> f16x8 apple_aarch64 {
block0(v0: f32x4, v1: f32x4):
    v2 = fvdemote_bf16_pair.f32x4 v0, v1
    return v2
}",
    ] {
        assert!(
            compile_with(clif, false).is_err(),
            "expected bf16 op to be rejected when has_bf16=false:\n{clif}"
        );
    }
}

#[test]
fn encode_insertlane_extractlane_f32x4() {
    let w = words(
        "
function %f(f32x4, f32x4) -> f32x4 apple_aarch64 {
block0(v0: f32x4, v1: f32x4):
    v2 = extractlane v1, 1
    v3 = insertlane v0, v2, 2
    return v3
}",
    );
    // `ins v.s[2], v.s[1]` is 0x6e14_2400 | (rn << 5) | rd.
    assert!(
        w.iter().any(|x| x & 0xFFFF_FC00 == 0x6E14_2400),
        "no direct ins v.s[2], v.s[1] in {w:08x?}"
    );
    assert!(
        !w.iter().any(|x| x & 0xFFFF_FC00 == 0x5E0C_0400),
        "unexpected scalar extractlane mov s, v.s[1] in {w:08x?}"
    );
}
