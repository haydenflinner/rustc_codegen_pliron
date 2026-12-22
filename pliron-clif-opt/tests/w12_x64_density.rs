//! x86-64 density regressions for the w12 backend work: exact-width loads
//! feeding a compare may sink through one single-use pure consumer chain
//! (`load -> icmp -> select`) into a memory-operand compare, but never
//! across a side effect or into a multiply-used compare.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn asm(clif: &str) -> String {
    asm_opt(clif, "none")
}

fn asm_opt(clif: &str, opt_level: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", opt_level).unwrap();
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

fn inst_lines<'a>(asm: &'a str, mnem: &str) -> Vec<&'a str> {
    asm.lines()
        .map(str::trim)
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .collect()
}

fn load_cmp_select_src(extra_select: bool) -> String {
    let tail = if extra_select {
        "    v25 = iconst.i64 11\n    v23 = select v11, v20, v25\n    v24 = iadd v22, v23\n    return v24\n"
    } else {
        // Two uses in distinct instructions mark the whole producer cone
        // transitively `Multiple`; the chain proof is what still lets the
        // exactly-once compare/select fusion sink the load.
        "    v23 = iadd v22, v22\n    v24 = iadd v23, v22\n    return v24\n"
    };
    format!(
        "function %f(i64, i32) -> i64 {{
block0(v0: i64, v1: i32):
    v10 = load.i32 v0
    v11 = icmp ult v10, v1
    v20 = iconst.i64 5
    v21 = iconst.i64 9
    v22 = select v11, v20, v21
{tail}}}"
    )
}

#[test]
fn ordered_load_cmp_folds_through_single_use_select() {
    // `opt_level=none` preserves the downstream multi-use shape being tested;
    // the speed pipeline folds the constant-select arithmetic before lowering.
    let a = asm_opt(&load_cmp_select_src(false), "none");
    assert!(
        inst_lines(&a, "cmpl").iter().any(|l| l.contains("(%rdi)")),
        "ordered compare did not fold the exact-width load:\n{a}"
    );
    assert!(
        !inst_lines(&a, "movl").iter().any(|l| l.contains("(%rdi)")),
        "exact-width load was also materialized:\n{a}"
    );
}

#[test]
fn multiuse_compare_does_not_duplicate_or_sink_load() {
    let a = asm(&load_cmp_select_src(true));
    assert!(
        inst_lines(&a, "movl").iter().any(|l| l.contains("(%rdi)")),
        "multiply-used compare lost its materialized load:\n{a}"
    );
    assert!(
        !inst_lines(&a, "cmpl").iter().any(|l| l.contains("(%rdi)")),
        "multiply-used compare sunk the load into a memory operand:\n{a}"
    );
}

#[test]
fn load_cmp_fold_does_not_cross_store() {
    let a = asm_opt(
        "
function %f(i64, i32) -> i64 {
block0(v0: i64, v1: i32):
    v10 = load.i32 v0
    v11 = icmp ult v10, v1
    v30 = iconst.i64 1
    store v30, v0
    v20 = iconst.i64 5
    v21 = iconst.i64 9
    v22 = select v11, v20, v21
    v23 = iadd v22, v22
    return v23
}",
        "speed",
    );
    assert!(
        inst_lines(&a, "movl").iter().any(|l| l.contains("(%rdi)")),
        "load feeding compare was not materialized before the store:\n{a}"
    );
    assert!(
        !inst_lines(&a, "cmpl").iter().any(|l| l.contains("(%rdi)")),
        "load sunk across a store into the compare:\n{a}"
    );
}

/// `n + (*p <= x) as usize`, tested against zero and decremented in
/// another block: the decrement's `lea -1(%a, %b)` rule matches through the
/// add and puts the `uextend` in a register before the add is lowered, so
/// the compare is lowered on its own as well. The add's `cmp; sbb` rule
/// must not then sink the load through that chain: the standalone compare
/// reads it from a register (it panicked in `put_value_in_regs`, compiling
/// hashbrown's `RawTable::find` + `partition_point` in cranelift-codegen).
#[test]
fn sink_chain_skips_an_intermediate_already_in_a_register() {
    let a = asm_opt(
        "
function %f(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0
    v4 = icmp ule v3, v2
    v5 = uextend.i64 v4
    v6 = iadd v5, v1
    v7 = iconst.i64 0
    v8 = icmp eq v6, v7
    brif v8, block1, block2

block1:
    return v2

block2:
    v9 = iconst.i64 -1
    v10 = iadd v6, v9
    return v10
}",
        "speed",
    );
    assert!(
        inst_lines(&a, "movq").iter().any(|l| l.contains("(%rdi)")),
        "the load the standalone compare reads was not materialized:\n{a}"
    );
}
