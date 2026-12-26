//! `PLIRON_A64_ADDLSL1`: egraph canonicalizes `y << 1` to `y + y`, so
//! `x + (y + y)` and `x - (y + y)` must still fuse into a single
//! `add`/`sub rd, x, y, lsl #1` on aarch64.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const HASH_STEP: &str = "
function %f(i32, i32) -> i32 apple_aarch64 {
block0(v0: i32, v1: i32):
    v2 = iadd v0, v0
    v3 = iadd v2, v1
    return v3
}";

const SUB_DOUBLE: &str = "
function %g(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iadd v1, v1
    v3 = isub v0, v2
    return v3
}";

fn compile_vcode(clif: &str) -> String {
    if std::env::var_os("PLIRON_A64_ADDLSL1").is_none() {
        // SAFETY: passing `PLIRON_A64_ADDLSL1=0` overrides this to verify
        // the test fails without the transform.
        unsafe { std::env::set_var("PLIRON_A64_ADDLSL1", "1"); }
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
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn iadd_of_double_fuses_to_add_lsl_1() {
    let vcode = compile_vcode(HASH_STEP);
    assert!(
        vcode.lines().any(|l| l.contains("add ") && l.contains("LSL 1")),
        "expected fused `add ..., LSL 1`:\n{vcode}"
    );
}

#[test]
fn isub_of_double_fuses_to_sub_lsl_1() {
    let vcode = compile_vcode(SUB_DOUBLE);
    assert!(
        vcode.lines().any(|l| l.contains("sub ") && l.contains("LSL 1")),
        "expected fused `sub ..., LSL 1`:\n{vcode}"
    );
}

#[test]
fn iadd_of_double_plus_const_stays_imm() {
    const CONST_ADD: &str = "
function %h(i32) -> i32 apple_aarch64 {
block0(v0: i32):
    v1 = iadd v0, v0
    v2 = iconst.i32 1
    v3 = iadd v1, v2
    return v3
}";
    let vcode = compile_vcode(CONST_ADD);
    assert!(
        !vcode.lines().any(|l| l.contains("LSL 1")),
        "constant addend should keep `add ..., #1` instead of materializing imm:\n{vcode}"
    );
}
