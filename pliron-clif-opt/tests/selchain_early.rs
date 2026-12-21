//! `PLIRON_SELCHAIN_EARLY`: `clifpeep` folds `select c, (x + a), (x + b)`
//! to `x + select c, a, b` before the egraph runs (bench kernel `eqbug`,
//! `docs/history/2026-12-21-eqbug-selchain.md`). jumpthread copies the
//! merge block's `acc + p` of `if .. { a += 4 }` into both arms; left
//! alone, the egraph shares `acc + a` between them and the loop-carried
//! sum pays `add #4; csel` every trip. Differentially checked.

use cranelift_codegen::ir::{Function, InstructionData, Opcode, Value, ValueDef};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::clifpeep;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

/// `pliron_cfg` reads the environment once: set every knob before any
/// test runs a pass.
fn knobs() {
    unsafe {
        std::env::set_var("PLIRON_SELCHAIN_EARLY", "1");
        std::env::set_var("PLIRON_SELEQ_EXT", "1");
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

/// eqbug's loop after jumpthread: `v20` is the accumulator, the select
/// picks between `acc + (a + 4)` and `acc + a`.
const LOOP: &str = "function %f(i8, i8, i64) -> i64 {
block0(v0: i8, v1: i8, v2: i64):
    v3 = iconst.i64 0
    v4 = iconst.i64 31
    v5 = band v2, v4
    jump block1(v3, v3)
block1(v10: i64, v20: i64):
    v11 = ireduce.i8 v10
    v12 = iadd v11, v0
    v13 = icmp eq v12, v1
    v14 = uextend.i64 v13
    v15 = iconst.i8 13
    v16 = icmp eq v11, v15
    v17 = iconst.i64 4
    v18 = iadd v14, v17
    v21 = iadd v20, v18
    v22 = iadd v20, v14
    v23 = select v16, v21, v22
    v24 = iconst.i64 1
    v25 = iadd v10, v24
    v26 = icmp ult v25, v5
    brif v26, block1(v25, v23), block2
block2:
    return v23
}";

fn def_op(f: &Function, v: Value) -> Option<(Opcode, InstructionData)> {
    match f.dfg.value_def(f.dfg.resolve_aliases(v)) {
        ValueDef::Result(i, _) => Some((f.dfg.insts[i].opcode(), f.dfg.insts[i])),
        _ => None,
    }
}

#[test]
fn select_of_common_add_moves_the_add_out() {
    knobs();
    let before = parse(LOOP);
    let mut after = before.clone();
    assert!(clifpeep::run(&mut after, false) > 0, "{}", after.display());
    verify(&after);
    // The value carried back to the header is `acc + select(..)`.
    let h = after.layout.blocks().nth(1).unwrap();
    let t = after.layout.last_inst(h).unwrap();
    let back = after.dfg.insts[t].branch_destination(&after.dfg.jump_tables, &after.dfg.exception_tables)[0];
    let carried = back.args(&after.dfg.value_lists).nth(1).unwrap().as_value().unwrap();
    let acc = after.dfg.block_params(h)[1];
    let (op, data) = def_op(&after, carried).expect("carried value is an inst");
    assert_eq!(op, Opcode::Iadd, "{}", after.display());
    let InstructionData::Binary { args, .. } = data else { panic!() };
    let args = args.map(|a| after.dfg.resolve_aliases(a));
    let other = if args[0] == acc {
        args[1]
    } else {
        assert_eq!(args[1], acc, "{}", after.display());
        args[0]
    };
    assert_eq!(def_op(&after, other).unwrap().0, Opcode::Select, "{}", after.display());

    let cfg = Config { trials: 256, ..Config::default() };
    match check(&before, &after, &Facts::default(), &cfg) {
        Err(m) => panic!("{m}\n{}", after.display()),
        Ok(s) => assert!(s.compared >= 128, "{} compared, {} inconclusive ({:?})", s.compared, s.inconclusive, s.why),
    }
}

/// `PLIRON_SELEQ_EXT`: eqbug's `f8` after the egraph. Where `x - 5 == k`,
/// `x + 3 == k` is false, so the select's false arm `zext(x + 3 == k)` is
/// 0; the extension is then single-use and `zext(..) + 2` becomes
/// `select (x + 3 == k), 3, 2` (`cinc` on aarch64).
const F8: &str = "function %f(i8, i8) -> i64 {
block0(v0: i8, v1: i8):
    v2 = iconst.i8 3
    v3 = iadd v0, v2
    v4 = icmp eq v1, v3
    v5 = uextend.i64 v4
    v6 = iconst.i64 2
    v7 = iadd v5, v6
    v8 = iconst.i8 -5
    v9 = iadd v0, v8
    v10 = icmp ne v1, v9
    v11 = select v10, v7, v5
    return v11
}";

#[test]
fn compare_arm_decided_by_the_select_condition() {
    knobs();
    let before = parse(F8);
    let mut after = before.clone();
    assert!(clifpeep::selchain(&mut after) >= 2, "{}", after.display());
    verify(&after);
    let b = after.layout.entry_block().unwrap();
    let ret = after.layout.last_inst(b).unwrap();
    let r = after.dfg.inst_args(ret)[0];
    let (op, data) = def_op(&after, r).unwrap();
    assert_eq!(op, Opcode::Select, "{}", after.display());
    let InstructionData::Ternary { args, .. } = data else { panic!() };
    // The false arm is the constant 0, the true arm a select of constants.
    assert_eq!(def_op(&after, args[2]).unwrap().0, Opcode::Iconst, "{}", after.display());
    assert_eq!(def_op(&after, args[1]).unwrap().0, Opcode::Select, "{}", after.display());

    let cfg = Config { trials: 256, ..Config::default() };
    match check(&before, &after, &Facts::default(), &cfg) {
        Err(m) => panic!("{m}\n{}", after.display()),
        Ok(s) => assert!(s.compared >= 128, "{} compared, {} inconclusive ({:?})", s.compared, s.inconclusive, s.why),
    }
}
