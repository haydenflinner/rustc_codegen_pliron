//! Regression test for `PLIRON_SLP_W256=1`: on x86-64 AVX2
//! (`X64_WIDE_VECTOR_BITS >= 256`), pack 8 adjacent `f32` `fma` stores into a
//! single 256-bit `fma.f32x8` (`vfmadd213ps ymm`) instead of two 128-bit
//! `fma.f32x4`s (`matmul_entry_lhs_f32`).
//!
//! `PLIRON_SLP_W256` is cached in an `EnvMemo`, so this lives in its own test
//! binary.

use std::sync::atomic::Ordering::Relaxed;

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use pliron_clif_opt::pipeline::{Analysis, X64_WIDE_VECTOR_BITS};
use pliron_clif_opt::slp;
use rustc_hash::FxHashSet;

fn verify(f: &Function) {
    let flags = settings::Flags::new(settings::builder());
    cranelift_codegen::verify_function(f, &flags).unwrap_or_else(|e| {
        panic!("verifier failed: {e}\n{f}");
    });
}

#[test]
fn packs_8_f32_fma_lanes_into_f32x8_when_enabled() {
    if std::env::var_os("PLIRON_SLP_W256").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_W256", "1") };
    }
    let want_w256 = std::env::var("PLIRON_SLP_W256").as_deref() == Ok("1");
    X64_WIDE_VECTOR_BITS.store(256, Relaxed);

    let clif = "
function %f(i64, i64, i64) system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.f32 notrap v0
    v10 = load.f32 notrap v1
    v11 = load.f32 notrap v1+4
    v12 = load.f32 notrap v1+8
    v13 = load.f32 notrap v1+12
    v14 = load.f32 notrap v1+16
    v15 = load.f32 notrap v1+20
    v16 = load.f32 notrap v1+24
    v17 = load.f32 notrap v1+28
    v20 = load.f32 notrap v2
    v21 = load.f32 notrap v2+4
    v22 = load.f32 notrap v2+8
    v23 = load.f32 notrap v2+12
    v24 = load.f32 notrap v2+16
    v25 = load.f32 notrap v2+20
    v26 = load.f32 notrap v2+24
    v27 = load.f32 notrap v2+28
    v30 = fma v3, v10, v20
    v31 = fma v3, v11, v21
    v32 = fma v3, v12, v22
    v33 = fma v3, v13, v23
    v34 = fma v3, v14, v24
    v35 = fma v3, v15, v25
    v36 = fma v3, v16, v26
    v37 = fma v3, v17, v27
    store notrap v30, v2
    store notrap v31, v2+4
    store notrap v32, v2+8
    store notrap v33, v2+12
    store notrap v34, v2+16
    store notrap v35, v2+20
    store notrap v36, v2+24
    store notrap v37, v2+28
    return
}";
    let mut f = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let n = slp::run_stores_with_fpromote(&mut f, &mut an, &na, true, true, false);
    verify(&f);
    let text = format!("{f}");
    assert!(n > 0, "expected SLP to pack:\n{text}");
    if want_w256 {
        assert!(
            text.contains("load.f32x8") && text.contains("splat.f32x8"),
            "expected native f32x8 pack:\n{text}"
        );
        assert!(
            !text.contains("load.f32x4"),
            "did not expect fallback f32x4 pack:\n{text}"
        );
    } else {
        assert!(
            text.contains("load.f32x4") && !text.contains("load.f32x8"),
            "expected 128-bit f32x4 with PLIRON_SLP_W256=0:\n{text}"
        );
    }
}
