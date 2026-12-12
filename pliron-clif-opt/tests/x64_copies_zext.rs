//! x64 zero-extension compare narrowing (`PLIRON_X64_ZEXTCMP`, default-on):
//! a compare of a value already known to fit in 8/16/32 bits can read those
//! low bits directly. In particular, `uextend` feeding only an equality or
//! unsigned immediate compare must not materialize a `movz*` extension just
//! to compare the widened result.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_X64_ZEXTCMP", "1") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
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

fn has_reg_movl(asm: &str) -> bool {
    asm.lines().any(|l| {
        l.split_whitespace().next() == Some("movl")
            && l.split_once(' ').is_some_and(|(_, rest)| rest.trim_start().starts_with("%e"))
    })
}

fn zext_i8_cmp(cc: &str, imm: u64) -> String {
    asm(&format!(
        "function %f(i8) -> i8 {{
block0(v0: i8):
    v1 = uextend.i64 v0
    v2 = iconst.i64 {imm}
    v3 = icmp {cc} v1, v2
    brif v3, block1, block2
block1:
    v10 = iconst.i8 1
    return v10
block2:
    v11 = iconst.i8 0
    return v11
}}"
    ))
}

#[test]
fn uextend_i8_eq_imm_compares_byte_input() {
    let a = zext_i8_cmp("eq", 4);
    assert!(count(&a, "cmpb") >= 1, "{a}");
    assert_eq!(count(&a, "movzbl"), 0, "{a}");
    assert_eq!(count(&a, "cmpq"), 0, "{a}");
}

#[test]
fn uextend_i8_unsigned_imm_compares_byte_input() {
    let a = zext_i8_cmp("ult", 200);
    assert!(count(&a, "cmpb") >= 1, "{a}");
    assert_eq!(count(&a, "movzbl"), 0, "{a}");
}

#[test]
fn uextend_i8_eq_zero_tests_byte_input() {
    let a = zext_i8_cmp("eq", 0);
    assert!(count(&a, "testb") >= 1, "{a}");
    assert_eq!(count(&a, "movzbl"), 0, "{a}");
}

#[test]
fn signed_compare_does_not_narrow() {
    let a = zext_i8_cmp("slt", 4);
    assert_eq!(count(&a, "cmpb"), 0, "{a}");
}

#[test]
fn out_of_range_byte_imm_does_not_narrow() {
    let a = zext_i8_cmp("eq", 256);
    assert_eq!(count(&a, "cmpb"), 0, "{a}");
}

#[test]
fn uextend_i16_eq_imm_compares_word_input() {
    let a = asm(
        "function %f(i16) -> i16 {
block0(v0: i16):
    v1 = uextend.i64 v0
    v2 = iconst.i64 4096
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v10 = iconst.i16 1
    return v10
block2:
    v11 = iconst.i16 0
    return v11
}",
    );
    assert!(count(&a, "cmpw") >= 1, "{a}");
    assert_eq!(count(&a, "movzwl"), 0, "{a}");
    assert_eq!(count(&a, "cmpq"), 0, "{a}");
}

#[test]
fn uextend_i32_high_bit_eq_uses_raw_imm32() {
    let a = asm(
        "function %f(i32) -> i32 {
block0(v0: i32):
    v1 = uextend.i64 v0
    v2 = iconst.i64 0x8000_0000
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v10 = iconst.i32 1
    return v10
block2:
    v11 = iconst.i32 0
    return v11
}",
    );
    assert!(count(&a, "cmpl") >= 1, "{a}");
    assert!(!has_reg_movl(&a), "{a}");
    assert_eq!(count(&a, "cmpq"), 0, "{a}");
}

#[test]
fn proven_band_value_compares_low_byte() {
    let a = asm(
        "function %f(i64) -> i64 {
block0(v0: i64):
    v9 = iconst.i64 255
    v1 = band v0, v9
    v2 = iconst.i64 4
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    return v1
block2:
    v11 = iconst.i64 0
    return v11
}",
    );
    assert!(count(&a, "cmpb") >= 1, "{a}");
    assert_eq!(count(&a, "movzbl"), 0, "{a}");
}
