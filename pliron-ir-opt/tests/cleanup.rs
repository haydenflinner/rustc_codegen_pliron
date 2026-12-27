// `cleanup::clean_fn` (`PLIRON_INLINE_CLEAN`): unused side-effect-free ops
// go, with the operands they alone kept alive, and a block whose only
// predecessor edge is an unconditional `br` is spliced onto it with its
// arguments replaced by the branch operands. Blocks with two predecessors
// or a `cond_br` predecessor stay.

use pliron::builtin::ops::ModuleOp;
use pliron::context::{Context, Ptr};
use pliron::irfmt::parsers::spaced;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron::printable::Printable;
use pliron_ir_opt::cleanup::{Pure, clean_fn};
use pliron_ir_opt::state::State;
use pliron_llvm::ops::FuncOp;

const SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @f: llvm.func <builtin.integer i32(builtin.integer i32, builtin.integer i1) variadic = false> [] {
  ^entry_block_1_0(x: builtin.integer i32, c: builtin.integer i1):
    one = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;
    a = llvm.add x, one <{nsw=false,nuw=false}>: builtin.integer i32;
    dead = llvm.sub x, one <{nsw=false,nuw=false}>: builtin.integer i32;
    deader = llvm.mul dead, one <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.br ^block_2_0(a)
  ^block_2_0(y: builtin.integer i32):
    b = llvm.add y, one <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.br ^block_3_0()
  ^block_3_0():
    llvm.cond_br if c ^block_4_0() else ^block_5_0()
  ^block_4_0():
    d = llvm.add b, a <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.br ^block_5_0()
  ^block_5_0():
    g = llvm.add b, one <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.return g
  }
}
"#;

fn func(ctx: &Context, m: Ptr<Operation>) -> Ptr<Operation> {
    pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| Operation::is_op::<FuncOp>(op, ctx))
        .unwrap()
}

// r[verify iropt.cleanup]
#[test]
fn dead_ops_go_and_single_br_pred_blocks_merge() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let f = func(ctx, m);
    assert_eq!(pliron_ir_opt::inline::blocks(ctx, f).len(), 5);
    let mut st = State::default();
    let c = clean_fn(ctx, &mut st, &Pure::new(), f);
    // `deader` is unused; erasing it leaves `dead` unused too. `d` is
    // unused as well.
    assert_eq!(c.ops, 3, "dead ops erased");
    // block_2 (one `br` pred, an argument) and block_3 (one `br` pred)
    // join the entry; block_4 has a `cond_br` pred and block_5 two preds.
    assert_eq!(c.blocks, 2, "blocks merged");
    let bs = pliron_ir_opt::inline::blocks(ctx, f);
    assert_eq!(bs.len(), 3);
    let text = f.disp(ctx).to_string();
    assert!(!text.contains("llvm.sub") && !text.contains("llvm.mul"), "dead ops survived:\n{text}");
    // `y` was replaced by `a`: the entry now computes b = a + one directly.
    let entry_ops = pliron_ir_opt::inline::ops(ctx, bs[0]);
    assert_eq!(entry_ops.len(), 4, "constant, a, b, cond_br:\n{text}");
    assert!(Operation::is_op::<pliron_llvm::ops::CondBrOp>(entry_ops[3], ctx));
    // Nothing left refers to a block argument of the merged block.
    assert!(!text.contains("^block_2_0") && !text.contains("^block_3_0"), "{text}");
    // Cleaning again changes nothing.
    let c2 = clean_fn(ctx, &mut st, &Pure::new(), f);
    assert_eq!((c2.ops, c2.blocks), (0, 0));
}

#[test]
fn clean_fn_is_invariant_under_dbg() {
    let run_with_dbg = |dbg: bool| {
        let ctx = &mut Context::new();
        let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SRC).expect("parse");
        let m = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
        let f = func(ctx, m);
        let mut st = State::default();
        if dbg {
            st.dbg = Some(Box::new(pliron_ir_opt::dbg::DbgInfo::new(
                "test@cgu".into(),
                ".".into(),
                "rustc".into(),
            )));
        }
        let c = clean_fn(ctx, &mut st, &Pure::new(), f);
        ((c.ops, c.blocks), f.disp(ctx).to_string())
    };
    let (counts_none, ir_none) = run_with_dbg(false);
    let (counts_dbg, ir_dbg) = run_with_dbg(true);
    assert_eq!(counts_dbg, counts_none, "clean_fn must behave identically with st.dbg");
    assert_eq!(ir_dbg, ir_none, "clean_fn IR must match with and without st.dbg");
}

// `sweep_const_branches` (the late mid-end sweep): a `cond_br` whose
// comparison is decided by side-table constants folds, and the abandoned
// panic block — a plain call to a may-unwind helper under `unreachable` —
// is erased, which is what the bottom-up `nounwind` inference needs to
// prove the body clean and drop a caller's invoke edge. Without the sweep
// the dead panic call keeps the callee may-unwind forever: nothing else
// in the post-inline pipeline folds constant comparisons or branches.
// blake3's `compress_in_place` kept 343 such blocks (`MSG_SCHEDULE[round]`
// with `round` a constant-propagated scalar) and the fixed-16 `hash1`
// loop stayed a `try_call` the CLIF unroller cannot walk.

use pliron::builtin::op_interfaces::SymbolOpInterface;
use pliron_ir_opt::state::{ConstVal, Exts, FuncInfo};

const NOUNWIND_SRC: &str = r#"
builtin.module @m {
^block_0_0():
  llvm.func @panic_bounds: llvm.func <llvm.void(builtin.integer i64) variadic = false> [];
  llvm.func @callee: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    idx = llvm.constant <builtin.integer <3: i64>> : builtin.integer i64;
    len = llvm.constant <builtin.integer <7: i64>> : builtin.integer i64;
    c = llvm.icmp idx <ULT> len : builtin.integer i8;
    llvm.cond_br if c ^ok() else ^panic()
  ^ok():
    llvm.return x
  ^panic():
    p = llvm.call @panic_bounds (idx) : llvm.func <llvm.void(builtin.integer i64) variadic = false>;
    llvm.unreachable
  };
  llvm.func @caller: llvm.func <builtin.integer i64(builtin.integer i64) variadic = false> [] {
  ^entry(x: builtin.integer i64):
    v = llvm.call @callee (x) : llvm.func <builtin.integer i64(builtin.integer i64) variadic = false>;
    llvm.return v
  ^pad():
    llvm.return x
  }
}
"#;

fn populate(ctx: &Context, m: Ptr<Operation>) -> pliron_ir_opt::state::State {
    let mut st = pliron_ir_opt::state::State::default();
    for fop in pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
    {
        let Some(f) = Operation::get_op::<FuncOp>(fop, ctx) else { continue };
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

// r[verify iropt.cleanup.constbr]
#[test]
fn constbr_erases_constant_decided_panic_blocks() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, NOUNWIND_SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = populate(ctx, m);
    let fop = st.funcs["callee"].op;
    // The constants are side-table entries, as constload leaves them.
    let entry = pliron_ir_opt::inline::blocks(ctx, fop)[0];
    let ops = pliron_ir_opt::inline::ops(ctx, entry);
    st.consts.insert(ops[0].deref(ctx).get_result(ctx, 0), ConstVal::Bits(3));
    st.consts.insert(ops[1].deref(ctx).get_result(ctx, 0), ConstVal::Bits(7));
    // The caller's call to `callee` is an invoke unwinding to `pad`.
    let cop = st.funcs["caller"].op;
    let call = pliron_ir_opt::inline::blocks(ctx, cop)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| Operation::is_op::<pliron_llvm::ops::CallOp>(op, ctx))
        .unwrap();
    let pad = pliron_ir_opt::inline::blocks(ctx, cop)[1];
    st.invokes.insert(ctx, call, (pad, false));
    // Before the sweep: the dead panic call keeps `callee` may-unwind and
    // the invoke edge stays.
    pliron_ir_opt::nounwind::run(ctx, &mut st);
    assert!(!st.funcs["callee"].nounwind, "panic call must scan as may-unwind");
    assert!(st.invokes.get(call).is_some(), "invoke converted too early");
    // The sweep folds the constant-decided branch and erases the block.
    let n = pliron_ir_opt::cleanup::sweep_const_branches(ctx, &mut st);
    assert_eq!(n, 1, "one branch folds");
    assert_eq!(pliron_ir_opt::inline::blocks(ctx, fop).len(), 2, "panic block gone");
    // Now the inference proves the body and drops the invoke edge.
    pliron_ir_opt::nounwind::run(ctx, &mut st);
    assert!(st.funcs["callee"].nounwind, "clean body must prove nounwind");
    assert!(st.invokes.get(call).is_none(), "invoke of a nounwind callee must convert");
}

/// `Invokes::may_be_in` follows an invoke's op through unlink and relink:
/// `false` must mean no key is linked in the block (the block walks of
/// `domcheck::succs`, `inline::bsuccs` and memcpyopt skip such blocks).
#[test]
fn invoke_tags_follow_the_op_between_blocks() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, NOUNWIND_SRC).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let mut st = populate(ctx, m);
    let cop = st.funcs["caller"].op;
    let bs = pliron_ir_opt::inline::blocks(ctx, cop);
    let call = bs
        .iter()
        .flat_map(|&b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| Operation::is_op::<pliron_llvm::ops::CallOp>(op, ctx))
        .unwrap();
    let home = call.deref(ctx).get_parent_block().unwrap();
    let other = *bs.iter().find(|&&b| b != home).unwrap();
    assert!(bs.iter().all(|&b| !st.invokes.may_be_in(ctx, b)), "nothing tagged yet");
    st.invokes.insert(ctx, call, (other, false));
    assert!(st.invokes.may_be_in(ctx, home), "tagged while linked counts at once");
    assert!(!st.invokes.may_be_in(ctx, other));
    call.unlink(ctx);
    assert!(!st.invokes.may_be_in(ctx, home), "unlink drops the count");
    let t = pliron_ir_opt::inline::ops(ctx, other).last().copied().unwrap();
    call.insert_before(ctx, t);
    assert!(st.invokes.may_be_in(ctx, other), "relink counts in the new block");
    assert!(!st.invokes.may_be_in(ctx, home));
    // A removed key stays tagged: `may_be_in` errs toward a scan.
    st.invokes.remove(call);
    st.invokes.insert(ctx, call, (home, false));
    assert!(st.invokes.may_be_in(ctx, other));
}
