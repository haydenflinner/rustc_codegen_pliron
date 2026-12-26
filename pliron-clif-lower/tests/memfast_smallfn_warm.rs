//! `PLIRON_MEMFAST_SMALLFN_WARM=1`: exclude cold blocks (`cold_blocks()`) from
//! `PLIRON_MEMFAST_SMALLFN`'s op budget so warm wrappers carrying cold
//! grow/panic paths (e.g. `Post::serialize` after `Vec::reserve` inlines)
//! stay eligible for inline small-memcpy lowering, while genuinely oversized
//! warm functions still exceed the budget.

use pliron::builtin::attributes::IntegerAttr;
use pliron::builtin::types::{IntegerType, Signedness};
use pliron::context::Context;
use pliron::identifier::Identifier;
use pliron::op::Op;
use pliron::utils::apint::APInt;
use pliron_clif_lower::lower::small_fn_budget_ok;
use pliron_ir_opt::state::State;
use pliron_llvm::ops::{ConstantOp, FuncOp};
use pliron_llvm::types::FuncType;
use rustc_hash::FxHashSet;

fn push_consts(ctx: &mut Context, blk: pliron::context::Ptr<pliron::basic_block::BasicBlock>, n: usize) {
    let i64t = IntegerType::get(ctx, 64, Signedness::Signless);
    for i in 0..n {
        let a = IntegerAttr::new(i64t, APInt::from_u64(i as u64, 64.try_into().unwrap()));
        let op = ConstantOp::new(ctx, Box::new(a)).get_operation();
        op.insert_at_back(blk, ctx);
    }
}

#[test]
fn cold_blocks_excluded_from_smallfn_budget() {
    if std::env::var_os("PLIRON_MEMFAST_SMALLFN_WARM").is_none() {
        unsafe { std::env::set_var("PLIRON_MEMFAST_SMALLFN_WARM", "1") };
    }
    let mut ctx = Context::new();
    let i64t = IntegerType::get(&ctx, 64, Signedness::Signless);
    let ty = FuncType::get(&ctx, i64t.into(), vec![], false);
    let f = FuncOp::new(&mut ctx, Identifier::try_from("f").unwrap(), ty);
    let warm = f.get_or_create_entry_block(&mut ctx);
    let region = f.get_operation().deref(&ctx).get_region(&ctx, 0);
    let cold = pliron::basic_block::BasicBlock::new(&mut ctx, None, vec![]);
    cold.insert_at_back(region, &ctx);

    // 20 warm ops + 30 cold ops against limit 32: fits only when cold blocks
    // are excluded from the budget.
    push_consts(&mut ctx, warm, 20);
    push_consts(&mut ctx, cold, 30);

    let st = State::default();
    let cycles = FxHashSet::default();
    let pblocks = vec![warm, cold];
    assert!(
        small_fn_budget_ok(&ctx, &st, &pblocks, &cycles, |b| b == cold, 32, 0, false),
        "warm ops (20) <= 32 should fit when cold block (30) is excluded"
    );
    // Negative control: genuinely oversized warm function (20 > 16) still fails.
    assert!(
        !small_fn_budget_ok(&ctx, &st, &pblocks, &cycles, |b| b == cold, 16, 0, false),
        "warm ops (20) > 16 must still exceed the small_fn budget"
    );
}
