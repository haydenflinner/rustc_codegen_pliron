//! A region-frozen immunity (`*v1` immutable while the inlined clone that
//! borrowed it runs) cannot survive a call the frozen memory is handed to
//! in a write-capable position. The freeze is a derived fact — inline
//! leaf resolution, region tagging across block merges, caller-side
//! operand tracking — while the argument handoff is the physical one:
//! the callee may write the pointee through it, and when the two facts
//! conflict the handoff wins. This is the call-arm analogue of `kill`'s
//! `own` rule and of the `ncc` survival already yielding to `reach`.
//!
//! Real-world shape: cmp3 `Sets::build`'s join fold
//! (`s = s.insert(k)`, 2026-12-03). The 40-byte accumulator slot's
//! address reached `operand_frozen` through the inlined `&Vs`-taking
//! machinery; the post-call reloads are inside the frozen region and so
//! is the `try_call` — but the call passes the slot's own address as the
//! sret out-pointer, so the callee writes exactly those bytes. loadfwd
//! kept the pre-call scalar loads available across the call and aliased
//! word0/word4 of the post-call aggregate to the *previous* iteration's
//! values, stalling the lattice fixpoint (`n=2,[0,0]` forever).

use cranelift_codegen::ir::{Function, Inst, Opcode, Value};
use pliron::basic_block::BasicBlock;
use pliron::context::{Context, Ptr};
use rustc_hash::{FxHashMap, FxHashSet};

fn insts(f: &Function) -> Vec<Inst> {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).collect()
}

fn loads(f: &Function) -> usize {
    insts(f)
        .iter()
        .filter(|&&i| f.dfg.insts[i].opcode() == Opcode::Load)
        .count()
}

fn calls(f: &Function) -> Vec<Inst> {
    insts(f)
        .iter()
        .filter(|&&i| f.dfg.insts[i].opcode().is_call())
        .copied()
        .collect()
}

// v1 = &ss0 (40 bytes), operand-frozen over the whole body. The call
// receives v1 as arg0 — the sret shape: the callee writes the slot
// through it. The pre-call load dominates the post-call reload, exactly
// the convicted cmp3 shape reduced to one block.
const FN: &str = "function %f(i64) -> i64 {
    sig0 = (i64, i64)
    fn0 = %insert sig0
    ss0 = explicit_slot 40

block0(v0: i64):
    v1 = stack_addr.i64 ss0
    v7 = load.i64 notrap v1
    call fn0(v1, v0)
    v40 = load.i64 notrap v1
    v41 = iadd v7, v40
    return v41
}";

#[allow(clippy::too_many_arguments)]
fn run(
    f: &mut Function,
    breg: &FxHashMap<cranelift_codegen::ir::Block, Ptr<BasicBlock>>,
    ofz: &FxHashMap<Value, Vec<(u64, Ptr<BasicBlock>)>>,
    rpar: &pliron::cols::ColMap<Ptr<BasicBlock>, Ptr<BasicBlock>>,
    nocap: &FxHashMap<(Inst, u32), u64>,
    wclean: &FxHashSet<(Inst, u32)>,
) -> usize {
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
        ofz,
        breg,
        rpar,
        &FxHashMap::default(),
        &FxHashMap::default(),
        nocap,
        wclean,
    )
}

fn setup(f: &Function) -> (
    FxHashMap<cranelift_codegen::ir::Block, Ptr<BasicBlock>>,
    FxHashMap<Value, Vec<(u64, Ptr<BasicBlock>)>>,
    Context,
) {
    let mut ctx = Context::new();
    let frz = BasicBlock::new(&mut ctx, None, vec![]);
    let b0 = f.layout.entry_block().unwrap();
    let breg: FxHashMap<cranelift_codegen::ir::Block, Ptr<BasicBlock>> =
        [(b0, frz)].into_iter().collect();
    let ofz: FxHashMap<Value, Vec<(u64, Ptr<BasicBlock>)>> =
        [(Value::from_u32(1), vec![(40, frz)])].into_iter().collect();
    (breg, ofz, ctx)
}

#[test]
fn frozen_memory_handed_to_a_write_capable_call_still_clobbers() {
    let mut f = cranelift_reader::parse_functions(FN).unwrap().remove(0);
    let (breg, ofz, _ctx) = setup(&f);
    // arg0 `nocapture` (the cmp3 facts: sret out-pointer, extent 40) but
    // not write-certified: the callee writes through it during the call.
    let nocap: FxHashMap<(Inst, u32), u64> =
        [(calls(&f)[0], 0)].into_iter().map(|k| (k, u64::MAX)).collect();
    run(&mut f, &breg, &ofz, &pliron::cols::ColMap::default(), &nocap, &FxHashSet::default());
    assert_eq!(
        loads(&f),
        2,
        "post-call reload forwarded to the pre-call value across a call that writes the slot:\n{}",
        f.display()
    );
}

#[test]
fn frozen_memory_survives_a_write_certified_call() {
    let mut f = cranelift_reader::parse_functions(FN).unwrap().remove(0);
    let (breg, ofz, _ctx) = setup(&f);
    // The same handoff with the position write-certified (`wclean`): the
    // callee cannot write through it, the freeze is never in conflict,
    // and the forwarding must survive.
    let c = calls(&f)[0];
    let nocap: FxHashMap<(Inst, u32), u64> = [(c, 0)].into_iter().map(|k| (k, u64::MAX)).collect();
    let wclean: FxHashSet<(Inst, u32)> = [(c, 0)].into_iter().collect();
    run(&mut f, &breg, &ofz, &pliron::cols::ColMap::default(), &nocap, &wclean);
    assert_eq!(
        loads(&f),
        1,
        "frozen loc lost across a write-certified call:\n{}",
        f.display()
    );
}
