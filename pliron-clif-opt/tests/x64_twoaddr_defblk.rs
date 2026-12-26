//! x86-64 `PLIRON_X64_TWOADDR_DEFBLK=1`: tie commutative integer two-address
//! ops (`imul`, `band`, `bor`, `bxor`) to the rhs `y` when `y` is a single-use
//! register value defined in the current block and `x` is defined in a
//! different block (e.g. a loop-invariant factor with a single static use
//! inside a loop, like `memchr`'s Rabin-Karp `hash_mul * byte`).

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

/// Rabin-Karp rolling-hash loop: `v1` (`hash_mul`, defined in `block0`) has
/// only ONE static use in the function — inside `block1` as the LHS of
/// `imul.i32 v1, v6` where `v6 = uload8.i32 [ptr]` dies at `imul`.
/// Without `PLIRON_X64_TWOADDR_DEFBLK=1`, Cranelift emits `movq %rsi, %tmp;
/// imull %r, %tmp` on every iteration; with it, `imull %esi, %r` overwrites
/// dead `v6` directly with zero copy.
const RK_IMUL: &str = "function %rk(i64, i32, i64, i32) -> i32 system_v {
block0(v0: i64, v1: i32, v2: i64, v3: i32):
    jump block1(v0, v3)
block1(v4: i64, v5: i32):
    v6 = uload8.i32 notrap v4
    v7 = imul.i32 v1, v6
    v8 = isub.i32 v5, v7
    v9 = iconst.i64 1
    v10 = iadd.i64 v4, v9
    v11 = icmp ult v10, v2
    brif v11, block1(v10, v8), block2(v8)
block2(v12: i32):
    return v12
}";

#[test]
fn imul_ties_in_block_dead_rhs_over_loop_invariant_lhs() {
    if std::env::var_os("PLIRON_X64_TWOADDR_DEFBLK").is_none() {
        unsafe { std::env::set_var("PLIRON_X64_TWOADDR_DEFBLK", "1") };
    }
    let vcode = compile_x64(RK_IMUL);
    // Find block1's body in vcode: there must be no `movq`/`movl` copy
    // preceding `imull` inside the loop body.
    let lines: Vec<&str> = vcode.lines().collect();
    let imul_idx = lines
        .iter()
        .position(|l| l.trim_start().starts_with("imull "))
        .unwrap_or_else(|| panic!("expected imull in vcode:\n{vcode}"));
    let prev = lines[imul_idx.saturating_sub(1)].trim();
    assert!(
        !prev.starts_with("movq ") && !prev.starts_with("movl "),
        "unexpected copy `{prev}` before `{}`:\n{vcode}",
        lines[imul_idx].trim()
    );
}

/// Negative case: `v5` (the loop-carried accumulator) is defined in `block1`
/// (same loop depth as `block2`), while `v9` is computed in `block2` and ORed
/// into `v5`. Tying `orl` to `v9` instead of `v5` would break loop-carried
/// accumulator coalescing (`collect_bool` / `BooleanArray::from_unary`).
const SAME_LOOP_ACC: &str = "function %acc(i64, i64, i32) -> i32 system_v {
block0(v0: i64, v1: i64, v2: i32):
    jump block1(v0, v2)
block1(v4: i64, v5: i32):
    v6 = uload8.i32 notrap v4
    v7 = iconst.i32 0
    v8 = icmp ne v6, v7
    brif v8, block2, block4(v6)
block2:
    v16 = iconst.i32 3
    v9 = ishl.i32 v6, v16
    v10 = bor.i32 v5, v9
    v12 = iconst.i64 1
    v13 = iadd.i64 v4, v12
    v14 = icmp ult v13, v1
    brif v14, block1(v13, v10), block4(v10)
block4(v15: i32):
    return v15
}";

#[test]
fn preserves_same_loop_accumulator_coalescing() {
    if std::env::var_os("PLIRON_X64_TWOADDR_DEFBLK").is_none() {
        unsafe { std::env::set_var("PLIRON_X64_TWOADDR_DEFBLK", "1") };
    }
    let vcode = compile_x64(SAME_LOOP_ACC);
    // `block2` is at the same loop depth as `block1` (where `v5` is defined),
    // so `orl` must stay tied to `v5` without a `mov` copy back into `v5`.
    let b2 = vcode
        .split("; block2\n")
        .nth(1)
        .and_then(|s| s.split("\nblock").next())
        .expect("block2 present");
    assert!(
        !b2.contains("movl ") && !b2.contains("movq "),
        "unexpected mov in same-loop accumulator arm:\n{vcode}"
    );
}
