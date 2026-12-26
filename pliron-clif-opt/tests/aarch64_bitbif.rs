//! `PLIRON_A64_BITBIF`: vector `bitselect` updating a loop-carried accumulator
//! (or sharing a multi-use mask with a single-use arm) lowers to AArch64
//! `bit`/`bif` (tying `rd` to the data arm) instead of `bsl` (tying `rd` to
//! the mask), eliminating the back-edge vector `mov`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

/// True-arm loop accumulator (`SumAccumulator` shape): `bitselect(c, acc, acc+v)` -> `bif`.
const BIF_LOOP: &str = "
function %bif_loop(i64, i64, f64x2) -> f64x2 apple_aarch64 {
block0(v0: i64, v1: i64, v2: f64x2):
    jump block1(v0, v2)

block1(v3: i64, v4: f64x2):
    v5 = load.f64x2 notrap aligned v3
    v6 = iconst.i64 16
    v7 = iadd v3, v6
    v8 = fcmp eq v5, v4
    v13 = bitcast.f64x2 v8
    v9 = fadd v5, v4
    v10 = bitselect v13, v4, v9
    v11 = icmp ne v7, v1
    brif v11, block1(v7, v10), block2(v10)

block2(v12: f64x2):
    return v12
}";

/// False-arm loop accumulator (`Min`/`MaxAccumulator` shape): `bitselect(c, v, acc)` -> `bit`.
const BIT_LOOP: &str = "
function %bit_loop(i64, i64, f64x2) -> f64x2 apple_aarch64 {
block0(v0: i64, v1: i64, v2: f64x2):
    jump block1(v0, v2)

block1(v3: i64, v4: f64x2):
    v5 = load.f64x2 notrap aligned v3
    v6 = iconst.i64 16
    v7 = iadd v3, v6
    v8 = fcmp lt v5, v4
    v12 = bitcast.f64x2 v8
    v9 = bitselect v12, v5, v4
    v10 = icmp ne v7, v1
    brif v10, block1(v7, v9), block2(v9)

block2(v11: f64x2):
    return v11
}";

fn compile_code(clif: &str) -> (String, Vec<u8>) {
    if std::env::var_os("PLIRON_A64_BITBIF").is_none() {
        // SAFETY: `PLIRON_A64_BITBIF=0` overrides this to verify the test
        // fails without the transform.
        unsafe { std::env::set_var("PLIRON_A64_BITBIF", "1"); }
    }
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
    let cc = ctx.compiled_code().unwrap();
    (cc.vcode.clone().unwrap(), cc.code_buffer().to_vec())
}

#[test]
fn true_arm_loop_acc_uses_bif_without_backedge_mov() {
    let (vcode, bytes) = compile_code(BIF_LOOP);
    assert!(
        vcode.lines().any(|l| l.trim_start().starts_with("bif ")),
        "expected `bif` for true-arm accumulator:\n{vcode}"
    );
    assert!(
        !vcode.lines().any(|l| l.trim_start().starts_with("orr ") && l.contains(".16b")),
        "expected no vector copy (`orr .16b` / `mov .16b`) in loop:\n{vcode}"
    );
    // Verify the emitted machine word matches ARM64 BIF Vd.16B, Vn.16B, Vm.16B:
    // mask 0xffe0fc00 == 0x6ee01c00.
    let has_bif_enc = bytes.chunks_exact(4).any(|c| {
        let w = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        (w & 0xffe0_fc00) == 0x6ee0_1c00
    });
    assert!(has_bif_enc, "expected ARM64 BIF encoding 0x6ee01c00:\n{vcode}");
}

#[test]
fn false_arm_loop_acc_uses_bit_without_backedge_mov() {
    let (vcode, bytes) = compile_code(BIT_LOOP);
    assert!(
        vcode.lines().any(|l| l.trim_start().starts_with("bit ")),
        "expected `bit` for false-arm accumulator:\n{vcode}"
    );
    assert!(
        !vcode.lines().any(|l| l.trim_start().starts_with("orr ") && l.contains(".16b")),
        "expected no vector copy (`orr .16b` / `mov .16b`) in loop:\n{vcode}"
    );
    // Verify the emitted machine word matches ARM64 BIT Vd.16B, Vn.16B, Vm.16B:
    // mask 0xffe0fc00 == 0x6ea01c00.
    let has_bit_enc = bytes.chunks_exact(4).any(|c| {
        let w = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        (w & 0xffe0_fc00) == 0x6ea0_1c00
    });
    assert!(has_bit_enc, "expected ARM64 BIT encoding 0x6ea01c00:\n{vcode}");
}
