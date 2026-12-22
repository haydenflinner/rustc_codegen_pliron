//! `PLIRON_RA2_EDGESINK` (default on, vendored regalloc2 post-pass): when
//! every predecessor of a join ends in the same move group ahead of its
//! jump (each arm copies its call result into the register the join keeps
//! across the next call), the join runs the group once and the arms lose
//! theirs, as LLVM copies after the join.
//!
//! The knob is read once per process (`OnceLock`); every test here sets it
//! before its first compile.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_RA2_EDGESINK", "1") };
    unsafe { std::env::set_var("PLIRON_RA_CHECK", "1") };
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

const ARMS: &str = "
function %f(i64, i64) -> i64 apple_aarch64 {
    sig0 = (i64) -> i64 apple_aarch64
    fn0 = %a sig0
    fn1 = %b sig0
    fn2 = %c sig0
block0(v0: i64, v1: i64):
    v20 = iconst.i64 0
    v21 = iconst.i64 1
    v2 = icmp eq v1, v20
    brif v2, block1, block2
block1:
    v3 = call fn0(v0)
    jump block4(v3)
block2:
    v4 = icmp eq v1, v21
    brif v4, block3, block5
block3:
    v5 = call fn1(v0)
    jump block4(v5)
block5:
    v6 = call fn2(v1)
    jump block4(v6)
block4(v7: i64):
    v8 = call fn2(v1)
    v9 = iadd v7, v8
    return v9
}";

#[test]
fn arms_share_the_copy_of_their_call_result() {
    let a = asm(ARMS);
    // The call result `x0` is copied into a callee-saved register once,
    // at the join, not in each of the three arms.
    let copies = a
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("mov x") && l.ends_with(", x0") && !l.starts_with("mov x0"))
        .count();
    assert_eq!(copies, 1, "{a}");
}
