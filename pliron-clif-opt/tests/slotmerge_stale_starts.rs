//! Hardening tests for `slotmerge::stale_markers` start-marker handling:
//!
//! 1. Read-only `Memcpy`/`Memmove` source reads must NOT be downgraded to
//!    call kind 4 (which assumes a call after a start marker initializes the
//!    slot and clears `ds`).
//! 2. A partial write after a start marker must NOT clear `ds` for bytes
//!    written before the start marker that are not overwritten before a read.
//! 3. Safe counterpart: inside a loop, a start marker followed by a write
//!    covering the exact bytes read afterward stays valid and merges.

use cranelift_codegen::ir::{Block, Function, Inst, InstructionData, StackSlot, Value};
use rustc_hash::FxHashMap;

fn slot_of(f: &Function, v: u32) -> StackSlot {
    let v = f.dfg.resolve_aliases(Value::from_u32(v));
    match f.dfg.insts[f.dfg.value_def(v).unwrap_inst()] {
        InstructionData::StackAddr { stack_slot, .. } => stack_slot,
        _ => panic!("not a stack_addr"),
    }
}

fn inst(f: &Function, b: u32, n: usize) -> Option<Inst> {
    f.layout.block_insts(Block::from_u32(b)).nth(n)
}

fn run_flow(
    src: &str,
    lt: impl Fn(&Function) -> Vec<(Vec<StackSlot>, Option<Inst>, Block, bool)>,
) -> Function {
    // SAFETY: every test in this binary sets the same env configuration.
    unsafe {
        std::env::set_var("PLIRON_SLOTMERGE_MARK", "1");
        std::env::set_var("PLIRON_SM_MARKFLOW", "1");
        std::env::set_var("PLIRON_SM_FLOWIV", "1");
        std::env::set_var("PLIRON_SM_AFTERKILL", "0");
        std::env::set_var("PLIRON_SM_STARTS", "0");
        std::env::set_var("PLIRON_SM_INFO", "all");
    }
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let lifetimes = lt(&f);
    pliron_clif_opt::slotmerge::run(
        &mut f,
        &FxHashMap::default(),
        &lifetimes,
        &FxHashMap::default(),
        &pliron_clif_opt::target::Target::host(),
    );
    f
}

/// `store ss0; start(ss0); store ss1; memcpy(ss2, ss0, 8)`:
/// `memcpy`'s `src` operand is a pure read and cannot reinitialize `ss0`.
/// If `stale_markers` treats `memcpy` as kind 4, it ignores `ds`, `use_flow`
/// cuts `ss0`'s live set at `start(ss0)`, and `ss0` merges with `ss1` —
/// letting `store ss1` clobber `ss0` before `memcpy` reads it.
#[test]
fn start_kill_before_memcpy_src_is_stale() {
    let src = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 8, align = 8
    ss1 = explicit_slot 8, align = 8
    ss2 = explicit_slot 8, align = 8
    sig0 = (i64, i64, i64)
    fn0 = %Memcpy sig0
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    store notrap v0, v2
    jump block1(v1, v2)
block1(v10: i64, v11: i64):
    v3 = stack_addr.i64 ss1
    store notrap v10, v3
    v4 = load.i64 notrap v3
    jump block2(v4, v11)
block2(v12: i64, v13: i64):
    v5 = stack_addr.i64 ss2
    v6 = iconst.i64 8
    call fn0(v5, v13, v6)
    v7 = load.i64 notrap v5
    v8 = iadd v12, v7
    return v8
}";
    let (ss0, ss1) = (StackSlot::from_u32(0), StackSlot::from_u32(1));
    let f = run_flow(src, |f| {
        // start(ss0) heads block2 — after block1's ss1 live range, before memcpy src read!
        vec![
            (vec![ss0], None, Block::from_u32(2), true),
            (vec![ss0], inst(f, 2, 2), Block::from_u32(2), false),
            (vec![ss1], None, Block::from_u32(1), true),
            (vec![ss1], inst(f, 1, 2), Block::from_u32(1), false),
        ]
    });
    assert_ne!(
        slot_of(&f, 2),
        slot_of(&f, 3),
        "ss0 merged with ss1 despite live write before start(ss0) and memcpy src read:\n{}",
        f.display()
    );
}

/// `block0: store ss0+8; block1: store ss1; load ss1; block2: start(ss0); store ss0+0; load ss0+8`:
/// the partial write at `+0..8` after `start(ss0)` must NOT clear `ds` for
/// bytes `+8..16` written before `start(ss0)`.
#[test]
fn start_kill_after_partial_write_with_disjoint_write_before_load_is_stale() {
    let src = "function %t(i64, i64) -> i64 {
    ss0 = explicit_slot 16, align = 8
    ss1 = explicit_slot 16, align = 8
block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss0
    store notrap v0, v2+8
    jump block1(v1, v2)
block1(v10: i64, v11: i64):
    v3 = stack_addr.i64 ss1
    store notrap v10, v3
    v4 = load.i64 notrap v3
    jump block2(v4, v11)
block2(v12: i64, v13: i64):
    store notrap v12, v13
    v5 = load.i64 notrap v13+8
    v6 = iadd v12, v5
    return v6
}";
    let (ss0, ss1) = (StackSlot::from_u32(0), StackSlot::from_u32(1));
    let f = run_flow(src, |f| {
        // start(ss0) heads block2 — after block1's ss1 live range, before partial store + disjoint load!
        vec![
            (vec![ss0], None, Block::from_u32(2), true),
            (vec![ss0], inst(f, 2, 1), Block::from_u32(2), false),
            (vec![ss1], None, Block::from_u32(1), true),
            (vec![ss1], inst(f, 1, 2), Block::from_u32(1), false),
        ]
    });
    assert_ne!(
        slot_of(&f, 2),
        slot_of(&f, 3),
        "ss0 merged with ss1 despite partial write failing to cover ss0+8:\n{}",
        f.display()
    );
}

/// Same-bytes rewrite inside a loop after `start(ss0)` is valid and must keep
/// merging with a disjoint slot.
#[test]
fn start_kill_in_loop_overwritten_same_bytes_still_merges() {
    let src = "function %t(i64) -> i64 {
    ss0 = explicit_slot 16, align = 8
    ss1 = explicit_slot 16, align = 8
block0(v0: i64):
    jump block1(v0)
block1(v1: i64):
    v2 = stack_addr.i64 ss0
    store notrap v1, v2
    v3 = load.i64 notrap v2
    v4 = stack_addr.i64 ss1
    store notrap v3, v4
    v5 = load.i64 notrap v4
    v6 = iconst.i64 1
    v7 = isub v1, v6
    brif v7, block1(v5), block2(v5)
block2(v8: i64):
    return v8
}";
    let (ss0, ss1) = (StackSlot::from_u32(0), StackSlot::from_u32(1));
    let f = run_flow(src, |f| {
        vec![
            (vec![ss0], None, Block::from_u32(1), true),
            (vec![ss0], inst(f, 1, 2), Block::from_u32(1), false),
            (vec![ss1], inst(f, 1, 2), Block::from_u32(1), true),
            (vec![ss1], inst(f, 1, 5), Block::from_u32(1), false),
        ]
    });
    assert_eq!(
        slot_of(&f, 2),
        slot_of(&f, 4),
        "valid loop start(ss0) with matching write+load should still merge:\n{}",
        f.display()
    );
}
