//! aarch64 `PLIRON_A64_STZERO_Q=1`: storing an all-zero 128-bit `vconst` or
//! `splat(0)` lowers to `stp xzr, xzr, [amode]` instead of `movi v, #0; str q`.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile(clif: &str) -> String {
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
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn count(asm: &str, mnem: &str) -> usize {
    asm.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

#[test]
fn store_zero_vconst_and_splat() {
    let val = std::env::var("PLIRON_A64_STZERO_Q").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("store_zero_vconst_and_splat")
                .env("PLIRON_A64_STZERO_Q", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_A64_STZERO_Q={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let asm_vconst = compile(
        "
function %f(i64) apple_aarch64 {
block0(v0: i64):
    v1 = vconst.i8x16 0x00000000000000000000000000000000
    store v1, v0+16
    return
}
",
    );
    let asm_splat = compile(
        "
function %g(i64) apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = splat.i64x2 v1
    store v2, v0+32
    return
}
",
    );
    // Negative: non-zero vconst must keep movi/str.
    let asm_nz = compile(
        "
function %nz(i64) apple_aarch64 {
block0(v0: i64):
    v1 = vconst.i8x16 0x01010101010101010101010101010101
    store v1, v0+16
    return
}
",
    );

    if on {
        assert_eq!(count(&asm_vconst, "movi"), 0, "unexpected movi:\n{asm_vconst}");
        assert!(asm_vconst.contains("stp xzr, xzr"), "expected stp xzr, xzr:\n{asm_vconst}");
        assert_eq!(count(&asm_splat, "movi"), 0, "unexpected movi:\n{asm_splat}");
        assert!(asm_splat.contains("stp xzr, xzr"), "expected stp xzr, xzr:\n{asm_splat}");
    } else {
        assert_eq!(count(&asm_vconst, "movi"), 1, "expected baseline movi:\n{asm_vconst}");
        assert!(!asm_vconst.contains("stp xzr, xzr"), "unexpected stp xzr, xzr:\n{asm_vconst}");
    }
    assert_eq!(count(&asm_nz, "movi"), 1, "non-zero must keep movi:\n{asm_nz}");
}
