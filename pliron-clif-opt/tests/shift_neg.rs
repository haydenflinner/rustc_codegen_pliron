//! `PLIRON_SHIFT_NEG=1`: modulo-width shift-count negation on wrapping
//! shifts/rotates (`(K - y) -> -y`, `((K - a) - b) -> -(a + b)`,
//! `(K + y) -> y` whenever `K` is a non-zero multiple of `ty.bits()`).

use cranelift_codegen::Context;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};

fn optimize(clif: &str) -> Function {
    if std::env::var_os("PLIRON_SHIFT_NEG").is_none() {
        unsafe { std::env::set_var("PLIRON_SHIFT_NEG", "1") };
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    ctx.func
}

fn count_op(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

#[test]
fn folds_width_sub_and_double_sub_with_cse() {
    // `x >> (64 - y)` -> `x >> (-y)` (no `isub`, uses `ineg`).
    let single = "
function %single(i64, i32) -> i64 {
block0(v0: i64, v1: i32):
    v2 = iconst.i32 64
    v3 = isub v2, v1
    v4 = ushr v0, v3
    return v4
}";
    let f = optimize(single);
    assert_eq!(count_op(&f, Opcode::Isub), 0, "{f}");
    assert_eq!(count_op(&f, Opcode::Ineg), 1, "{f}");

    // Bit-reader shape: `(x >> (64 - consumed - n))` alongside `consumed + n`
    // in `i8` feeding `ushr.i64` -> single `iadd` CSE'd with `consumed + n`,
    // single `ineg`, zero `isub`s.
    let reader = "
function %reader(i64, i8, i8) -> i64, i8 {
block0(v0: i64, v1: i8, v2: i8):
    v3 = iconst.i8 64
    v4 = isub v3, v1
    v5 = isub v4, v2
    v6 = ushr v0, v5
    v7 = iadd v1, v2
    return v6, v7
}";
    let f = optimize(reader);
    assert_eq!(count_op(&f, Opcode::Isub), 0, "{f}");
    assert_eq!(count_op(&f, Opcode::Ineg), 1, "{f}");
    assert_eq!(count_op(&f, Opcode::Iadd), 1, "{f}");

    // `x << (32 + y)` on `i32` -> `x << y` (no `iadd`).
    let add_w = "
function %add_w(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = iconst.i32 32
    v3 = iadd v2, v1
    v4 = ishl v0, v3
    return v4
}";
    let f = optimize(add_w);
    assert_eq!(count_op(&f, Opcode::Iadd), 0, "{f}");
}

#[test]
fn rejects_non_multiple_of_width() {
    // 63 is not a multiple of 64; 32 is not a multiple of 64.
    for k in [63, 32] {
        let clif = format!(
            "
function %bad(i64, i32) -> i64 {{
block0(v0: i64, v1: i32):
    v2 = iconst.i32 {k}
    v3 = isub v2, v1
    v4 = ushr v0, v3
    return v4
}}"
        );
        let f = optimize(&clif);
        assert_eq!(count_op(&f, Opcode::Isub), 1, "k={k} must not fold:\n{f}");
        assert_eq!(count_op(&f, Opcode::Ineg), 0, "k={k} must not fold:\n{f}");
    }
}
