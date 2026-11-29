//! `stepsink`: a post-step use of the pre-update recurrence param in
//! the step's own block keeps the param live across the step def and
//! forces the back-edge copy. Hoisting the use above the step — legal
//! across pure arithmetic always, across memory ops when `notrap` and
//! provably non-aliasing — kills the liveness overlap so the step
//! coalesces in place (`follow_epsilons`' `mov lr, x21`, ~439k
//! executions per regex run). Differentially checked.

use cranelift_codegen::ir::{Function, Inst, Value};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::target::Target;
use rustc_hash::{FxHashMap, FxHashSet};

// The follow_epsilons sparse-insert shape: the step `v11 = iadd v7, 1`
// is computed mid-block, the len writeback `store v11, v0+16` (v0 a
// rustc-`noalias` entry param) follows it, and the sparse store
// `store v7, v100+8` reads the pre-update len as a *value* — not
// rebaseable, but movable.
const SPARSE: &str = "function %t(i64, i64, i64, i64) -> i64 {
    sig0 = (i64) -> i64
    fn0 = %g sig0
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    store.i64 notrap v7, v100+8
    v13 = icmp ne v11, v2
    brif v13, block2(v11), block5
block5:
    return v2
}";

// Same loop, but the writeback goes through a param with no `noalias`
// fact: the reorder must not fire.
const PLAINWB: &str = "function %t(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    store.i64 notrap v7, v100+8
    v13 = icmp ne v11, v2
    brif v13, block2(v11), block5
block5:
    return v2
}";

// Same as SPARSE, but the noalias param's provenance is planted in
// memory: no shelter, a loaded pointer could be it — no reorder.
const PLANTED: &str = "function %t(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    store notrap v0, v1+8
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    store.i64 notrap v7, v100+8
    v13 = icmp ne v11, v2
    brif v13, block2(v11), block5
block5:
    return v2
}";

// A pure post-step use hoists with no memory proof at all.
const PUREUSE: &str = "function %t(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    v21 = iconst.i64 3
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    v60 = ishl v7, v21
    store.i64 notrap v60, v100+8
    v13 = icmp ne v11, v2
    brif v13, block2(v11), block5
block5:
    return v2
}";

// The pre-update use is in another block the step dominates: can't
// reorder across blocks — no fire.
const OTHERBLK: &str = "function %t(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    jump block3
block3:
    store.i64 notrap v7, v100+8
    v13 = icmp ne v11, v2
    brif v13, block2(v11), block5
block5:
    return v2
}";

// The pre-update value feeds the back edge of the step's own block
// (terminator use): stays live to the end of the block regardless.
const EDGEARG: &str = "function %t(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v100 = load.i64 notrap v1
    jump block2(v3)
block2(v7: i64):
    v10 = iconst.i64 1
    store.i64 notrap v2, v100
    v11 = iadd v7, v10
    store notrap v11, v0+16
    store.i64 notrap v7, v100+8
    v13 = icmp ne v11, v2
    brif v13, block4, block5
block4:
    jump block2(v11)
block5:
    return v2
}";

fn facts_sparse() -> (FxHashSet<Value>, FxHashMap<Value, (u64, bool)>) {
    // v0 is the rustc-`noalias` entry param, 40 bytes dereferenceable
    // writable — the SparseSet-shaped object.
    let na: FxHashSet<Value> = [Value::from_u32(0)].into_iter().collect();
    let deref: FxHashMap<Value, (u64, bool)> = [(Value::from_u32(0), (40, true))].into_iter().collect();
    (na, deref)
}

fn run(src: &str, with_na: bool) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    let (na, deref) = if with_na {
        facts_sparse()
    } else {
        (FxHashSet::default(), FxHashMap::default())
    };
    let n = pliron_clif_opt::rebase::run_stepsink(
        &mut f,
        &mut Analysis::default(),
        Target::aarch64(),
        &na,
        &FxHashSet::default(),
        &deref,
        &FxHashMap::default(),
    );
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    (before, f, n)
}

fn diffcheck(before: &Function, f: &Function) {
    let mut cfg = Config::default();
    cfg.trials = 64;
    if let Err(m) = check(before, f, &Facts::default(), &cfg) {
        panic!("{m}\n{}", f.display());
    }
}

/// Position of `inst` within its block.
fn pos(f: &Function, inst: Inst) -> usize {
    let b = f.layout.inst_block(inst).unwrap();
    f.layout.block_insts(b).position(|i| i == inst).unwrap()
}

/// The block2 layout order of the step `iadd v7, 1` and the two stores
/// keyed as `(name, inst)`: step, writeback (offset 16), sparse (+8).
fn order(f: &Function) -> (usize, usize, usize) {
    let mut step = None;
    let mut wb = None;
    let mut sparse = None;
    for b in f.layout.blocks() {
        for i in f.layout.block_insts(b) {
            match f.dfg.insts[i] {
                cranelift_codegen::ir::InstructionData::Store { offset, .. } => {
                    match i32::from(offset) {
                        16 => wb = Some(pos(f, i)),
                        8 => sparse = Some(pos(f, i)),
                        _ => {}
                    }
                }
                cranelift_codegen::ir::InstructionData::Binary {
                    opcode: cranelift_codegen::ir::Opcode::Iadd,
                    ..
                } => {
                    if f.layout
                        .inst_block(i)
                        .is_some_and(|b| f.layout.block_insts(b).count() > 3)
                    {
                        step = Some(pos(f, i));
                    }
                }
                _ => {}
            }
        }
    }
    (step.unwrap(), wb.unwrap(), sparse.unwrap())
}

#[test]
fn sparse_store_hoists_above_step() {
    let (before, f, n) = run(SPARSE, true);
    assert!(n >= 1, "no hoist: {}", f.display());
    let (step, wb, sparse) = order(&f);
    assert!(
        sparse < step && step < wb,
        "want sparse < step < writeback, got sparse={sparse} step={step} wb={wb}\n{}",
        f.display()
    );
    diffcheck(&before, &f);
}

#[test]
fn no_noalias_no_fire() {
    let (_before, f, n) = run(PLAINWB, false);
    assert_eq!(n, 0, "fired without noalias facts: {}", f.display());
}

#[test]
fn planted_provenance_no_fire() {
    let (_before, f, n) = run(PLANTED, true);
    assert_eq!(n, 0, "fired despite planted provenance: {}", f.display());
}

#[test]
fn pure_use_hoists_without_proofs() {
    // No noalias facts at all: the ishl use of the pre-update value is
    // pure arithmetic and hoists across the writeback store freely.
    let (before, f, n) = run(PUREUSE, false);
    assert!(n >= 1, "pure use not hoisted: {}", f.display());
    diffcheck(&before, &f);
}

#[test]
fn other_block_use_no_fire() {
    let (_before, f, n) = run(OTHERBLK, true);
    assert_eq!(n, 0, "fired with a cross-block use: {}", f.display());
}

#[test]
fn edge_arg_use_still_fires_when_not_live_through() {
    // The back edge passes the step, not `v7` — the terminator does
    // not use `v7`, so this is the same shape as SPARSE plus an
    // explicit pass-through block: hoisting still legal and useful.
    let (before, f, n) = run(EDGEARG, true);
    assert!(n >= 1, "no hoist: {}", f.display());
    diffcheck(&before, &f);
}
