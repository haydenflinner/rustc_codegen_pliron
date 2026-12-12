//! x86-64 post-register-allocation spill-reload folding: a reload that is
//! used once by a read-only integer ALU memory operand and whose destination
//! register is overwritten before any later read becomes `op off(%rsp), ...`.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn asm(clif: &str) -> String {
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
        s += &format!("    v{next} = {clif_op} v{acc}, v{i}\n");
        acc = next;
        next += 1;
        if duplicate {
            s += &format!("    v{next} = {clif_op} v{acc}, v{i}\n");
            acc = next;
            next += 1;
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
fn reused_reloaded_register_is_not_unsoundly_folded() {
    // Every input is consumed twice in a row. When regalloc keeps the first
    // reload in the same register for the second use, the fold must retain
    // that reload; equivalently, this shape must continue to contain some
    // explicit `%rsp` reloads and still compute the doubled sum exactly.
    let src = chain_src(24, "iadd", true);
    let a = asm(&src);
    let reloads = a
        .lines()
        .filter(|l| {
            let l = l.trim();
            l.starts_with("movq") && l.contains("(%rsp), %r")
        })
        .count();
    assert!(reloads > 0, "duplicate-use shape lost every reload:\n{a}");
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
