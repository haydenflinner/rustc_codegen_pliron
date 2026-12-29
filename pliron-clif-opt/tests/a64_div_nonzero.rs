#![cfg(target_arch = "aarch64")]

//! aarch64 `PLIRON_A64_DIV_NONZERO=1`: skip redundant `cbz; udf`
//! `trap_if_zero_divisor` on `udiv`/`urem`/`sdiv`/`srem` when a dominating
//! single-predecessor `brif` already proved the divisor nonzero.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_disasm(clif: &str) -> String {
    if std::env::var_os("PLIRON_A64_DIV_NONZERO").is_none() {
        unsafe { std::env::set_var("PLIRON_A64_DIV_NONZERO", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup("aarch64-unknown-linux-gnu".parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn count_traps(asm: &str) -> usize {
    asm.lines()
        .filter(|l| l.contains("udf") || l.contains("trap"))
        .count()
}

#[test]
fn guarded_urem_skips_redundant_zero_trap() {
    // Direct `brif v1` guard + intermediate block (like Rust's div-by-zero panic
    // check followed by hash/index arithmetic before `urem`).
    let clif = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    brif v1, block1, block3
block1:
    v6 = iconst.i64 7
    v2 = iadd v0, v6
    jump block2(v2)
block2(v3: i64):
    v4 = urem v3, v1
    return v4
block3:
    v5 = iconst.i64 0
    return v5
}";
    let asm = compile_disasm(clif);
    assert_eq!(
        count_traps(&asm),
        0,
        "expected guarded urem to emit no div-by-zero trap:\n{asm}"
    );

    // `icmp eq v1, 0` guard -> else edge is nonzero.
    let eq_guard = "
function %eq(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = icmp eq v1, v2
    brif v3, block2, block1
block1:
    v4 = udiv v0, v1
    return v4
block2:
    return v2
}";
    let asm2 = compile_disasm(eq_guard);
    assert_eq!(
        count_traps(&asm2),
        0,
        "expected icmp-eq guarded udiv to emit no div-by-zero trap:\n{asm2}"
    );
}

#[test]
fn unguarded_or_multi_pred_urem_keeps_trap() {
    let unguarded = "
function %u(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = urem v0, v1
    return v2
}";
    let asm = compile_disasm(unguarded);
    assert!(
        count_traps(&asm) >= 1,
        "unguarded urem must keep div-by-zero trap:\n{asm}"
    );

    // `block1` has TWO predecessors: one guards `v1 != 0`, the other does not.
    let multi_pred = "
function %mp(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    brif v2, block2, block1
block2:
    brif v1, block1, block3
block1:
    v3 = urem v0, v1
    return v3
block3:
    v4 = iconst.i64 0
    return v4
}";
    let asm2 = compile_disasm(multi_pred);
    assert!(
        count_traps(&asm2) >= 1,
        "multi-pred urem with an unguarded path must keep trap:\n{asm2}"
    );
}

#[test]
fn select_max_one_skips_zero_trap_and_unsafe_select_keeps_it() {
    let ugt_clamp = "
function %ugt(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 1
    v4 = icmp ugt v1, v2
    v5 = select v4, v1, v3
    v6 = udiv v0, v5
    return v6
}";
    let asm = compile_disasm(ugt_clamp);
    assert_eq!(
        count_traps(&asm),
        0,
        "expected select(x >u 0, x, 1) divisor to skip trap:\n{asm}"
    );

    let sgt_clamp = "
function %sgt(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 1
    v4 = icmp sgt v1, v2
    v5 = select v4, v1, v3
    v6 = udiv v0, v5
    return v6
}";
    let asm2 = compile_disasm(sgt_clamp);
    assert_eq!(
        count_traps(&asm2),
        0,
        "expected select(x >s 0, x, 1) divisor to skip trap:\n{asm2}"
    );

    // Negative test: `x >s -1` allows `x == 0`! Must keep trap.
    let unsafe_clamp = "
function %unsafe(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 -1
    v3 = iconst.i64 1
    v4 = icmp sgt v1, v2
    v5 = select v4, v1, v3
    v6 = udiv v0, v5
    return v6
}";
    let asm3 = compile_disasm(unsafe_clamp);
    assert!(
        count_traps(&asm3) >= 1,
        "expected select(x >s -1, x, 1) divisor to keep trap:\n{asm3}"
    );
}
