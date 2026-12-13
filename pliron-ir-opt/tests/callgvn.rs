// `callgvn`'s loop hoist speculates a call into the loop preheader. That is
// only sound for a callee that cannot newly throw, abort, or write when the
// original execution would never have reached the call: nowrite strictly,
// nounwind, and willreturn. The arrayvec/tiny-skia Windows xinline
// miscompile was a relaxed `nowrite=false` panic helper (`extend_panic`)
// hoisted out of the collect loop, making every execution panic before the
// loop was even entered.

use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron_ir_opt::state::{Exts, FuncInfo, State};
use pliron_llvm::ops::FuncOp;

fn module_src(callee: &str) -> String {
    format!(
        r#"
builtin.module @m {{
^block_0_0():
  llvm.func @{callee}: llvm.func <builtin.integer i64() variadic = false> [] {{
  ^entry():
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    llvm.return z
  }};
  llvm.func @caller: llvm.func <llvm.void(builtin.integer i64) variadic = false> [] {{
  ^entry(n: builtin.integer i64):
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    llvm.br ^loop(zero)
  ^loop(i: builtin.integer i64):
    c = llvm.icmp i <ULT> n : builtin.integer i8;
    llvm.cond_br if c ^body() else ^exit()
  ^body():
    p = llvm.call @{callee} () : llvm.func <builtin.integer i64() variadic = false>;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    j0 = llvm.add i, p <{{nsw=false,nuw=false}}>: builtin.integer i64;
    j = llvm.add j0, one <{{nsw=false,nuw=false}}>: builtin.integer i64;
    llvm.br ^loop(j)
  ^exit():
    llvm.return
  }}
}}
"#
    )
}

fn populate(ctx: &Context, m: Ptr<Operation>) -> State {
    let mut st = State::default();
    for fop in pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
    {
        let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else {
            continue;
        };
        let sym = f.get_symbol_name(ctx).to_string();
        st.ident_to_sym.insert(sym.clone(), sym.clone());
        st.funcs.insert(
            sym,
            FuncInfo {
                op: fop,
                ty: f.get_type(ctx).into(),
                linkage: cranelift_module::Linkage::Local,
                exts: Exts::default(),
                no_inline: false,
                always_inline: false,
                inline_hint: false,
                cold: false,
                nounwind: false,
                odr: false,
                sret_ty: None,
                frozen: Vec::new(),
                noalias: Vec::new(),
                nonnull: Vec::new(),
                ret_nonnull: 0,
                nparams: 1,
                tail_cc: false,
                target_features: 0,
            },
        );
    }
    st
}

fn caller_call_parent(
    ctx: &Context,
    st: &State,
) -> (
    Ptr<pliron::basic_block::BasicBlock>,
    Ptr<pliron::basic_block::BasicBlock>,
) {
    let fop = st.funcs["caller"].op;
    let bs = pliron_ir_opt::inline::blocks(ctx, fop);
    let call = bs
        .iter()
        .flat_map(|&b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| Operation::is_op::<pliron_llvm::ops::CallOp>(op, ctx))
        .expect("caller call");
    (bs[2], call.deref(ctx).get_parent_block().unwrap())
}

fn check_hoist(callee: &str, strict_nowrite: bool, nounwind: bool) -> bool {
    let ctx = &mut Context::new();
    let src = module_src(callee);
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, &src).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx)
        .unwrap()
        .get_operation();
    let mut st = populate(ctx, m);
    st.nowrite.insert(callee.to_string(), strict_nowrite);
    st.willreturn.insert(callee.to_string());
    st.funcs.get_mut(callee).unwrap().nounwind = nounwind;
    pliron_ir_opt::callgvn::run(ctx, &st);
    let (loop_block, parent) = caller_call_parent(ctx, &st);
    parent != loop_block
}

fn cone_module_src() -> &'static str {
    r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i64() variadic = false> [] {
  ^entry():
    z = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    llvm.return z
  };
  llvm.func @g: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    llvm.return x
  };
  llvm.func @caller: llvm.func <llvm.void(builtin.integer i64) variadic = false> [] {
  ^entry(n: builtin.integer i64):
    zero = llvm.constant <builtin.integer <0: i64>> : builtin.integer i64;
    llvm.br ^loop(zero)
  ^loop(i: builtin.integer i64):
    c = llvm.icmp i <ULT> n : builtin.integer i8;
    llvm.cond_br if c ^body() else ^exit()
  ^body():
    q = llvm.call @f () : llvm.func <builtin.integer i64() variadic = false>;
    p = llvm.call @g (q) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    one = llvm.constant <builtin.integer <1: i64>> : builtin.integer i64;
    j0 = llvm.add i, p <{nsw=false,nuw=false}>: builtin.integer i64;
    j = llvm.add j0, one <{nsw=false,nuw=false}>: builtin.integer i64;
    llvm.br ^loop(j)
  ^exit():
    llvm.return
  }
}
"#
}

// r[verify iropt.callgvn]
#[test]
fn unsafe_operand_call_stops_the_hoist_cone() {
    let ctx = &mut Context::new();
    let m = parse_from_str(
        spaced(Operation::top_level_parser()),
        ctx,
        cone_module_src(),
    )
    .expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx)
        .unwrap()
        .get_operation();
    let mut st = populate(ctx, m);
    // The outer call is strictly speculatable, but its argument comes from a
    // relaxed panic-capable call inside the same loop. Hoisting the cone
    // would speculate the inner call too.
    st.nowrite.insert("f".to_string(), false);
    st.willreturn.insert("f".to_string());
    st.nowrite.insert("g".to_string(), true);
    st.willreturn.insert("g".to_string());
    st.funcs.get_mut("g").unwrap().nounwind = true;
    pliron_ir_opt::callgvn::run(ctx, &st);

    let fop = st.funcs["caller"].op;
    let bs = pliron_ir_opt::inline::blocks(ctx, fop);
    let calls: Vec<_> = bs
        .iter()
        .flat_map(|&b| pliron_ir_opt::inline::ops(ctx, b))
        .filter(|&op| Operation::is_op::<pliron_llvm::ops::CallOp>(op, ctx))
        .collect();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|&op| op.deref(ctx).get_parent_block() == Some(bs[2])),
        "both the panic-capable operand call and its user must stay in the loop"
    );
}

// r[verify iropt.callgvn]
#[test]
fn may_unwind_relaxed_pure_call_is_not_speculated() {
    assert!(
        !check_hoist("panicish", false, false),
        "a relaxed-nowrite panic helper must stay inside the loop"
    );
    assert!(
        !check_hoist("pure_but_throwing", true, false),
        "even strict memory purity does not make a possibly-unwinding call speculatable"
    );
    assert!(
        !check_hoist("aborting", false, true),
        "writes confined to a nonreturning path are not speculatable either"
    );
}

// r[verify iropt.callgvn]
#[test]
fn strict_nounwind_willreturn_call_still_hoists() {
    assert!(
        check_hoist("pure", true, true),
        "the intended LICM case must remain enabled"
    );
}
