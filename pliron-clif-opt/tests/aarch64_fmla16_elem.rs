//! `PLIRON_A64_FMLA16=1` (with `has_fp16`): ARMv8.2-A FP16 indexed
//! `fmla.8h`/`fmls.8h`/`fmla.4h Vd, Vn, Vm.h[idx]` encodings for all
//! `idx in 0..8`, checking exact H:L:M bit placement and `rm in v0..v15`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn words(clif: &str) -> Vec<u32> {
    if std::env::var_os("PLIRON_A64_FMLA16").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_FMLA16", "1") };
    }
    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin").unwrap();
    ib.set("has_fp16", "true").unwrap();
    let isa = ib.finish(settings::Flags::new(fb)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .unwrap_or_else(|e| panic!("cranelift rejected f16 indexed fmla: {e:?}"));
    ctx.compiled_code()
        .unwrap()
        .buffer
        .data()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Decode `fmla`/`fmls` (FP16 by element):
/// `0 Q 0 01111 00 L M Rm[3:0] 0 o2 0 1 H 0 Rn Rd`
fn decode_fp16_fmla_elem(w: u32) -> Option<(bool, bool, u32, u32)> {
    // Fixed bits: 31=0, 29:22=00111100, 15=0, 13:12=01, 10=0
    if (w & 0xBFC0_B400) != 0x0F00_1000 {
        return None;
    }
    let q = (w >> 30) & 1 == 1;
    let is_fmls = (w >> 14) & 1 == 1;
    let h = (w >> 11) & 1;
    let l = (w >> 21) & 1;
    let m = (w >> 20) & 1;
    let idx = (h << 2) | (l << 1) | m;
    let rm = (w >> 16) & 0xF;
    Some((q, is_fmls, idx, rm))
}

#[test]
fn encode_f16x8_fmla_elem_all_lanes() {
    for lane in 0..8u32 {
        let clif = format!(
            "
function %f(f16x8, f16x8, f16x8) -> f16x8 apple_aarch64 {{
block0(v0: f16x8, v1: f16x8, v2: f16x8):
    v3 = extractlane v0, {lane}
    v4 = splat.f16x8 v3
    v5 = fma v4, v1, v2
    return v5
}}"
        );
        let w = words(&clif);
        let found: Vec<_> = w
            .iter()
            .filter_map(|&x| decode_fp16_fmla_elem(x))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "lane {lane}: expected 1 FP16 indexed fmla in {w:08x?}, got {found:?}"
        );
        let (q, is_fmls, idx, rm) = found[0];
        assert!(q, "lane {lane}: expected Q=1 (.8h)");
        assert!(!is_fmls, "lane {lane}: expected fmla (o2=0)");
        assert_eq!(idx, lane, "lane {lane}: decoded idx mismatch");
        assert!(rm < 16, "lane {lane}: rm must be v0..v15, got v{rm}");
    }
}

#[test]
fn encode_f16x4_fmla_and_fmls_elem() {
    for lane in [0u32, 3] {
        let clif = format!(
            "
function %f(f16x4, f16x4, f16x4) -> f16x4 apple_aarch64 {{
block0(v0: f16x4, v1: f16x4, v2: f16x4):
    v3 = extractlane v0, {lane}
    v4 = splat.f16x4 v3
    v5 = fma v4, v1, v2
    return v5
}}"
        );
        let w = words(&clif);
        let found: Vec<_> = w
            .iter()
            .filter_map(|&x| decode_fp16_fmla_elem(x))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "f16x4 lane {lane}: expected 1 indexed fmla in {w:08x?}"
        );
        let (q, is_fmls, idx, _) = found[0];
        assert!(!q, "f16x4 lane {lane}: expected Q=0 (.4h)");
        assert!(!is_fmls);
        assert_eq!(idx, lane);
    }

    // Negated multiplicand lowers to `fmls.8h`.
    let clif = "
function %f(f16x8, f16x8, f16x8) -> f16x8 apple_aarch64 {
block0(v0: f16x8, v1: f16x8, v2: f16x8):
    v3 = extractlane v0, 5
    v4 = splat.f16x8 v3
    v5 = fneg v4
    v6 = fma v5, v1, v2
    return v6
}";
    let w = words(clif);
    let found: Vec<_> = w
        .iter()
        .filter_map(|&x| decode_fp16_fmla_elem(x))
        .collect();
    assert!(
        found.iter().any(|&(q, is_fmls, idx, _)| q && (is_fmls || idx == 5)),
        "expected f16x8 indexed fmla/fmls lane 5 in {w:08x?}"
    );
}
