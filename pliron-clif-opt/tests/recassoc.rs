//! `PLIRON_RECASSOC`: in a one-block loop carrying a vector, add/sub trees
//! that mix the carried value with this trip's values are regrouped so the
//! carried value enters last (png's Paeth `pc = |(a - c) + (b - c)|` as
//! `a + ((b - c) - c)`). Here `v3` is carried: `(b - c) + (a - c)` must read
//! `v3` directly, and `b - ((x + c))` with `x` on the chain must become
//! `(b - c) - x`; both checked in the interpreter.

use cranelift_codegen::ir::{InstructionData, Opcode, Value, ValueDef};

const SRC: &str = "function %f(i64, i16x8) -> i16x8 {
block0(v0: i64, v20: i16x8):
    v1 = iconst.i64 0
    jump block1(v1, v20)
block1(v2: i64, v3: i16x8):
    v4 = load.i16x8 notrap v0
    v5 = load.i16x8 notrap v0+16
    v6 = isub v3, v5
    v7 = isub v4, v5
    v8 = iadd v7, v6
    v9 = iabs v6
    v10 = iadd v8, v9
    v13 = iadd v10, v5
    v14 = isub v4, v13
    v15 = iconst.i64 1
    v16 = iadd v2, v15
    v17 = iconst.i64 7
    v18 = icmp ult v16, v17
    brif v18, block1(v16, v14), block2
block2:
    return v14
}";

fn def(f: &cranelift_codegen::ir::Function, v: u32) -> (Opcode, Value, Value) {
    let v = f.dfg.resolve_aliases(Value::from_u32(v));
    let ValueDef::Result(i, _) = f.dfg.value_def(v) else { panic!("v{v} is a param") };
    match f.dfg.insts[i] {
        InstructionData::Binary { opcode, args } => (opcode, args[0], args[1]),
        _ => panic!("{}", f.dfg.display_inst(i)),
    }
}

#[test]
fn carried_vector_enters_its_add_sub_tree_last() {
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    let n = pliron_clif_opt::recassoc::run(&mut f);
    assert_eq!(n, 2, "{}", f.display());
    let v3 = Value::from_u32(3);
    let (op, a, _) = def(&f, 8);
    assert!(op == Opcode::Iadd && a == v3, "v8 does not take v3 first:\n{}", f.display());
    let (op, _, b) = def(&f, 14);
    assert!(op == Opcode::Isub && b == Value::from_u32(10), "v14 is not (b - c) - v10:\n{}", f.display());
    let cfg = pliron_clif_opt::diffcheck::Config { trials: 64, ..Default::default() };
    if let Err(m) = pliron_clif_opt::diffcheck::check(&before, &f, &pliron_clif_opt::diffcheck::Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}

#[test]
fn a_loop_without_a_carried_vector_is_left_alone() {
    // `v3` is passed this trip's load: not a recurrence.
    let src = SRC.replace("brif v18, block1(v16, v14)", "brif v18, block1(v16, v4)");
    let mut f = cranelift_reader::parse_functions(&src).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::recassoc::run(&mut f), 0, "{}", f.display());
}

#[test]
fn a_header_and_latch_loop_is_regrouped_too() {
    // `slprec`'s loops reach the step as a header test and a body that
    // branches back (the form png's Paeth unfilter has there).
    let src = "function %f(i64, i16x8, i64) -> i16x8 {
block0(v0: i64, v20: i16x8, v21: i64):
    v1 = iconst.i64 0
    jump block1(v1, v20)
block1(v2: i64, v3: i16x8):
    v18 = icmp ult v2, v21
    brif v18, block3, block2
block3:
    v4 = load.i16x8 notrap v0
    v5 = load.i16x8 notrap v0+16
    v6 = isub v3, v5
    v7 = isub v4, v5
    v8 = iadd v7, v6
    v9 = iabs v8
    v15 = iconst.i64 1
    v16 = iadd v2, v15
    jump block1(v16, v9)
block2:
    return v3
}";
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    assert_eq!(pliron_clif_opt::recassoc::run(&mut f), 1, "{}", f.display());
    let (op, a, _) = def(&f, 8);
    assert!(op == Opcode::Iadd && a == Value::from_u32(3), "v8 does not take v3 first:\n{}", f.display());
    let cfg = pliron_clif_opt::diffcheck::Config { trials: 64, ..Default::default() };
    if let Err(m) = pliron_clif_opt::diffcheck::check(&before, &f, &pliron_clif_opt::diffcheck::Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}
