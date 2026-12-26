//! x86-64 `PLIRON_X64_VPANDN=1`: fold 256-bit `band(bnot(y), x)` and
//! `band(bxor(y, all_ones), x)` into `vpandn`.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
use cranelift_codegen::settings::{self, Configurable};
use std::sync::atomic::Ordering;

fn compile(clif: &str) -> String {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
        }
    }
    let _reset = Reset;
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);

    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_avx2").unwrap();
    let isa = isa_b.finish(flags).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn avx2_band_xor_all_ones_uses_vpandn() {
    let val = std::env::var("PLIRON_X64_VPANDN").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("avx2_band_xor_all_ones_uses_vpandn")
                .env("PLIRON_X64_VPANDN", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_X64_VPANDN={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    for (name, clif) in [
        (
            "splat",
            "
function %f(i8x32, i8x32) -> i8x32 system_v {
block0(v0: i8x32, v1: i8x32):
    v2 = iconst.i8 0xff
    v3 = splat.i8x32 v2
    v4 = bxor v0, v3
    v5 = band v4, v1
    return v5
}
",
        ),
        (
            "bitcast_i64x4",
            "
function %f(i64x4, i64x4) -> i64x4 system_v {
block0(v0: i64x4, v1: i64x4):
    v2 = iconst.i8 0xff
    v3 = splat.i8x32 v2
    v4 = bitcast.i64x4 little v3
    v5 = bxor v0, v4
    v6 = band v5, v1
    return v6
}
",
        ),
    ] {
        let asm = compile(clif);
        if on {
            assert!(asm.contains("vpandn"), "{name}: expected vpandn:\n{asm}");
            assert!(!asm.contains("vpxor"), "{name}: unexpected vpxor:\n{asm}");
        } else {
            assert!(!asm.contains("vpandn"), "{name}: unexpected vpandn when off:\n{asm}");
        }
    }
}
