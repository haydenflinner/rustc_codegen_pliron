// Span-pool compaction is representation surgery: it may move entries in
// the flat pools, but it must not change the IR those spans encode. A
// whole-list operand rewrite leaves its old span orphaned; compacting it
// must preserve the printed function byte-for-byte.

use pliron::builtin::ops::ModuleOp;
use pliron::context::Context;
use pliron::irfmt::parsers::spaced;
use pliron::basic_block::BasicBlock;
use pliron::op::Op;
use pliron::operation::Operation;
use pliron::parsable::parse_from_str;
use pliron::printable::Printable;
use pliron::r#type::Typed;
use pliron_llvm::ops::FuncOp;

const SMALL: &str = r#"
builtin.module @n {
^block_0_0():
  llvm.func @h: llvm.func <builtin.integer i32(builtin.integer i32) variadic = false> [] {
  ^entry_block_1_0(x: builtin.integer i32):
    one = llvm.constant <builtin.integer <1: i32>> : builtin.integer i32;
    a = llvm.add x, one <{nsw=false,nuw=false}>: builtin.integer i32;
    b = llvm.add a, one <{nsw=false,nuw=false}>: builtin.integer i32;
    c = llvm.add b, one <{nsw=false,nuw=false}>: builtin.integer i32;
    llvm.return c
  }
}
"#;

// r[verify iropt.ircompact]
#[test]
fn compaction_preserves_ir_and_drops_orphan_spans() {
    let ctx = &mut Context::new();
    let m = parse_from_str(spaced(Operation::top_level_parser()), ctx, SMALL).expect("parse");
    let m = Operation::get_op::<ModuleOp>(m, ctx).unwrap().get_operation();
    let f = pliron_ir_opt::inline::blocks(ctx, m)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| Operation::is_op::<FuncOp>(op, ctx))
        .expect("function");
    let before = f.deref(ctx).disp(ctx).to_string();

    let add = pliron_ir_opt::inline::blocks(ctx, f)
        .into_iter()
        .flat_map(|b| pliron_ir_opt::inline::ops(ctx, b))
        .find(|&op| op.deref(ctx).get_num_operands() == 2)
        .expect("two-operand op");
    let defs: Vec<_> = add.deref(ctx).operands(ctx).collect();
    Operation::set_operands(add, ctx, defs);
    assert_eq!(before, f.deref(ctx).disp(ctx).to_string());

    // A nonzero-offset empty block-arg span: push an unused argument onto
    // the module block and pop it again. The final IR is unchanged, but the
    // empty span still carries the old pool-tail offset compaction must fix.
    let module_block = pliron_ir_opt::inline::blocks(ctx, m)[0];
    let arg_ty = pliron_ir_opt::inline::blocks(ctx, f)[0]
        .deref(ctx)
        .get_argument(ctx, 0)
        .get_type(ctx);
    BasicBlock::push_argument(module_block, ctx, arg_ty);
    BasicBlock::pop_argument(module_block, ctx);
    assert_eq!(before, f.deref(ctx).disp(ctx).to_string());

    let dropped = ctx.compact_ir_pools();
    assert!(
        dropped[1] >= 2,
        "operand rewrite did not leave a collectable span: {dropped:?}"
    );
    assert!(
        dropped[3] >= 1,
        "block-arg rewrite did not leave a collectable span: {dropped:?}"
    );
    assert_eq!(
        before,
        f.deref(ctx).disp(ctx).to_string(),
        "compaction changed the encoded IR"
    );
    assert_eq!(
        ctx.compact_ir_pools(),
        [0; 5],
        "a compacted context still had orphaned spans"
    );

    let add = add.deref(ctx);
    assert_eq!(add.get_num_operands(), 2);

    // Compacted non-empty pools keep small headroom so a subsequent append
    // (e.g. from `iropt_tail`) does not immediately double the whole pool.
    let (op_len, op_cap) = {
        let p = ctx.op_operand_pool_len_cap_for_test();
        p
    };
    assert!(op_len > 0 && op_cap > op_len, "expected headroom: len={op_len} cap={op_cap}");

    // Empty spans can carry a stale nonzero offset (`set_operands(..., [])`
    // leaves one at the old pool tail). Slice accesses must nevertheless stay
    // in bounds after compaction, even when the span itself has no entries.
    for b in pliron_ir_opt::inline::blocks(ctx, f) {
        let _ = b.deref(ctx).arguments(ctx).count();
        for op in pliron_ir_opt::inline::ops(ctx, b) {
            let mut defs = Vec::new();
            op.deref(ctx).operand_defs_into(ctx, &mut defs);
            let mut succs = Vec::new();
            op.deref(ctx).successor_defs_into(ctx, &mut succs);
        }
    }
}
