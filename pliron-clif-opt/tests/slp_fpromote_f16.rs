//! `PLIRON_SLP_FPROMOTE=1`: pack 4 adjacent `fpromote.f32(load.f16)` lanes
//! into `load.f16x4` + `fvpromote_f16.f32x4` (`fcvtl.4s, .4h` on AArch64 NEON),
//! enabling `fma.f32x4` (`fmla.4s`) on mixed-precision `f16 -> f32` matmul
//! inner loops (`matmul_entry_lhs_f16`).

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::FxHashSet;

fn run_slp_and_compile(clif: &str) -> (String, String) {
    if std::env::var_os("PLIRON_SLP_FPROMOTE").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_FPROMOTE", "1") };
    }
    let mut f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let n = pliron_clif_opt::slp::run(&mut f, &mut Analysis::default(), &FxHashSet::default(), true, false);
    let _ = n;
    let opt_clif = format!("{}", f.display());

    let mut fb = settings::builder();
    fb.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(fb))
        .unwrap();
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default())
        .unwrap_or_else(|e| panic!("compile failed: {e:?}\n{opt_clif}"));
    (opt_clif, ctx.compiled_code().unwrap().vcode.clone().unwrap())
}

#[test]
fn f16_fpromote_fma_packs_to_fcvtl_and_fmla() {
    let clif = "
function %f(i64, i64, f16) apple_aarch64 {
block0(v0: i64, v1: i64, v2: f16):
    v3 = fpromote.f32 v2
    v10 = load.f16 notrap v0
    v11 = load.f16 notrap v0+2
    v12 = load.f16 notrap v0+4
    v13 = load.f16 notrap v0+6
    v20 = fpromote.f32 v10
    v21 = fpromote.f32 v11
    v22 = fpromote.f32 v12
    v23 = fpromote.f32 v13
    v30 = load.f32 notrap v1
    v31 = load.f32 notrap v1+4
    v32 = load.f32 notrap v1+8
    v33 = load.f32 notrap v1+12
    v40 = fma v3, v20, v30
    v41 = fma v3, v21, v31
    v42 = fma v3, v22, v32
    v43 = fma v3, v23, v33
    store notrap v40, v1
    store notrap v41, v1+4
    store notrap v42, v1+8
    store notrap v43, v1+12
    return
}";
    let (opt, dis) = run_slp_and_compile(clif);
    assert!(
        opt.contains("fvpromote_f16"),
        "expected fvpromote_f16 after SLP:\n{opt}"
    );
    assert!(
        dis.contains("fcvtl") && dis.contains("fmla"),
        "expected fcvtl + fmla in disasm:\n{dis}"
    );
    assert!(
        !dis.contains("fmadd"),
        "unexpected scalar fmadd in disasm:\n{dis}"
    );
}

#[test]
fn f16_fpromote_noncontiguous_rejected() {
    let clif = "
function %f(i64, i64, f16) apple_aarch64 {
block0(v0: i64, v1: i64, v2: f16):
    v3 = fpromote.f32 v2
    v10 = load.f16 notrap v0
    v11 = load.f16 notrap v0+4
    v12 = load.f16 notrap v0+8
    v13 = load.f16 notrap v0+12
    v20 = fpromote.f32 v10
    v21 = fpromote.f32 v11
    v22 = fpromote.f32 v12
    v23 = fpromote.f32 v13
    v30 = load.f32 notrap v1
    v31 = load.f32 notrap v1+4
    v32 = load.f32 notrap v1+8
    v33 = load.f32 notrap v1+12
    v40 = fma v3, v20, v30
    v41 = fma v3, v21, v31
    v42 = fma v3, v22, v32
    v43 = fma v3, v23, v33
    store notrap v40, v1
    store notrap v41, v1+4
    store notrap v42, v1+8
    store notrap v43, v1+12
    return
}";
    let (opt, _dis) = run_slp_and_compile(clif);
    assert!(
        !opt.contains("fvpromote_f16"),
        "non-contiguous f16 loads must not emit fvpromote_f16:\n{opt}"
    );
}
