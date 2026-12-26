//! `PLIRON_VEC_BITPACK=1`: loopvec for bit-packing OR reductions
//! `acc |= (pred as T) << shift` where `pred` is a lane bool and `shift`
//! steps ±1 per iteration (LSB-first or MSB-first, aligned or unaligned).
//!
//! Run with `PLIRON_VEC_BITPACK=0` to verify the tests fail without the rule.

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings;
use cranelift_codegen::verify_function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{WideCaps, run};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};

fn knob() {
    if std::env::var_os("PLIRON_VEC_BITPACK").is_none() {
        unsafe { std::env::set_var("PLIRON_VEC_BITPACK", "1") };
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn run_vec(func: &mut Function, cmp64: bool, x64: bool) -> usize {
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let tcfg = TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: target_lexicon::PointerWidth::U64,
        page_size_align_log2: 12,
    };
    let bc = FxHashMap::default();
    let wc = WideCaps {
        vbits: 128,
        avx512bw: false,
        fma: false,
        sse2_only: false,
        ..WideCaps::BASE
    };
    let k = run(func, &mut an, "test", &na, tcfg, cmp64, x64, true, &bc, wc);
    let flags = settings::Flags::new(settings::builder());
    verify_function(func, &flags).unwrap_or_else(|e| panic!("verify failed: {e}\n{}", func.display()));
    k
}

fn same(before: &Function, after: &Function, trials: u32) {
    let s = check(
        before,
        after,
        &Facts::default(),
        &Config {
            trials,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("mismatch: {m:?}\n{}", after.display()));
    assert!(s.compared > 0, "no trial compared: {:?}", s.why);
}

/// `for i in 0..n { acc |= ((a[i] < k) as u64) << i }` with i32 elements.
const I32_TO_U64_DYN: &str = "function %bitpack_i32(i64, i64, i32, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i32, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// `for i in 0..n { acc |= ((a[i] < k) as u64) << i }` with i64 elements.
const I64_TO_U64_DYN: &str = "function %bitpack_i64(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 3
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i64 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// `for i in 0..n { acc |= ((a[i] < k) as u64) << i }` with i16 elements (chunked).
const I16_TO_U64_DYN: &str = "function %bitpack_i16(i64, i64, i16, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i16, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v5
    v13 = iadd v0, v12
    v14 = load.i16 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// `for i in 0..n { acc |= ((a[i] < k) as u64) << i }` with i8 elements (`i8x16`).
const I8_TO_U64_DYN: &str = "function %bitpack_i8(i64, i64, i8, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i8, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v13 = iadd v0, v10
    v14 = load.i8 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// `for i in 0..n { acc |= ((a[i] < k) as u32) << i }` with i32 -> u32.
const I32_TO_U32_DYN: &str = "function %bitpack_i32_u32(i64, i64, i32, i32) -> i32 {
block0(v0: i64, v1: i64, v2: i32, v3: i32):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i32):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i32 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i32):
    return v21
}";

/// MSB-first: `for i in 0..n { acc |= ((a[i] < k) as u64) << (63 - i) }`.
const I32_TO_U64_MSB: &str = "function %bitpack_msb(i64, i64, i32, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i32, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v8 = iconst.i64 63
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v22 = isub v8, v10
    v17 = ishl v16, v22
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// Dynamic unaligned start shift: `for i in 0..n { acc |= ((a[i] < k) as u64) << (start + i) }`.
const I32_TO_U64_UNALIGNED: &str = "function %bitpack_unaligned(i64, i64, i32, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i32, v3: i64, v9: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v22 = iadd v9, v10
    v17 = ishl v16, v22
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// Float predicate: `for i in 0..n { acc |= ((a[i] < k) as u64) << i }` with f32.
const F32_TO_U64: &str = "function %bitpack_f32(i64, i64, f32, i64) -> i64 {
block0(v0: i64, v1: i64, v2: f32, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.f32 notrap v13
    v15 = fcmp lt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

/// Non-mask bool: `for i in 0..n { acc |= ((a[i] & 1) as u64) << i }`.
const I32_LSB_TO_U64: &str = "function %bitpack_lsb(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v3: i64):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v8 = iconst.i32 1
    v7 = icmp ult v4, v1
    brif v7, block1(v4, v3), block2(v3)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = band v14, v8
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v1
    brif v20, block1(v19, v18), block2(v18)

block2(v21: i64):
    return v21
}";

#[test]
fn bitpack_i32_to_u64() {
    knob();
    let before = parse(I32_TO_U64_DYN);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_i64_to_u64() {
    knob();
    let before = parse(I64_TO_U64_DYN);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_i64_stays_scalar_without_cmp64() {
    knob();
    let mut after = parse(I64_TO_U64_DYN);
    assert_eq!(run_vec(&mut after, false, true), 0, "SSE2 baseline should not vectorize i64 icmp bitpack");
}

#[test]
fn bitpack_i16_to_u64_chunked() {
    knob();
    let before = parse(I16_TO_U64_DYN);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_i8_to_u64() {
    knob();
    let before = parse(I8_TO_U64_DYN);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_i32_to_u32() {
    knob();
    let before = parse(I32_TO_U32_DYN);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_msb_first() {
    knob();
    let before = parse(I32_TO_U64_MSB);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected MSB-first bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_unaligned_dynamic_shift() {
    knob();
    let before = parse(I32_TO_U64_UNALIGNED);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected unaligned bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_f32_mask() {
    knob();
    let before = parse(F32_TO_U64);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected f32 bitpack vectorization");
    same(&before, &after, 256);
}

#[test]
fn bitpack_non_mask_bool_lsb() {
    knob();
    let before = parse(I32_LSB_TO_U64);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected non-mask bool bitpack vectorization");
    same(&before, &after, 256);
}

/// Constant-64 post-tested loop whose exit block jumps to a successor that
/// reads the reduction result (`v18`): without `PLIRON_VEC_XLCSSA=1`,
/// `exit_bare` fails and `nm` rounds `63 & -16 = 48`; with `XLCSSA=1`,
/// `lcssa_close_exit` closes `block2` so `XARGS` splits the exit and the
/// vector loop covers all 64 iterations (`rem = 64 - 64`).
const I32_CONST64_MULTI_EXIT: &str = "function %bitpack_c64(i64, i32, i8) -> i64 {
block0(v0: i64, v2: i32, v3: i8):
    v4 = iconst.i64 0
    v5 = iconst.i64 1
    v6 = iconst.i64 2
    v7 = iconst.i64 64
    jump block1(v4, v4)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i32 notrap v13
    v15 = icmp slt v14, v2
    v16 = uextend.i64 v15
    v17 = ishl v16, v10
    v18 = bor v11, v17
    v19 = iadd v10, v5
    v20 = icmp ult v19, v7
    brif v20, block1(v19, v18), block2

block2:
    brif v3, block3, block4

block3:
    v21 = bnot v18
    return v21

block4:
    return v18
}";

#[test]
fn bitpack_const64_xlcssa_covers_all_64() {
    knob();
    if std::env::var_os("PLIRON_VEC_XLCSSA").is_none() {
        unsafe { std::env::set_var("PLIRON_VEC_XLCSSA", "1") };
    }
    let before = parse(I32_CONST64_MULTI_EXIT);
    let mut after = before.clone();
    assert!(run_vec(&mut after, true, false) > 0, "expected bitpack vectorization");
    // With XLCSSA=1, `block2` received an LCSSA param for `v18` and `exit_bare`
    // succeeded (emitting the `rem != 0` bypass, not rounding `64 - 1`).
    let txt = after.display().to_string();
    assert!(
        txt.contains("block2(v"),
        "expected XLCSSA to add block param on exit block:\n{txt}"
    );
    same(&before, &after, 256);
}
