//! `PLIRON_LICM_FROZEN_LOOP=1`: an operand-frozen load (`region_frozen_op`:
//! the caller-side operand of an inlined callee's `&T` param) hoists past
//! stores the clobber scan cannot tell apart from it when every block of
//! the loop sits in the record's region. core's lomuto partition inlined
//! into `quicksort`: the pivot is `&v[0]`, the swaps write `v + 16 + 16k`
//! through loop-carried pointers, and the pivot key was reloaded on every
//! element. A loop with a block outside the region keeps the load (the
//! 2026-11-06 `div_rem` livelock: a frozen tag trusted over a real write).
use cranelift_codegen::ir::{Block, Function, Value};
use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};

fn knob() {
    // SAFETY: set before the one-shot `PLIRON_*` parse, same value in
    // every test of this binary.
    unsafe { std::env::set_var("PLIRON_LICM_FROZEN_LOOP", "1") };
}

/// Count `*p < pivot.1` over `v[1..]` and write the pivot key at
/// `v + 16 + 16 * count` (lomuto's `v_base + num_lt`): the stores never
/// touch `v + 8`, but their address is a shifted loop counter.
fn partition() -> Function {
    cranelift_reader::parse_functions(
        "function %f(i64, i64) -> i64 {
        block0(v0: i64, v1: i64):
            v2 = iconst.i64 8
            v3 = iadd v0, v2
            v4 = iconst.i64 16
            v5 = iadd v0, v4
            v6 = iconst.i64 3
            v7 = band v1, v6
            v8 = iconst.i64 0
            jump block1(v5, v8, v8)
        block1(v10: i64, v11: i64, v12: i64):
            v13 = load.i64 notrap v3
            v14 = load.i64 notrap v10
            v15 = icmp slt v14, v13
            v16 = uextend.i64 v15
            v17 = iadd v12, v16
            v19 = iconst.i64 1
            v20 = iadd v11, v19
            v21 = icmp ult v20, v7
            brif v21, block3, block2
        block3:
            v22 = iconst.i64 4
            v23 = ishl v17, v22
            v24 = iadd v5, v23
            store notrap v13, v24
            v18 = iadd v10, v4
            jump block1(v18, v20, v17)
        block2:
            return v17
        }",
    )
    .unwrap()
    .remove(0)
}

fn run(before: &Function, breg: &FxHashMap<Block, Ptr<BasicBlock>>, region: Ptr<BasicBlock>) -> Function {
    let v0 = Value::from_u32(0);
    let deref: FxHashMap<Value, (u64, bool)> = [(v0, (96, true))].into_iter().collect();
    let ofz: FxHashMap<Value, Vec<(u64, Ptr<BasicBlock>)>> = [(v0, vec![(16, region)])].into_iter().collect();
    let mut after = before.clone();
    pliron_clif_opt::licm::run(
        &mut after,
        &mut Analysis::default(),
        &FxHashSet::default(),
        &FxHashSet::default(),
        &deref,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        breg,
        &pliron::cols::ColMap::default(),
        &ofz,
        &FxHashMap::default(),
        false,
        false,
    );
    let facts = Facts { deref: Some(&deref), ..Facts::default() };
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(before, &after, &facts, &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
    after
}

fn pivot_block(f: &Function) -> Option<Block> {
    f.layout.inst_block(f.dfg.value_def(Value::from_u32(13)).inst().unwrap())
}

#[test]
fn frozen_pivot_hoists_when_the_whole_loop_is_in_its_region() {
    knob();
    let before = partition();
    let mut ctx = Context::new();
    let region = BasicBlock::new(&mut ctx, None, vec![]);
    let breg: FxHashMap<_, _> = (0..4).map(|b| (Block::from_u32(b), region)).collect();
    let after = run(&before, &breg, region);
    assert_ne!(
        pivot_block(&after),
        Some(Block::from_u32(1)),
        "pivot load stayed in the loop:\n{}",
        after.display()
    );
}

#[test]
fn frozen_pivot_stays_when_a_loop_block_is_outside_the_region() {
    knob();
    let before = partition();
    let mut ctx = Context::new();
    let region = BasicBlock::new(&mut ctx, None, vec![]);
    let other = BasicBlock::new(&mut ctx, None, vec![]);
    // The preheader and the load's block are in the region; the latch,
    // which holds the store, is labelled with a sibling clone: it may run
    // after the freeze ends.
    let mut breg: FxHashMap<_, _> = (0..4).map(|b| (Block::from_u32(b), region)).collect();
    breg.insert(Block::from_u32(3), other);
    let after = run(&before, &breg, region);
    assert_eq!(pivot_block(&after), Some(Block::from_u32(1)), "hoisted:\n{}", after.display());
    // An unlabelled latch refuses too.
    let mut breg: FxHashMap<_, _> = (0..4).map(|b| (Block::from_u32(b), region)).collect();
    breg.remove(&Block::from_u32(3));
    let after = run(&before, &breg, region);
    assert_eq!(pivot_block(&after), Some(Block::from_u32(1)), "hoisted:\n{}", after.display());
}
