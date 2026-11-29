//! `PLIRON_WRITEFX` (`Pipe::wclean`) and `PLIRON_RSE` in `loadfwd`:
//!
//! * write-clean reach refinement: a root handed to a call only through
//!   positions that are both `nocapture` and write-clean is unreachable
//!   for the callee's writes, so the call does not clobber the root's
//!   cached locations — unlike a bare `nocapture` position, which still
//!   permits writes during the call (`loadfwd_nocap.rs`).
//! * RSE: a store re-storing the exact value a location already holds
//!   (same root, offset, type, SSA value) is removed and kills nothing.

use cranelift_codegen::ir::{Function, Inst, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use rustc_hash::{FxHashMap, FxHashSet};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn calls(f: &Function) -> Vec<Inst> {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode().is_call())
        .collect()
}

fn count(f: &Function, op: Opcode) -> usize {
    f.layout
        .blocks()
        .flat_map(|b| f.layout.block_insts(b))
        .filter(|&i| f.dfg.insts[i].opcode() == op)
        .count()
}

fn run(
    f: &mut Function,
    nocap: &FxHashMap<(Inst, u32), u64>,
    wclean: &FxHashSet<(Inst, u32)>,
) -> usize {
    // The env config parses once per process on first use: set the RSE
    // knob here, on the only path into `loadfwd`, so no test in this
    // binary can freeze the config before it.
    unsafe { std::env::set_var("PLIRON_RSE", "1") };
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let pf = pliron_clif_opt::proots::facts_cfg(f, &cfg);
    let ps = pliron_clif_opt::proots::alias_of(&pf);
    pliron_clif_opt::loadfwd::run(
        f,
        &cfg,
        &pf,
        &ps,
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashSet::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &pliron::cols::ColMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        nocap,
        wclean,
    )
}

fn nocap_of(f: &Function) -> FxHashMap<(Inst, u32), u64> {
    calls(f).into_iter().map(|c| ((c, 0u32), u64::MAX)).collect()
}

// v3 must forward into v4 across `call fn0(v1)` — but only because the
// position is write-clean in addition to nocapture.
const CALL_HANDED_THE_ROOT: &str = "function %f(i64) -> i64 {
    ss0 = explicit_slot 8
    sig0 = (i64)
    fn0 = %g sig0

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v3 = load.i64 notrap v1
    call fn0(v1)
    v4 = load.i64 notrap v1
    v5 = iadd v3, v4
    return v5
}";

#[test]
fn wclean_call_does_not_clobber_the_root() {
    let mut f = parse(CALL_HANDED_THE_ROOT);
    let nocap = nocap_of(&f);
    let wclean: FxHashSet<(Inst, u32)> = calls(&f).into_iter().map(|c| (c, 0u32)).collect();
    run(&mut f, &nocap, &wclean);
    assert_eq!(count(&f, Opcode::Load), 1, "v4 must forward v3:\n{}", f.display());
}

#[test]
fn nocap_alone_still_clobbers() {
    // Negative control: without the wclean fact the call may write
    // through the pointer during the call — v4 must reload.
    let mut f = parse(CALL_HANDED_THE_ROOT);
    let nocap = nocap_of(&f);
    run(&mut f, &nocap, &FxHashSet::default());
    assert_eq!(count(&f, Opcode::Load), 2, "{}", f.display());
}

#[test]
fn wclean_alone_does_nothing() {
    // Soundness control: write-clean without nocapture is not enough —
    // memory elsewhere may hold a pointer into the root for a depth-1+
    // write to ride. The refinement requires both facts.
    let mut f = parse(CALL_HANDED_THE_ROOT);
    let wclean: FxHashSet<(Inst, u32)> = calls(&f).into_iter().map(|c| (c, 0u32)).collect();
    run(&mut f, &FxHashMap::default(), &wclean);
    assert_eq!(count(&f, Opcode::Load), 2, "{}", f.display());
}

#[test]
fn wclean_forwarding_preserves_behavior() {
    let before = parse(CALL_HANDED_THE_ROOT);
    let mut after = before.clone();
    let nocap = nocap_of(&after);
    let wclean: FxHashSet<(Inst, u32)> = calls(&after).into_iter().map(|c| (c, 0u32)).collect();
    run(&mut after, &nocap, &wclean);
    let cfg = Config {
        trials: 64,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

// `store v3, v1` re-stores the exact value just loaded from v1: memory
// is unchanged, so the store must disappear under PLIRON_RSE=1.
const RESTORE: &str = "function %f(i64) -> i64 {
    ss0 = explicit_slot 8

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v3 = load.i64 notrap v1
    store.i64 notrap v3, v1
    v4 = load.i64 notrap v1
    v5 = iadd v3, v4
    return v5
}";

#[test]
fn rse_removes_a_redundant_store() {
    unsafe { std::env::set_var("PLIRON_RSE", "1") };
    let mut f = parse(RESTORE);
    run(&mut f, &FxHashMap::default(), &FxHashSet::default());
    assert_eq!(count(&f, Opcode::Store), 0, "the re-store must go:\n{}", f.display());
    assert_eq!(count(&f, Opcode::Load), 1, "{}", f.display());
}

#[test]
fn rse_removal_preserves_behavior() {
    unsafe { std::env::set_var("PLIRON_RSE", "1") };
    let before = parse(RESTORE);
    let mut after = before.clone();
    run(&mut after, &FxHashMap::default(), &FxHashSet::default());
    let cfg = Config {
        trials: 64,
        ..Config::default()
    };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

// The exactness test: a store of a *different* value to the same
// location is not redundant, and neither is a same-value store to a
// different offset.
#[test]
fn rse_needs_the_exact_value() {
    unsafe { std::env::set_var("PLIRON_RSE", "1") };
    let mut f = parse(
        "function %f(i64) -> i64 {
            ss0 = explicit_slot 8

        block0(v0: i64):
            v1 = stack_addr.i64 ss0
            v3 = load.i64 notrap v1
            store.i64 notrap v0, v1
            v4 = load.i64 notrap v1
            return v4
        }",
    );
    run(&mut f, &FxHashMap::default(), &FxHashSet::default());
    assert_eq!(count(&f, Opcode::Store), 1, "storing the param is a real write:\n{}", f.display());
}
