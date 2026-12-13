//! Windows tiny-skia scalar/dispatch regressions.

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

#[test]
fn indirect_call_uses_single_use_memory_target() {
    let a = asm("
function %f(i64) system_v {
    sig0 = (i64) system_v
block0(v0: i64):
    v1 = load.i64 notrap v0
    call_indirect sig0, v1(v0)
    return
}");
    assert!(
        (a.contains("callq") || a.contains("call    *")) && (a.contains("*(%") || a.contains("*0(%")),
        "expected a memory-indirect call:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("movq") && l.contains("(%") && l.contains("), %")),
        "callee target was first reloaded to a register:\n{a}"
    );
}

#[test]
fn edge_size_multiply_uses_lea_plus_shift() {
    let a = asm("
function %f(i64) -> i64 system_v {
block0(v0: i64):
    v1 = iconst.i64 80
    v2 = imul v0, v1
    return v2
}");
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("lea"))
            && a.lines().any(|l| l.trim_start().starts_with("shl")),
        "x*80 did not lower to lea+shl:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("imul")),
        "x*80 kept a multiply:\n{a}"
    );
}
