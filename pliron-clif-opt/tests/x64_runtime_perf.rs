//! x86-64 runtime-critical scalar addressing folds.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn asm(clif: &str) -> String {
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

fn compact(asm: &str) -> String {
    asm.chars().filter(|c| !c.is_whitespace()).collect()
}

fn scaled_case(multiplier: u64) -> String {
    format!(
        "function %f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v2 = iconst.i64 {multiplier}
    v3 = imul v1, v2
    v4 = iadd v0, v3
    v5 = load.i64 notrap v4
    return v5
}}"
    )
}

#[test]
fn power_of_two_imul_index_uses_scaled_amode() {
    for multiplier in [2, 4, 8] {
        let a = asm(&scaled_case(multiplier));
        assert!(
            compact(&a).contains(&format!(",%rsi,{multiplier})")),
            "x*{multiplier} did not fold into a scaled addressing mode:\n{a}"
        );
        assert!(
            !a.lines().any(|l| l.trim_start().starts_with("imul")),
            "x*{multiplier} materialized a multiply:\n{a}"
        );
    }
}

#[test]
fn standalone_power_of_two_imul_lowers_to_shift() {
    let a = asm("
function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 8
    v2 = imul v0, v1
    return v2
}");
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("shl")),
        "x*8 did not lower to shl:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("imul")),
        "x*8 kept a multiply:\n{a}"
    );
}

#[test]
fn self_added_index_uses_scale_two() {
    let a = asm("
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iadd v1, v1
    v3 = iadd v0, v2
    v4 = load.i64 notrap v3
    return v4
}");
    assert!(compact(&a).contains(",%rsi,2)"), "idx+idx not folded to scale 2:\n{a}");
    let doubled = a.lines().filter(|l| l.trim_start().starts_with("add")).count();
    assert_eq!(doubled, 0, "idx+idx materialized:\n{a}");
}

#[test]
fn scaled_amode_also_accepts_multiply_as_left_addend() {
    let a = asm("
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 4
    v3 = imul v1, v2
    v4 = iadd v3, v0
    v5 = load.i64 notrap v4
    return v5
}");
    assert!(compact(&a).contains(",%rsi,4)"), "left-addend multiply not folded:\n{a}");
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("imul")),
        "left-addend multiply materialized:\n{a}"
    );
}
