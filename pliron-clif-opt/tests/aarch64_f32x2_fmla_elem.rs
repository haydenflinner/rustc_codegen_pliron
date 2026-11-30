//! The lane-indexed floating-point FMLA encoding is valid for both `.2s`
//! and `.4s` arrangements. The vendored aarch64 emitter once accepted only
//! `Size32x4`/`Size64x2` in `VecFmlaElem`; SLP-produced `f32x2` kernels
//! therefore hit `unreachable` during JIT compilation (burn autodiff
//! matmul kernels, 2026-11-29). Check the emitted bytes, not just a
//! successful compile.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn words(clif: &str) -> Vec<u32> {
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

#[test]
fn f32x2_lane_indexed_fmla_encodes() {
    let w = words(
        "
function %f(f32, f32x2, f32x2) -> f32x2 apple_aarch64 {
block0(v0: f32, v1: f32x2, v2: f32x2):
    v3 = splat.f32x2 v0
    v4 = fma v3, v1, v2
    return v4
}",
    );
    // `fmla vd.2s, vn.2s, vm.s[0]`: register fields vary with allocation,
    // but bits 31:21 and 15:10 are the opcode/index shape. llvm-mc encodes
    // `fmla v0.2s, v1.2s, v2.s[0]` as 0x0f821020.
    const MASK: u32 = 0xffe0_fc00;
    const FMLA_2S_LANE0: u32 = 0x0f82_1020 & MASK;
    assert!(
        w.iter().any(|x| x & MASK == FMLA_2S_LANE0),
        "no lane-indexed `fmla .2s` encoding in {w:08x?}"
    );
}
