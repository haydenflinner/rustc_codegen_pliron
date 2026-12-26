//! aarch64 `PLIRON_A64_BIT_TST=1`: `is_nonzero (band x, imm_logic)` lowers to
//! `tst` instead of `and; cmp #0` when the `band` has a single use.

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
fn icmp_band_to_tst() {
    let val = std::env::var("PLIRON_A64_BIT_TST").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("icmp_band_to_tst")
                .env("PLIRON_A64_BIT_TST", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_A64_BIT_TST={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let asm_eq = compile(
        "
function %feq(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 16
    v2 = band v0, v1
    v10 = iconst.i64 0
    v3 = icmp eq v2, v10
    v4 = uextend.i64 v3
    return v4
}
",
    );
    let asm_i32_mask = compile(
        "
function %fmask(i32) -> i32 apple_aarch64 {
block0(v0: i32):
    v1 = iconst.i32 0x30
    v2 = band v0, v1
    v10 = iconst.i32 0
    v3 = icmp ne v2, v10
    v4 = uextend.i32 v3
    return v4
}
",
    );
    // Negative: multi-use `band` must keep `and`.
    let asm_multi = compile(
        "
function %fmulti(i64) -> i64, i8 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 16
    v2 = band v0, v1
    v10 = iconst.i64 0
    v3 = icmp eq v2, v10
    return v2, v3
}
",
    );

    if on {
        assert!(asm_eq.contains("ands xzr, x0, #16"), "expected tst (ands xzr):\n{asm_eq}");
        assert_eq!(count(&asm_eq, "and"), 0, "unexpected and:\n{asm_eq}");
        assert!(asm_i32_mask.contains("ands wzr, w0, #48"), "expected tst (ands wzr):\n{asm_i32_mask}");
        assert_eq!(count(&asm_i32_mask, "and"), 0, "unexpected and:\n{asm_i32_mask}");
    } else {
        assert!(!asm_eq.contains("ands xzr"), "unexpected tst when off:\n{asm_eq}");
        assert_eq!(count(&asm_eq, "and"), 1, "expected and when off:\n{asm_eq}");
    }
    assert_eq!(count(&asm_multi, "and"), 1, "multi-use band must keep and:\n{asm_multi}");
}
