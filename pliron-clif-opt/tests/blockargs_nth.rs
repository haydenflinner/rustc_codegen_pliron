//! `BlockCall::args` (vendored Cranelift) returns its own slice iterator so
//! that `args(..).nth(k)` is O(1): passes ask for one edge argument that
//! way, and std's `Map` stepped through `k` arguments. It must agree with
//! a plain decode of the list.

use cranelift_codegen::ir::{Block, BlockArg, BlockCall, Value, ValueListPool};

#[test]
fn block_args_nth_matches_decode() {
    let mut pool = ValueListPool::new();
    let args: Vec<BlockArg> = (0..9u32)
        .map(|i| match i % 3 {
            0 => BlockArg::Value(Value::from_u32(i)),
            1 => BlockArg::TryCallRet(i),
            _ => BlockArg::TryCallExn(i),
        })
        .collect();
    let bc = BlockCall::new(Block::from_u32(7), args.iter().copied(), &mut pool);
    assert_eq!(bc.block(&pool), Block::from_u32(7));
    assert_eq!(bc.args(&pool).len(), args.len());
    assert_eq!(bc.args(&pool).collect::<Vec<_>>(), args);
    assert_eq!(
        bc.args(&pool).rev().collect::<Vec<_>>(),
        args.iter().rev().copied().collect::<Vec<_>>()
    );
    for k in 0..=args.len() {
        assert_eq!(bc.args(&pool).nth(k), args.get(k).copied());
        assert_eq!(bc.args(&pool).nth_back(k), args.iter().rev().nth(k).copied());
        let mut it = bc.args(&pool);
        let _ = it.nth(k);
        assert_eq!(it.len(), args.len().saturating_sub(k + 1));
        assert_eq!(it.next(), args.get(k + 1).copied());
    }
    assert_eq!(bc.args(&pool).last(), args.last().copied());
    assert_eq!(bc.args(&pool).count(), args.len());
}
