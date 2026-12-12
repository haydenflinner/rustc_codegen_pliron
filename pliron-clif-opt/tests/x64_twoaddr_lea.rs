//! x64 two-address copy folding (`PLIRON_X64_TWOADDR`, default-on):
//! when regalloc must copy a still-live tied operand before a
//! two-address `add/sub $imm` or `shl $1`, emit the operation as a
//! three-address `lea` instead. This is only legal when the ALU
//! instruction's flags are provably dead, because `lea` writes no
//! flags.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe {
        std::env::set_var("PLIRON_X64_TWOADDR", "1");
    }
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

fn count_movq(asm: &str) -> usize {
    count(asm, "movq")
}

// `v0` is live across the subtraction, so the two-address `subq $7`
// needs a copy of `v0`. With dead flags the pair is one `leaq -7(...)`.
#[test]
fn mov_sub_imm_folds_to_lea() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = iconst.i64 7
    v2 = isub v0, v10
    v3 = iadd v2, v0
    v4 = iadd v3, v1
    return v4
}",
    );
    assert_eq!(count(&a, "subq"), 0, "{a}");
}

// The same tied-copy shape in 32 bits: `subl`/`leal` both zero-extend
// into the architectural 64-bit destination, so the fold is exact.
#[test]
fn mov_sub_imm32_folds_to_leal() {
    let a = asm(
        "function %f(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v10 = iconst.i32 7
    v2 = isub v0, v10
    v3 = iadd v2, v0
    v4 = iadd v3, v1
    return v4
}",
    );
    assert_eq!(count(&a, "subl"), 0, "{a}");
}


// An overflowing-add whose overflow result is unused lowers to the
// flag-writing two-address `add` (no `setcc`). Since nothing reads the
// flags, the tied copy still folds to a base+index `lea`.
#[test]
fn mov_add_reg_folds_to_lea() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2, v8 = uadd_overflow v0, v1
    v3 = iadd v2, v0
    return v3
}",
    );
    assert_eq!(count(&a, "addq"), 0, "{a}");
}

// Shift-by-one is the base+index form `lea (%x,%x)` (scale 1),
// not the larger no-base scaled-index encoding.
#[test]
fn mov_shl_one_folds_to_lea() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = iconst.i64 1
    v2 = ishl v0, v10
    v3 = iadd v0, v1
    v4 = iadd v2, v3
    return v4
}",
    );
    assert_eq!(count(&a, "shlq"), 0, "{a}");
    // base=x,index=x must use scale 1: x+x is 2*x. A scale-2 encoding
    // would compute 3*x instead (objdump prints it as `,2)`).
    let lea = a.lines().find(|l| l.contains("lea")).unwrap_or("");
    assert!(!lea.contains(",2)"), "{a}");
}

// `lea` cannot replace a subtraction whose carry flag is consumed by
// the overflow result. The tied copy and `subq` must remain.
#[test]
fn live_flags_do_not_fold() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = iconst.i64 7
    v2, v8 = usub_overflow v0, v10
    v9 = uextend.i64 v8
    v3 = iadd v0, v9
    v4 = iadd v2, v3
    return v4
}",
    );
    assert!(count(&a, "subq") >= 1, "{a}");
}

// A cmp after the subtraction overwrites every arithmetic flag before
// the conditional branch reads flags, so the subtraction's own flags are
// dead and the fold remains legal.
#[test]
fn later_flag_overwrite_allows_fold() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v10 = iconst.i64 7
    v2 = isub v0, v10
    v8 = icmp ne v2, v1
    v3 = iadd v0, v1
    brif v8, block1, block2
block1:
    v4 = iadd v2, v3
    return v4
block2:
    return v3
}",
    );
    assert!(a.contains("leaq -7("), "{a}");
}

// A commutative operation should tie its destination to the operand
// that dies here (`v1`), not to the still-live `v0`. With the pre-RA
// operand swap this function needs no register-copy moves at all.
#[test]
fn commutative_swap_ties_dead_operand() {
    let a = asm(
        "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = band v0, v1
    v3 = iadd v2, v0
    return v3
}",
    );
    assert_eq!(count_movq(&a), 0, "{a}");
}
