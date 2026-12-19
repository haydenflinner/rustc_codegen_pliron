//! AVX1-only (no AVX2) 256-bit `ymm` lowering regression tests.
//!
//! Functions annotated `#[target_feature(enable = "avx", enable = "fma")]`
//! (such as `rustfft`'s `avx64_butterflies.rs`) do NOT enable AVX2.
//! Verify that every 256-bit op emitted by `PLIRON_AVX1_YMM=1` lowers to a
//! valid AVX1 VEX.256 encoding when `has_avx=true, has_fma=true, has_avx2=false`,
//! with zero AVX2-only `vpxor`/`vpand`/`vpor`/`vperm2i128`/`vpbroadcastq`.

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

fn parse(clif: &str) -> Function {
    cranelift_reader::parse_functions(clif)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
}

static COMPILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn compile_avx1(clif: &str) -> Vec<u8> {
    let isa = avx1_fma_isa();
    let _g = COMPILE_LOCK.lock().unwrap();
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);
    let mut ctx = Context::for_function(parse(clif));
    ctx.compile(&*isa, &mut ControlPlane::default())
        .expect("AVX1+FMA 256-bit CLIF must compile without AVX2");
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    ctx.compiled_code().unwrap().code_buffer().to_vec()
}

/// Match VEX.256 (`C5`/`C4` with `L=1`) encoding any opcode in `ops`.
/// Note: 2-byte `C5` always implies map `0F`; 3-byte `C4` specifies `mmmmm` in `w[1] & 0x1F`.
fn has_vex256(code: &[u8], map: u8, ops: &[u8]) -> bool {
    let c5_ok = map == 1
        && code
            .windows(3)
            .any(|w| w[0] == 0xC5 && (w[1] & 0x04) != 0 && ops.contains(&w[2]));
    let c4_ok = code.windows(4).any(|w| {
        w[0] == 0xC4 && (w[1] & 0x1F) == map && (w[2] & 0x04) != 0 && ops.contains(&w[3])
    });
    c5_ok || c4_ok
}

#[test]
fn avx1_float_fneg_fabs_use_fp_bitwise() {
    let code = compile_avx1(
        "function %f(f64x4, f32x8) -> f64x4, f32x8 {
        block0(v0: f64x4, v1: f32x8):
            v2 = fneg v0
            v3 = fabs v2
            v4 = fneg v1
            v5 = fabs v4
            return v3, v5
        }",
    );
    // VEX.256 map 0F: vxorpd/vxorps (0x57), vandpd/vandps (0x54).
    assert!(has_vex256(&code, 1, &[0x57]), "expected vxorpd/vxorps ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0x54]), "expected vandpd/vandps ymm: {code:02x?}");
    // Must not emit AVX2 vpxor (0xEF) or vpand (0xDB).
    assert!(!has_vex256(&code, 1, &[0xEF, 0xDB]), "unexpected AVX2 vpxor/vpand: {code:02x?}");
}

#[test]
fn avx1_load_store_splat_f64x4_i64x4_f32x8_i32x8() {
    let code = compile_avx1(
        "function %f(i64, i64, f64, i64, f32, i32) -> f64x4 {
        block0(v0: i64, v1: i64, v2: f64, v3: i64, v4: f32, v5: i32):
            v6 = load.f64x4 notrap v0
            v7 = splat.f64x4 v2
            v8 = fadd v6, v7
            v9 = splat.i64x4 v3
            v10 = bitcast.f64x4 v9
            v11 = fsub v8, v10
            v12 = splat.f32x8 v4
            v13 = splat.i32x8 v5
            v14 = bitcast.f32x8 v13
            v15 = fadd v12, v14
            store.f32x8 notrap v15, v1
            store.f64x4 notrap v11, v0
            return v11
        }",
    );
    assert!(has_vex256(&code, 1, &[0x10]), "expected vmovups load ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0x11]), "expected vmovups store ymm: {code:02x?}");
}

#[test]
fn avx1_bitwise_select_and_shuffles() {
    let code = compile_avx1(
        "function %f(i64x4, i64x4, i64x4) -> i64x4 {
        block0(v0: i64x4, v1: i64x4, v2: i64x4):
            v3 = band v0, v1
            v4 = bor v3, v2
            v5 = bxor v4, v0
            v6 = bitselect v2, v5, v1
            v7 = x86_vperm2i128 v6, v0, 0x20
            v8 = x86_vshufpd_imm v7, v1, 0x05
            v9 = x86_vblendpd_imm v8, v2, 0x03
            return v9
        }",
    );
    // map 0F: vandpd (0x54), vorpd (0x56), vxorpd (0x57), vandnpd (0x55), vshufpd (0xC6).
    assert!(has_vex256(&code, 1, &[0x54]), "expected vandpd ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0x56]), "expected vorpd ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0x57]), "expected vxorpd ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0x55]), "expected vandnpd ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0xC6]), "expected vshufpd ymm: {code:02x?}");
    // map 0F3A: vperm2f128 (0x06), vblendpd (0x0D).
    assert!(has_vex256(&code, 3, &[0x06]), "expected vperm2f128 ymm: {code:02x?}");
    assert!(has_vex256(&code, 3, &[0x0D]), "expected vblendpd ymm: {code:02x?}");
    // Must not emit AVX2 vperm2i128 (map 0F3A, 0x46).
    assert!(!has_vex256(&code, 3, &[0x46]), "unexpected AVX2 vperm2i128: {code:02x?}");
}

#[test]
fn avx2_still_prefers_integer_ymm_ops() {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_avx2").unwrap();
    let isa = isa_b.finish(flags).unwrap();

    let clif = "function %f(i64x4, i64x4, i64x4) -> i64x4 {
        block0(v0: i64x4, v1: i64x4, v2: i64x4):
            v3 = band v0, v1
            v4 = bxor v3, v2
            v5 = x86_vperm2i128 v4, v0, 0x20
            return v5
        }";
    let _g = COMPILE_LOCK.lock().unwrap();
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);
    let mut ctx = Context::for_function(parse(clif));
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    let code = ctx.compiled_code().unwrap().code_buffer().to_vec();

    // Higher-priority AVX2 rules must win when has_avx2 is enabled.
    assert!(has_vex256(&code, 1, &[0xDB]), "expected AVX2 vpand ymm: {code:02x?}");
    assert!(has_vex256(&code, 1, &[0xEF]), "expected AVX2 vpxor ymm: {code:02x?}");
    assert!(has_vex256(&code, 3, &[0x46]), "expected AVX2 vperm2i128 ymm: {code:02x?}");
}
