//! `PLIRON_I128_BAND_UEXT=1`: narrow `band.i128(x, uextend.i128(mask64))`
//! to `uextend.i128(band.i64(ireduce.i64(x), mask64))`, and cancel matching
//! zero-upper-64 `eq`/`ne` comparisons (e.g. `is_x86_feature_detected!`).

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn opt_clif(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu")
        .unwrap()
        .finish(flags)
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.func.display().to_string()
}

#[test]
fn narrows_i128_band_uext_and_cancels_eq() {
    let val = std::env::var("PLIRON_I128_BAND_UEXT").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("narrows_i128_band_uext_and_cancels_eq")
                .env("PLIRON_I128_BAND_UEXT", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_I128_BAND_UEXT={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let out = opt_clif(
        "
function %feat(i128) -> i8 system_v {
block0(v0: i128):
    v1 = iconst.i64 0x8000
    v2 = uextend.i128 v1
    v3 = band.i128 v0, v2
    v4 = iconst.i64 0
    v5 = uextend.i128 v4
    v6 = icmp ne v3, v5
    return v6
}
",
    );
    if on {
        assert!(!out.contains("uextend.i128"), "expected no uextend.i128:\n{out}");
        assert!(!out.contains("band.i128"), "expected no band.i128:\n{out}");
        assert!(out.contains("band.i64") || out.contains("band v"), "expected 64-bit band:\n{out}");
    } else {
        assert!(out.contains("band.i128") || out.contains("uextend.i128"), "expected i128 band when off:\n{out}");
    }
}
