//! Regression tests for `x86_vconcat128` (`vinsertf128`) and `x86_vextract128`
//! (0-op low half / `vextractf128` high half) used by `PLIRON_SIMD_VHALVES`.

#![cfg(target_arch = "x86_64")]

use core::sync::atomic::Ordering;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
use cranelift_codegen::settings::{self, Configurable};

fn avx_isa() -> std::sync::Arc<dyn TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_avx2").unwrap();
    isa_b.finish(flags).unwrap()
}

fn compile_disasm(clif: &str) -> (Vec<u8>, String) {
    let isa = avx_isa();
    let func: Function = cranelift_reader::parse_functions(clif)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);
    let mut ctx = Context::for_function(func);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .expect("AVX 256-bit vhalves CLIF must compile");
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    let code = ctx.compiled_code().unwrap();
    let bytes = code.code_buffer().to_vec();
    let dis = code.vcode.as_deref().unwrap_or("").to_string();
    (bytes, dis)
}

#[test]
fn x86_vconcat128_and_vextract128_lower_directly() {
    let clif = r#"
function %vhalves(i64, i64, i64) system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64x2 notrap v0
    v4 = load.i64x2 notrap v1
    v5 = x86_vconcat128 v3, v4
    v6 = iadd.i64x4 v5, v5
    v7 = x86_vextract128 v6, 0
    v8 = x86_vextract128 v6, 1
    store notrap v7, v2
    store notrap v8, v2+16
    return
}
"#;
    let (_bytes, dis) = compile_disasm(clif);
    assert!(
        dis.contains("vinsertf128"),
        "x86_vconcat128 must lower to vinsertf128:\n{dis}"
    );
    assert!(
        dis.contains("vextractf128"),
        "x86_vextract128(_, 1) must lower to vextractf128:\n{dis}"
    );
    assert!(
        !dis.contains("vpextrq") && !dis.contains("vpinsrq") && !dis.contains("vinsertps"),
        "vhalves must not emit scalar lane extract/insert chains:\n{dis}"
    );
    // Only ONE vextractf128 (for imm=1); imm=0 is a 0-instruction low-half alias.
    let n_ext = dis.matches("vextractf128").count();
    assert_eq!(
        n_ext, 1,
        "expected exactly 1 vextractf128 (imm=0 must be 0-op alias), got {n_ext}:\n{dis}"
    );
}
