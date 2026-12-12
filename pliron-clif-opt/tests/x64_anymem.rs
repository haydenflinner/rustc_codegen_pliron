//! x86-64 allocation-time spill-operand folding: read-only `GprMem` operands
//! of integer ALU/compare/test/cmov/imul instructions use regalloc2 `Any`
//! constraints, so a spilled value can remain in its spill slot and the operand
//! is emitted directly as `op off(%rsp), ...` with no reload instruction.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm_opts(clif: &str, isa_settings: &[&str]) -> String {
    // Every test in this binary sets the same values before its first compile;
    // the implementation reads them through one-shot statics.
    unsafe {
        std::env::set_var("PLIRON_X64_ANYMEM", "1");
        std::env::set_var("PLIRON_X64_ANYMEM_XMM", "1");
        std::env::set_var("PLIRON_X64_RELOADFOLD", "0");
        std::env::set_var("PLIRON_RA_CHECK", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    for feature in isa_settings {
        isa_b.enable(feature).unwrap();
    }
    let isa = isa_b.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn asm(clif: &str) -> String {
    asm_opts(clif, &[])
}

fn chain_src(n: usize, clif_op: &str, duplicate: bool) -> String {
    let params = (0..n).map(|_| "i64").collect::<Vec<_>>().join(", ");
    let args = (0..n)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut s = format!("function %f({params}) -> i64 {{\nblock0({args}):\n");
    let mut next = n;
    let mut acc = 0;
    for i in 1..n {
        for _ in 0..if duplicate { 2 } else { 1 } {
            if clif_op == "iadd" {
                // Plain `iadd` lowers to the `lea` pseudo-instruction on x64;
                // address generation cannot consume the *contents* of a spill
                // slot. `uadd_overflow` with an unused carry still has exactly
                // the same wrapping sum but lowers through the real `add`
                // forms whose read-only r/m operand is memory-capable.
                s += &format!("    v{next}, v{} = uadd_overflow v{acc}, v{i}\n", next + 1);
                acc = next;
                next += 2;
            } else {
                s += &format!("    v{next} = {clif_op} v{acc}, v{i}\n");
                acc = next;
                next += 1;
            }
        }
    }
    s += &format!("    return v{acc}\n}}\n");
    s
}

fn folded_rsp_ops(asm: &str, base: &str) -> usize {
    asm.lines()
        .filter(|l| {
            let l = l.trim();
            let Some(mnem) = l.split_whitespace().next() else {
                return false;
            };
            mnem.starts_with(base) && l.contains("(%rsp)")
        })
        .count()
}

fn bool_chain_src(n: usize, test_form: bool) -> String {
    let params = (0..n).map(|_| "i64").collect::<Vec<_>>().join(", ");
    let args = (0..n)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut s = format!("function %f({params}) -> i64 {{\nblock0({args}):\n");
    let mut next = n;
    let zero_src = if test_form {
        let z = next;
        s += &format!("    v{z} = iconst.i64 0\n");
        next += 1;
        format!("v{z}")
    } else {
        String::new()
    };
    let mut bools = Vec::new();
    for i in (0..n).step_by(2) {
        if test_form {
            let masked = next;
            next += 1;
            s += &format!("    v{masked} = band v{i}, v{}\n", i + 1);
            s += &format!("    v{next} = icmp ne v{masked}, {zero_src}\n");
        } else {
            s += &format!("    v{next} = icmp ult v{i}, v{}\n", i + 1);
        }
        bools.push(next);
        next += 1;
    }
    let mut acc = bools[0];
    for &b in &bools[1..] {
        s += &format!("    v{next} = band v{acc}, v{b}\n");
        acc = next;
        next += 1;
    }
    s += &format!("    v{next} = uextend.i64 v{acc}\n    return v{next}\n}}\n");
    s
}

fn select_chain_src(n: usize) -> String {
    let params = (0..n).map(|_| "i64").collect::<Vec<_>>().join(", ");
    let args = (0..n)
        .map(|i| format!("v{i}: i64"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut s = format!("function %f({params}) -> i64 {{\nblock0({args}):\n");
    let mut next = n;
    let mut selected = Vec::new();
    for i in (0..n).step_by(4) {
        s += &format!("    v{next} = icmp ult v{i}, v{}\n", i + 1);
        let cond = next;
        next += 1;
        s += &format!("    v{next} = select v{cond}, v{}, v{}\n", i + 2, i + 3);
        selected.push(next);
        next += 1;
    }
    let mut acc = selected[0];
    for &x in &selected[1..] {
        s += &format!("    v{next} = iadd v{acc}, v{x}\n");
        acc = next;
        next += 1;
    }
    s += &format!("    return v{acc}\n}}\n");
    s
}

#[test]
fn high_pressure_integer_ops_fold_spill_reloads() {
    for (clif_op, base) in [
        ("isub", "sub"),
        ("band", "and"),
        ("bor", "or"),
        ("bxor", "xor"),
        ("iadd", "add"),
    ] {
        let a = asm(&chain_src(24, clif_op, false));
        assert!(
            folded_rsp_ops(&a, base) > 0,
            "no folded {base} memory operands:\n{a}"
        );
    }
}

#[test]
fn folded_high_pressure_adds_execute_correctly() {
    let src = chain_src(24, "iadd", false);
    let code = jtcommon::compile(&src);
    type F = extern "C" fn(
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) -> i64;
    let f: F = unsafe { std::mem::transmute(code.entry()) };
    let xs: [i64; 24] = [
        3, -7, 11, 19, -23, 29, 31, -37, 41, 43, -47, 53, 59, -61, 67, 71, -73, 79, 83, -89, 97,
        101, -103, 107,
    ];
    let got = f(
        xs[0], xs[1], xs[2], xs[3], xs[4], xs[5], xs[6], xs[7], xs[8], xs[9], xs[10], xs[11],
        xs[12], xs[13], xs[14], xs[15], xs[16], xs[17], xs[18], xs[19], xs[20], xs[21], xs[22],
        xs[23],
    );
    let want = xs.iter().fold(0i64, |a, x| a.wrapping_add(*x));
    assert_eq!(got, want);
}

#[test]
fn duplicate_uses_execute_from_memory_without_reloads() {
    // Unlike post-allocation reload folding, allocation-time `Any` operands do
    // not need the reloaded register to die after one use. Every use of a
    // spilled input in this shape is independently memory-capable.
    let src = chain_src(24, "iadd", true);
    let a = asm(&src);
    assert!(
        folded_rsp_ops(&a, "add") > 0,
        "duplicate-use shape has no anymem operands:\n{a}"
    );
    let code = jtcommon::compile(&src);
    type F = extern "C" fn(
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) -> i64;
    let f: F = unsafe { std::mem::transmute(code.entry()) };
    let got = f(
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
    );
    let want = 1 + (2..=24).map(|x| 2 * x as i64).sum::<i64>();
    assert_eq!(got, want);
}

#[test]
fn high_pressure_cmp_test_and_cmov_fold_spill_reloads() {
    let cmp = asm(&bool_chain_src(24, false));
    assert!(
        folded_rsp_ops(&cmp, "cmp") > 0,
        "no folded cmp memory operands:\n{cmp}"
    );
    let test = asm(&bool_chain_src(24, true));
    assert!(
        folded_rsp_ops(&test, "test") > 0,
        "no folded test memory operands:\n{test}"
    );
    let cmov = asm(&select_chain_src(24));
    assert!(
        folded_rsp_ops(&cmov, "cmov") > 0,
        "no folded cmov memory operands:\n{cmov}"
    );
}

fn mul_chain_src(n: usize) -> String {
    chain_src(n, "imul", false)
}

#[test]
fn high_pressure_imul_folds_spilled_multiplicand() {
    let a = asm(&mul_chain_src(24));
    assert!(
        folded_rsp_ops(&a, "imul") > 0,
        "no folded imul memory operands:\n{a}"
    );
}

fn narrow_chain_src(n: usize, ty: &str) -> String {
    chain_src(n, "iadd", false).replace("i64", ty)
}

#[test]
fn narrow_widths_use_exact_low_width_spill_reads() {
    for (ty, base) in [("i8", "add"), ("i16", "add"), ("i32", "addl")] {
        let a = asm(&narrow_chain_src(24, ty));
        assert!(
            folded_rsp_ops(&a, base) > 0,
            "no folded {base} memory operands:\n{a}"
        );
    }
}

#[test]
fn narrow_i32_execution_matches_wraparound_semantics() {
    let src = narrow_chain_src(24, "i32");
    let a = asm(&src);
    assert!(
        folded_rsp_ops(&a, "addl") > 0,
        "no i32 anymem operand:\n{a}"
    );
    let code = jtcommon::compile(&src);
    type F = extern "C" fn(
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
    ) -> i32;
    let f: F = unsafe { std::mem::transmute(code.entry()) };
    let xs: [i32; 24] = [
        0x4000_0001,
        -7,
        11,
        0x3000_0000,
        -23,
        29,
        31,
        -37,
        0x2000_0000,
        43,
        -47,
        53,
        59,
        -61,
        67,
        71,
        -73,
        79,
        83,
        -89,
        97,
        101,
        -103,
        107,
    ];
    let got = f(
        xs[0], xs[1], xs[2], xs[3], xs[4], xs[5], xs[6], xs[7], xs[8], xs[9], xs[10], xs[11],
        xs[12], xs[13], xs[14], xs[15], xs[16], xs[17], xs[18], xs[19], xs[20], xs[21], xs[22],
        xs[23],
    );
    let want = xs.iter().fold(0i32, |a, x| a.wrapping_add(*x));
    assert_eq!(got, want);
}

/// Eight arguments produce 28 independent FP/vector values, all live when the
/// dependent arithmetic chain starts. With only 16 xmm/ymm registers some of
/// those values must spill; the chain then consumes exactly one of them at a
/// time, which is the allocation-time ANYMEM shape.
fn fp_pressure_src(ty: &str, ops: &[&str]) -> String {
    let params = (0..8).map(|_| ty).collect::<Vec<_>>().join(", ");
    let args = (0..8)
        .map(|i| format!("v{i}: {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut s = format!("function %f({params}) -> {ty} {{\nblock0({args}):\n");
    for i in 0..28 {
        s += &format!(
            "    v{} = fadd v{}, v{}\n",
            20 + i,
            i % 8,
            (i / 8 + i + 1) % 8
        );
    }
    let mut acc = 20;
    let mut next = 48;
    for i in 1..28 {
        let op = ops[(i - 1) % ops.len()];
        s += &format!("    v{next} = {op} v{acc}, v{}\n", 20 + i);
        acc = next;
        next += 1;
    }
    s += &format!("    return v{acc}\n}}\n");
    s
}

#[test]
fn scalar_f32_spills_fold_into_sse_arithmetic() {
    let a = asm_opts(
        &fp_pressure_src("f32", &["fadd", "fsub", "fmul", "fdiv"]),
        &["has_avx"],
    );
    let n = folded_rsp_ops(&a, "vaddss")
        + folded_rsp_ops(&a, "addss")
        + folded_rsp_ops(&a, "vsubss")
        + folded_rsp_ops(&a, "subss")
        + folded_rsp_ops(&a, "vmulss")
        + folded_rsp_ops(&a, "mulss")
        + folded_rsp_ops(&a, "vdivss")
        + folded_rsp_ops(&a, "divss");
    assert!(n >= 4, "expected scalar f32 memory operands:\n{a}");
}

#[test]
fn scalar_f64_spills_fold_into_sse_arithmetic() {
    let a = asm_opts(
        &fp_pressure_src("f64", &["fadd", "fsub", "fmul", "fdiv"]),
        &["has_avx"],
    );
    let n = folded_rsp_ops(&a, "vaddsd")
        + folded_rsp_ops(&a, "addsd")
        + folded_rsp_ops(&a, "vsubsd")
        + folded_rsp_ops(&a, "subsd")
        + folded_rsp_ops(&a, "vmulsd")
        + folded_rsp_ops(&a, "mulsd")
        + folded_rsp_ops(&a, "vdivsd")
        + folded_rsp_ops(&a, "divsd");
    assert!(n >= 4, "expected scalar f64 memory operands:\n{a}");
}

#[test]
fn scalar_spills_fold_into_vex_avx_arithmetic() {
    let a = asm_opts(
        &fp_pressure_src("f32", &["fadd", "fsub", "fmul", "fdiv"]),
        &["has_avx"],
    );
    let n = folded_rsp_ops(&a, "vaddss")
        + folded_rsp_ops(&a, "vsubss")
        + folded_rsp_ops(&a, "vmulss")
        + folded_rsp_ops(&a, "vdivss");
    assert!(n >= 4, "expected scalar VEX memory operands:\n{a}");
}

#[test]
fn packed_f32x4_spills_fold_into_vex_avx() {
    let a = asm_opts(&fp_pressure_src("f32x4", &["fadd", "fmul"]), &["has_avx"]);
    let n = folded_rsp_ops(&a, "vaddps") + folded_rsp_ops(&a, "vmulps");
    assert!(n >= 4, "expected xmm VEX memory operands:\n{a}");
}

static WIDE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn packed_f32x8_spills_fold_into_vex_avx2() {
    use core::sync::atomic::Ordering;
    use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
    let src = fp_pressure_src("f32x8", &["fadd", "fmul"]);
    let _guard = WIDE_LOCK.lock().unwrap();
    WIDE_VECTOR_BITS.store(256, Ordering::Relaxed);
    let a = asm_opts(&src, &["has_avx", "has_avx2"]);
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    let n = folded_rsp_ops(&a, "vaddps") + folded_rsp_ops(&a, "vmulps");
    assert!(n >= 4, "expected ymm VEX memory operands:\n{a}");
}

#[test]
fn scalar_f32_high_pressure_execution_is_bit_exact() {
    let src = fp_pressure_src("f32", &["fadd"]);
    let code = jtcommon::compile_func_opts(jtcommon::parse(&src), "speed", &[("has_avx", "true")]);
    let f: extern "C" fn(f32, f32, f32, f32, f32, f32, f32, f32) -> f32 =
        unsafe { std::mem::transmute(code.entry()) };
    let x = [1.25f32, -3.5, 0.125, 17.0, -0.5, 8.75, 1024.0, -33.0];
    let got = f(x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7]);
    let mut vals = [0.0f32; 28];
    for i in 0..28 {
        vals[i] = x[i % 8] + x[(i / 8 + i + 1) % 8];
    }
    let mut want = vals[0];
    for v in &vals[1..] {
        want += *v;
    }
    assert_eq!(got.to_bits(), want.to_bits());
}

/// Same pressure shape for an integer value produced early, narrowed to i8,
/// and zero-extended only after the long chain. `uextend` should consume the
/// spilled byte directly through `movz*`.
fn movz_pressure_src() -> String {
    let mut s = String::from(
        "function %f(i64, i64, i64, i64, i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64, v7: i64):
",
    );
    for i in 0..28 {
        s += &format!(
            "    v{} = band v{}, v{}\n",
            20 + i,
            i % 7,
            (i / 7 + i + 1) % 7
        );
    }
    s += "    v60 = ireduce.i8 v7\n";
    let mut acc = 20;
    let mut next = 63;
    for i in 1..28 {
        s += &format!(
            "    v{next}, v{} = uadd_overflow v{acc}, v{}\n",
            next + 1,
            20 + i
        );
        acc = next;
        next += 2;
    }
    s += &format!("    v{next} = uextend.i64 v60\n");
    s += &format!(
        "    v{}, v{} = uadd_overflow v{acc}, v{next}\n",
        next + 1,
        next + 2
    );
    s += &format!("    return v{}\n}}\n", next + 1);
    s
}

#[test]
fn zero_extend_spill_folds_into_movzx() {
    let a = asm(&movz_pressure_src());
    assert!(
        folded_rsp_ops(&a, "movzb") + folded_rsp_ops(&a, "movzw") > 0,
        "expected a folded movz memory operand:\n{a}"
    );
}
