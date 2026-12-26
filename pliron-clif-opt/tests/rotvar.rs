//! `PLIRON_ROTVAR=1` (HD §2-11): variable rotate recognition
//! `(x << s) | (x >>u (W - s)) -> rotl(x, s)` (and `rotr` / `ineg` mirrors).

use cranelift_codegen::Context;
use cranelift_codegen::ir::{Function, Opcode};
use cranelift_codegen::settings::{self, Configurable};

fn optimize(clif: &str) -> Function {
    unsafe { std::env::set_var("PLIRON_ROTVAR", "1") };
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

fn has_op(f: &Function, op: Opcode) -> bool {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .any(|i| f.dfg.insts[i].opcode() == op)
}

#[test]
fn folds_variable_rotl_and_rotr_i64_i32() {
    let rotl64 = "
function %rotl64(i64, i32) -> i64 {
block0(v0: i64, v1: i32):
    v2 = ishl v0, v1
    v3 = iconst.i32 64
    v4 = isub v3, v1
    v5 = ushr v0, v4
    v6 = bor v2, v5
    return v6
}";
    let f = optimize(rotl64);
    assert!(has_op(&f, Opcode::Rotl), "{f}");

    let rotr32 = "
function %rotr32(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v2 = ushr v0, v1
    v3 = ineg v1
    v4 = ishl v0, v3
    v5 = bor v4, v2
    return v5
}";
    let f = optimize(rotr32);
    assert!(has_op(&f, Opcode::Rotr), "{f}");
}

#[test]
fn rejects_wrong_width_constant() {
    let bad = "
function %bad(i64, i32) -> i64 {
block0(v0: i64, v1: i32):
    v2 = ishl v0, v1
    v3 = iconst.i32 63
    v4 = isub v3, v1
    v5 = ushr v0, v4
    v6 = bor v2, v5
    return v6
}";
    let f = optimize(bad);
    assert!(!has_op(&f, Opcode::Rotl), "{f}");
    assert!(!has_op(&f, Opcode::Rotr), "{f}");
}
