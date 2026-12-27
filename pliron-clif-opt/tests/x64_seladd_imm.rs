//! x86-64 `PLIRON_X64_SELADD_IMM=1`: rewrite `iadd(p, select(cond, k, 0))`
//! (`k` nonzero `simm32`, single-use `select`) into `select(cond, iadd(p, k), p)`
//! so lowering emits `lea k(p), tmp; cmov tmp, p` instead of `mov $0; cmov [rip]; add`.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile_x64(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa = cranelift_codegen::isa::lookup(t)
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// Models `small_sort_general`'s conditional `-16` pointer step.
const SELADD_NEG16: &str = "function %step(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp slt v1, v2
    v4 = iconst.i64 -16
    v5 = iconst.i64 0
    v6 = select v3, v4, v5
    v7 = iadd v0, v6
    return v7
}";

#[test]
fn rewrites_iadd_select_const_zero_to_lea_cmov() {
    let vcode = compile_x64(SELADD_NEG16);
    assert!(
        vcode.lines().any(|l| l.contains("leaq -0x10(") || l.contains("leaq -16(")),
        "expected `leaq -0x10(...)` instead of constant-pool cmov + add:\n{vcode}"
    );
    assert!(
        !vcode.contains("(%rip)"),
        "unexpected RIP-relative constant-pool load:\n{vcode}"
    );
}
