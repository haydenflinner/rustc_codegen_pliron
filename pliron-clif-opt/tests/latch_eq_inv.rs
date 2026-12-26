//! `PLIRON_LATCH_EQ_INV`: shift a loop-header pre-bump equality compare
//! `icmp eq/ne(p, end)` to `icmp eq/ne(p ± K, end ± K)` when `end` is
//! loop-invariant (dominating value or loop-invariant header parameter) and
//! all other uses of `p` (e.g. `load [p]`) precede `p ± K`. On AArch64 this
//! frees `p` to die at `p + K`, unlocking post-index `ldr q, [p], #K` and
//! dropping the back-edge pointer `mov`.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

/// Dominating loop-invariant bound `end = base + 496` (31 * 16).
const DOM_BOUND_LOOP: &str = "
function %dom_bound(i64, f64x2) -> f64x2 apple_aarch64 {
block0(v0: i64, v1: f64x2):
    v2 = iconst.i64 496
    v3 = iadd v0, v2
    jump block1(v0, v1)

block1(v4: i64, v5: f64x2):
    v6 = load.f64x2 notrap aligned v4
    v7 = iconst.i64 16
    v8 = iadd v4, v7
    v9 = fadd v6, v5
    v10 = icmp ne v4, v3
    brif v10, block1(v8, v9), block2(v9)

block2(v11: f64x2):
    return v11
}";

/// Two-preheader loop where `end` arrives as a loop-invariant header parameter.
const PARAM_BOUND_LOOP: &str = "
function %param_bound(i64, i64, i32, f64x2) -> f64x2 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i32, v3: f64x2):
    brif v2, block1, block2

block1:
    v4 = iconst.i64 496
    v5 = iadd v0, v4
    jump block3(v0, v5, v3)

block2:
    v6 = iconst.i64 496
    v7 = iadd v1, v6
    jump block3(v1, v7, v3)

block3(v8: i64, v9: i64, v10: f64x2):
    v11 = load.f64x2 notrap aligned v8
    v12 = iconst.i64 16
    v13 = iadd v8, v12
    v14 = fadd v11, v10
    v15 = icmp ne v8, v9
    brif v15, block3(v13, v9, v14), block4(v14)

block4(v16: f64x2):
    return v16
}";

fn compile_vcode(clif: &str) -> String {
    if std::env::var_os("PLIRON_LATCH_EQ_INV").is_none() {
        // SAFETY: `PLIRON_LATCH_EQ_INV=0` overrides this to verify the test
        // fails without the transform.
        unsafe { std::env::set_var("PLIRON_LATCH_EQ_INV", "1"); }
    }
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

fn loop_body_lines<'a>(vcode: &'a str, clif_block: &str) -> Vec<&'a str> {
    let mut in_loop = false;
    let mut out = Vec::new();
    let marker = format!("; {clif_block}");
    for line in vcode.lines() {
        let t = line.trim();
        if t.contains(&marker) {
            in_loop = true;
            continue;
        }
        if in_loop {
            if t.starts_with("block") && t.contains(':') {
                break;
            }
            out.push(t);
        }
    }
    out
}

#[test]
fn dominating_bound_unlocks_postindex_and_drops_copy() {
    let vcode = compile_vcode(DOM_BOUND_LOOP);
    let body = loop_body_lines(&vcode, "block1");
    assert!(
        body.iter().any(|l| l.contains("ldr ") && l.contains("], #16")),
        "expected post-index `ldr q, [x], #16` in loop body:\n{vcode}"
    );
    assert!(
        !body.iter().any(|l| l.starts_with("add ") && l.contains("#16")),
        "expected no separate `add ..., #16` in loop body:\n{vcode}"
    );
    assert!(
        !body.iter().any(|l| l.starts_with("mov x")),
        "expected no pointer `mov` in loop body:\n{vcode}"
    );
}

#[test]
fn header_param_bound_unlocks_postindex_and_drops_copy() {
    let vcode = compile_vcode(PARAM_BOUND_LOOP);
    let body = loop_body_lines(&vcode, "block3");
    assert!(
        body.iter().any(|l| l.contains("ldr ") && l.contains("], #16")),
        "expected post-index `ldr q, [x], #16` in loop body:\n{vcode}"
    );
    assert!(
        !body.iter().any(|l| l.starts_with("add ") && l.contains("#16")),
        "expected no separate `add ..., #16` in loop body:\n{vcode}"
    );
    assert!(
        !body.iter().any(|l| l.starts_with("mov x")),
        "expected no pointer `mov` in loop body:\n{vcode}"
    );
}
