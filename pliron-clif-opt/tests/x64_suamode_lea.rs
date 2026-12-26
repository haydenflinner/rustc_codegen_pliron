//! x64 `PLIRON_X64_SUAMODE_LEA=1`: a two-register `i64` sum `p = a + b` used
//! only by memory accesses and `iadd p, imm32` folds into both (`mov (%a,%b)`
//! and `lea K(%a,%b)`) without materializing `p` in a register; a constant-offset
//! sum `p = a + c1` does not claim `arg_is_lea_base`, avoiding materializing `c1`
//! into a register when `pliron_iadd_su_iconst` declines multi-use folding.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm_lea(clif: &str) -> String {
    unsafe {
        std::env::set_var("PLIRON_X64_SUAMODE", "1");
        std::env::set_var("PLIRON_X64_SUAMODE_LEA", "1");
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

/// `p = base + idx` used by a load and by `iadd p, -16` (the `serialize_str`
/// / `parse_fenced_code_block` shape): fold `(%rdi, %rsi)` directly into the
/// load and `-0x10(%rdi, %rsi)` into the `lea`, without a separate `leaq (%rdi, %rsi)`.
#[test]
fn reg_reg_sum_folds_into_load_and_lea() {
    let a = asm_lea(
        "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    v3 = uload8.i64 v2
    v4 = iconst.i64 -16
    v5 = iadd v2, v4
    v6 = load.i64 v5
    v7 = iadd v3, v6
    return v7
}",
    );
    // The byte load must use base+index directly (no separate leaq (%rdi, %rsi)).
    assert!(
        a.contains("(%rdi, %rsi)") || a.contains("(%rsi, %rdi)"),
        "expected base+index addressing mode:\n{a}"
    );
    assert!(
        !a.lines().any(|l| {
            let t = l.trim();
            t.starts_with("leaq") && (t.contains("(%rdi, %rsi)") || t.contains("(%rsi, %rdi)")) && !t.contains("-0x10")
        }),
        "must not materialize redundant leaq (%rdi, %rsi):\n{a}"
    );
}

/// `p = base + 36` used by a load and by `iadd p, 8`: must NOT trigger
/// `arg_is_lea_base` (which would leave `36` materialized in a register for
/// `leaq 8(%rdi, %tmp)`).
#[test]
fn const_offset_sum_does_not_materialize_const_into_reg() {
    let a = asm_lea(
        "
function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 36
    v2 = iadd v0, v1
    v3 = load.i64 v2
    v4 = iconst.i64 8
    v5 = iadd v2, v4
    v6 = iadd v3, v5
    return v6
}",
    );
    assert!(
        !a.contains("$36") && !a.contains("$0x24"),
        "must not materialize const 36 into a register:\n{a}"
    );
}
