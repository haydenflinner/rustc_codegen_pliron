//! `PLIRON_XORSEL=1` (HD §2-12): branchless XOR-mask select
//! `y ^ ((x ^ y) & -cond) -> select(cond, x, y)`, which existing `selects.isle`
//! rules collapse to `smin`/`smax`/`umin`/`umax`.

use cranelift_codegen::Context;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};

fn optimize(clif: &str) -> Function {
    unsafe { std::env::set_var("PLIRON_XORSEL", "1") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(flags)
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.optimize(&*isa, &mut cranelift_codegen::control::ControlPlane::default())
        .unwrap();
    ctx.func
}

fn has_op(f: &Function, op: Opcode) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == op)
}

#[test]
fn folds_smin_and_umax_xor_hack_i64() {
    let min_clif = "
function %min_hack(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = bxor v0, v1
    v3 = icmp slt v0, v1
    v4 = uextend.i64 v3
    v5 = ineg v4
    v6 = band v2, v5
    v7 = bxor v6, v1
    return v7
}";
    let f = optimize(min_clif);
    assert!(has_op(&f, Opcode::Smin), "{f}");
    assert!(!has_op(&f, Opcode::Bxor), "{f}");

    let max_clif = "
function %max_hack(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = bxor v1, v0
    v3 = icmp ult v0, v1
    v4 = uextend.i64 v3
    v5 = ineg v4
    v6 = band v2, v5
    v7 = bxor v6, v0
    return v7
}";
    let f = optimize(max_clif);
    assert!(has_op(&f, Opcode::Umax), "{f}");
    assert!(!has_op(&f, Opcode::Bxor), "{f}");
}

#[test]
fn folds_i32_and_i8_xor_hack() {
    let i32_clif = "
function %min32(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = bxor v0, v1
    v3 = icmp slt v0, v1
    v4 = uextend.i32 v3
    v5 = ineg v4
    v6 = band v5, v2
    v7 = bxor v1, v6
    return v7
}";
    let f = optimize(i32_clif);
    assert!(has_op(&f, Opcode::Smin), "{f}");

    let i8_clif = "
function %min8(i8, i8) -> i8 {
block0(v0: i8, v1: i8):
    v2 = bxor v0, v1
    v3 = icmp slt v0, v1
    v4 = ineg v3
    v5 = band v2, v4
    v6 = bxor v5, v1
    return v6
}";
    let f = optimize(i8_clif);
    assert!(has_op(&f, Opcode::Smin), "{f}");
}

#[test]
fn leaves_non_boolean_mask_alone() {
    let clif = "
function %not_hack(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = bxor v0, v1
    v4 = ineg v2
    v5 = band v3, v4
    v6 = bxor v5, v1
    return v6
}";
    let f = optimize(clif);
    assert!(!has_op(&f, Opcode::Select), "{f}");
    assert!(!has_op(&f, Opcode::Smin), "{f}");
    assert!(has_op(&f, Opcode::Bxor), "{f}");
}
