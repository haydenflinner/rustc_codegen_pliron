//! `PLIRON_ARGREMAT` (default on for aarch64, vendored compile path): a `stack_addr` or
//! one-instruction `iconst` passed to several calls is rebuilt in front of
//! each call (`add x0, sp, #K`, `mov x1, #64`), as LLVM folds a frame index
//! into each use, instead of living in a callee-saved register across the
//! calls and being copied into the argument register at every one.
//!
//! The knob is read once per process (`OnceLock`), so every test here
//! sets it before its first compile; all tests run with it on.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_ARGREMAT", "1") };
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

const THREE_CALLS: &str = "
function %f(i64) -> i64 apple_aarch64 {
    ss0 = explicit_slot 64
    sig0 = (i64, i64) -> i64 apple_aarch64
    fn0 = %g sig0
block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v2 = iconst.i64 64
    v3 = call fn0(v1, v2)
    v4 = call fn0(v1, v2)
    v5 = call fn0(v1, v2)
    v6 = iadd v3, v4
    v7 = iadd v6, v5
    v8 = iadd v7, v0
    return v8
}";

#[test]
fn stack_address_and_constant_are_rebuilt_at_each_call() {
    let a = asm(THREE_CALLS);
    let lines: Vec<&str> = a.lines().map(str::trim).collect();
    // The address is computed into x0 in front of every call ...
    let addr = lines.iter().filter(|l| l.starts_with("add x0, sp") || **l == "mov x0, sp").count();
    assert_eq!(addr, 3, "{a}");
    // ... and nothing is copied into x0 or x1 from another register.
    let copies = lines
        .iter()
        .filter(|l| (l.starts_with("mov x0, x") || l.starts_with("mov x1, x")) && !l.contains('#'))
        .count();
    assert_eq!(copies, 0, "{a}");
}
