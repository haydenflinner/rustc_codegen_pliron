//! `PLIRON_UNROLL_GUARD=1`: `unroll`'s trip walk keeps a branch it cannot
//! decide when one side only traps (a bounds check against a length the
//! walk does not know), with a trapping block of its own per copy, and
//! unrolls the rest. rustfft's `for chunk in 0..4 { .. twiddle_chunk[4 *
//! chunk - 1] .. }` checks the chunk against `chunks_exact`'s length.
//! Checked against the interpreter: in-range lengths return the sum,
//! short ones trap at the same trip as the loop did.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

/// `for i in 0..4 { if 3*i+1 >= len { trap } acc = acc * 5 + (x ^ i) }`,
/// with an `if i > 0` arm the walk decides per trip.
const SRC: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 7
    jump block1(v2, v3)
block1(v4: i64, v5: i64):
    v6 = iconst.i64 4
    v7 = icmp ult v4, v6
    brif v7, block2, block9
block2:
    v8 = iconst.i64 3
    v9 = imul v4, v8
    v10 = iconst.i64 1
    v11 = iadd v9, v10
    v12 = icmp ult v11, v1
    brif v12, block3, block8
block3:
    v13 = iconst.i64 0
    v14 = icmp ugt v4, v13
    brif v14, block4, block5(v5)
block4:
    v15 = iconst.i64 5
    v16 = imul v5, v15
    jump block5(v16)
block5(v17: i64):
    v18 = bxor v0, v4
    v19 = iadd v17, v18
    v20 = iconst.i64 1
    v21 = iadd v4, v20
    jump block1(v21, v19)
block8 cold:
    trap user1
block9:
    return v5
}";

#[test]
fn unroll_keeps_a_trapping_bounds_check_per_copy() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_UNROLL_GUARD", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f: Function = before.clone();
    let n = pliron_clif_opt::unroll::run_with(
        &mut f,
        &mut Analysis::default(),
        &rustc_hash::FxHashSet::default(),
        &pliron_clif_opt::vmap::VMap::default(),
        &std::collections::HashMap::default(),
        false,
    );
    pliron_clif_opt::jumpthread::remove_unreachable_blocks(&mut f);
    assert_eq!(n, 1, "not unrolled\n{}", f.display());
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(&f);
    let dt = cranelift_codegen::dominator_tree::DominatorTree::with_function(&f, &cfg);
    let back = f
        .layout
        .blocks()
        .any(|b| cfg.pred_iter(b).any(|p| dt.block_dominates(b, p.block)));
    assert!(!back, "a loop is left\n{}", f.display());
    let traps = f
        .layout
        .blocks()
        .filter(|&b| f.layout.last_inst(b).is_some_and(|i| f.dfg.insts[i].opcode() == Opcode::Trap))
        .count();
    assert_eq!(traps, 4, "one trapping block per copy\n{}", f.display());
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
}
