//! `PLIRON_INLINE_SLOTFLOW`: the inliner's cost walk forwards stores to a
//! local slot into later loads (`specmem`). Without the knob that memory
//! is one state in layout order, so a join reads what the arm laid out
//! last stored and folds a branch that depends on which arm ran (the two
//! arms of `match (&*a, &*b)` in num-bigint's `Mul::mul`: the dispatch
//! folded, and a body of 1,000 ops and 21 warm calls scored 45).

use pliron::builtin::ops::ModuleOp;
use pliron::context::Context;
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::inline::{blocks, ops};
use pliron_ir_opt::inline_cost::{spec_cost_mem, with_slotflow_for_test};
use pliron_ir_opt::state::{ConstVal, State};
use pliron_llvm::ops::{AllocaOp, ConstantOp, FuncOp};

fn callee_ir(name: &str, a_val: &str, b_val: &str) -> String {
    let mut slow = String::from("    a0 = llvm.add x, one <{nsw=false,nuw=false}> : builtin.integer i64;\n");
    for k in 1..400 {
        slow.push_str(&format!("    a{k} = llvm.add a{}, one <{{nsw=false,nuw=false}}> : builtin.integer i64;\n", k - 1));
    }
    format!(
        r#"  llvm.func @{name}: llvm.func <builtin.integer i64(builtin.integer i1, builtin.integer i64) variadic = false> [] {{
  ^entry(c: builtin.integer i1, x: builtin.integer i64):
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    two = llvm.constant <builtin.integer <2: i64>> : builtin.integer i64;
    eight = llvm.constant <builtin.integer <8: i64>> : builtin.integer i64;
    s = llvm.alloca [builtin.integer i64 x two] : llvm.ptr (0);
    f = llvm.gep <builtin.integer i8> (s, eight)[OperandIdx(1)] : llvm.ptr (0);
    llvm.cond_br if c ^a() else ^b()
  ^a():
    llvm.store *f <- {a_val};
    llvm.br ^j()
  ^b():
    llvm.store *f <- {b_val};
    llvm.br ^j()
  ^j():
    v = llvm.load f : builtin.integer i64;
    z = llvm.icmp v <EQ> zero : builtin.integer i1;
    llvm.cond_br if z ^cheap() else ^slow()
  ^cheap():
    llvm.return zero
  ^slow():
{slow}    llvm.return a399
  }}"#
    )
}

#[test]
fn slotflow_meets_the_arms_at_a_join() {
    let ir = format!(
        "builtin.module @m {{\n^block_0_0():\n{};\n{}\n}}\n",
        callee_ir("differ", "one", "zero"),
        callee_ir("agree", "zero", "zero")
    );
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &ir).expect("parse");
    let mop = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = State::default();
    let mut funcs = Vec::new();
    for fop in blocks(ctx, mop).into_iter().flat_map(|b| ops(ctx, b)) {
        if Operation::get_op::<FuncOp>(fop, ctx).is_none() {
            continue;
        }
        funcs.push(fop);
        for op in blocks(ctx, fop).into_iter().flat_map(|b| ops(ctx, b)) {
            if let Some(c) = Operation::get_op::<ConstantOp>(op, ctx) {
                let bits = c
                    .get_value(ctx)
                    .as_any()
                    .downcast_ref::<pliron::builtin::attributes::IntegerAttr>()
                    .expect("integer constant")
                    .value()
                    .to_u128();
                st.consts.insert(op.deref(ctx).get_result(ctx, 0), ConstVal::Bits(bits));
            } else if Operation::is_op::<AllocaOp>(op, ctx) {
                st.allocas.insert(op.deref(ctx).get_result(ctx, 0), (16, 8));
            }
        }
    }
    let (differ, agree) = (funcs[0], funcs[1]);
    // Both arguments unknown: the walk has no SSA constant to go on.
    let cost = |f, on| with_slotflow_for_test(on, || spec_cost_mem(ctx, &st, f, &[], true).n);
    assert!(cost(differ, false) < 50, "the old walk folds the join's load to the last arm's store");
    assert!(cost(differ, true) >= 400, "arms that store different values leave the join's load unknown");
    assert!(cost(agree, true) < 50, "arms that store one value still fold");
}
