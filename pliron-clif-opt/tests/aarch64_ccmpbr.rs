//! aarch64 conditional-compare branch chains (`PLIRON_CCMP`, default on):
//! a `brif` of a `bor`/`band` tree of three or more integer compares —
//! the shape clif-opt's `orcmp` pass emits for scan-loop equality
//! chains — lowers to one `cmp; ccmp; …; b.cc` flag chain instead of a
//! `cmp; cset` pair per compare plus `orr` links. Links may mix i32
//! and i64 compares (each `ccmp` carries its own width).

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_CCMP", "1") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("is_pic", "true").unwrap();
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

fn ccmps(a: &str) -> usize {
    a.lines()
        .filter(|l| l.trim_start().starts_with("ccmp "))
        .count()
}

fn csets(a: &str) -> usize {
    a.lines()
        .filter(|l| l.trim_start().starts_with("cset"))
        .count()
}

/// Four equality compares or-ed into one branch — the brotli
/// BrotliHistogramCombine scan-loop shape.
const BOR4: &str = "function %f(i64, i64, i64, i64, i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64):
    v10 = icmp eq v0, v1
    v11 = icmp eq v2, v3
    v12 = icmp eq v4, v5
    v13 = icmp eq v6, v7
    v14 = bor v10, v11
    v15 = bor v14, v12
    v16 = bor v15, v13
    brif v16, block1, block2
block1:
    return
block2:
    return
}";

/// Three compares and-ed (mixed condition codes).
const BAND3: &str = "function %f(i64, i64, i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    v10 = icmp ult v0, v1
    v11 = icmp eq v2, v3
    v12 = icmp sgt v4, v5
    v14 = band v10, v11
    v15 = band v14, v12
    brif v15, block1, block2
block1:
    return
block2:
    return
}";

/// Mixed i32/i64 compares in one or-chain: each link keeps its own width.
const MIXED: &str = "function %f(i64, i64, i32, i32, i64, i64) {
block0(v0: i64, v1: i64, v2: i32, v3: i32, v4: i64, v5: i64):
    v10 = icmp.i64 eq v0, v1
    v11 = icmp.i32 eq v2, v3
    v12 = icmp.i64 eq v4, v5
    v14 = bor v10, v11
    v15 = bor v14, v12
    brif v15, block1, block2
block1:
    return
block2:
    return
}";

/// Two compares: the pair rules' territory — the chain extern must not
/// fire, but the pair fusion still produces one `ccmp`.
const BOR2: &str = "function %f(i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = icmp eq v0, v1
    v11 = icmp eq v2, v3
    v14 = bor v10, v11
    brif v14, block1, block2
block1:
    return
block2:
    return
}";

/// A non-homogeneous tree (`bor` of a `band`) is not a chain.
const MIXOP: &str = "function %f(i64, i64, i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    v10 = icmp eq v0, v1
    v11 = icmp eq v2, v3
    v12 = icmp eq v4, v5
    v14 = band v10, v11
    v15 = bor v14, v12
    brif v15, block1, block2
block1:
    return
block2:
    return
}";

/// Narrow (i8) leaves can't use the reg/reg `ccmp` form.
const NARROW: &str = "function %f(i8, i8, i8, i8, i8, i8) {
block0(v0: i8, v1: i8, v2: i8, v3: i8, v4: i8, v5: i8):
    v10 = icmp eq v0, v1
    v11 = icmp eq v2, v3
    v12 = icmp eq v4, v5
    v14 = bor v10, v11
    v15 = bor v14, v12
    brif v15, block1, block2
block1:
    return
block2:
    return
}";

/// uextend-wrapped bool leaves (the value-context combination shape).
const UEXT: &str = "function %f(i64, i64, i64, i64, i64, i64) {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64):
    v10 = icmp eq v0, v1
    v11 = icmp eq v2, v3
    v12 = icmp eq v4, v5
    v20 = uextend.i32 v10
    v21 = uextend.i32 v11
    v22 = uextend.i32 v12
    v14 = bor.i32 v20, v21
    v15 = bor.i32 v14, v22
    brif v15, block1, block2
block1:
    return
block2:
    return
}";

#[test]
fn bor4_is_one_flag_chain() {
    let a = asm(BOR4);
    assert_eq!(ccmps(&a), 3, "want 3 `ccmp` after the `cmp`:\n{a}");
    assert_eq!(csets(&a), 0, "no compare materializes a bool:\n{a}");
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("orr ")),
        "no `orr` links left:\n{a}"
    );
}

#[test]
fn band3_mixed_cc_fuses() {
    let a = asm(BAND3);
    assert_eq!(ccmps(&a), 2, "want 2 `ccmp` after the `cmp`:\n{a}");
    assert_eq!(csets(&a), 0, "no compare materializes a bool:\n{a}");
}

#[test]
fn mixed_width_chain_keeps_widths() {
    let a = asm(MIXED);
    assert_eq!(ccmps(&a), 2, "want 2 `ccmp`:\n{a}");
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("ccmp w")),
        "the i32 link compares in 32-bit:\n{a}"
    );
}

#[test]
fn two_leaves_stay_on_pair_rules() {
    let a = asm(BOR2);
    assert_eq!(ccmps(&a), 1, "pair fusion covers two compares:\n{a}");
}

#[test]
fn heterogeneous_tree_declines() {
    let a = asm(MIXOP);
    // A `bor` of `band` can't be one chain; at most the inner `band`
    // pair fuses through the value-context rules.
    assert!(ccmps(&a) <= 1, "no long chain for mixed ops:\n{a}");
}

#[test]
fn narrow_leaves_decline() {
    let a = asm(NARROW);
    assert_eq!(ccmps(&a), 0, "i8 leaves can't chain:\n{a}");
}

#[test]
fn uextend_wrapped_leaves_fuse() {
    let a = asm(UEXT);
    assert_eq!(ccmps(&a), 2, "uextend-wrapped leaves still chain:\n{a}");
}
