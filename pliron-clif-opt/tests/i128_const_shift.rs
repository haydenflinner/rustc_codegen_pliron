//! `PLIRON_I128_CONST_SHIFT=1`: constant-fold `ishl.i128` / `ushr.i128` of a
//! constant `uextend`/`iconcat`/`iconst` by a constant shift amount into
//! `iconcat (iconst.i64 lo), (iconst.i64 hi)` during egraph optimization.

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
    let mut cp = ControlPlane::default();
    ctx.optimize(isa.as_ref(), &mut cp).unwrap();
    ctx.func.display().to_string()
}

#[test]
fn folds_i128_const_shifts() {
    let val = std::env::var("PLIRON_I128_CONST_SHIFT").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("folds_i128_const_shifts")
                .env("PLIRON_I128_CONST_SHIFT", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_I128_CONST_SHIFT={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let shl_out = opt_clif(
        "
function %shl(i128) -> i128 system_v {
block0(v0: i128):
    v1 = iconst.i64 1
    v2 = uextend.i128 v1
    v3 = iconst.i64 15
    v4 = ishl v2, v3
    v5 = iconst.i64 11
    v6 = ishl v2, v5
    v7 = bor v4, v6
    return v7
}
",
    );
    let shl_hi = opt_clif(
        "
function %shl_hi() -> i128 system_v {
block0:
    v1 = iconst.i64 3
    v2 = uextend.i128 v1
    v3 = iconst.i64 70
    v4 = ishl v2, v3
    return v4
}
",
    );
    let ushr_out = opt_clif(
        "
function %ushr() -> i128 system_v {
block0:
    v1 = iconst.i64 0
    v2 = iconst.i64 12
    v3 = iconcat v1, v2
    v4 = iconst.i64 66
    v5 = ushr v3, v4
    return v5
}
",
    );

    if on {
        assert!(!shl_out.contains("ishl"), "expected ishl folded:\n{shl_out}");
        assert!(shl_out.contains("0x8800") || shl_out.contains("34816"), "expected (1<<15)|(1<<11)=0x8800:\n{shl_out}");
        assert!(!shl_hi.contains("ishl"), "expected high ishl folded:\n{shl_hi}");
        assert!(shl_hi.contains("192") || shl_hi.contains("0xc0"), "expected 3<<6=192:\n{shl_hi}");
        assert!(!ushr_out.contains("= ushr "), "expected ushr folded:\n{ushr_out}");
        assert!(ushr_out.contains("iconst.i64 3"), "expected 12>>2=3:\n{ushr_out}");
    } else {
        assert!(shl_out.contains("ishl"), "expected ishl when off:\n{shl_out}");
    }
}
