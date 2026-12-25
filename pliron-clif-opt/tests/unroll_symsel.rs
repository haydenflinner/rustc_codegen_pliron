//! `PLIRON_UNROLL_SYMSEL=1`: `unroll`'s symbolic cursors (`p == base + K`
//! decided by offsets of one base) follow a `select` the trip decides.
//! zip's `Option` join passes the next cursor as `select(p == end, p, p +
//! 16)`; without the rule the cursor was unknown from the second trip, and
//! crc32fast's 16-stream `for x in v.iter_mut()` stayed a loop over a
//! `[uint64x2_t; 16]` in memory. Checked against the interpreter.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

/// `p` runs over `base..base + 64` in steps of 16; the next cursor is a
/// select on the end test, as an if-converted `Option` join leaves it.
const SRC: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 64
    v3 = iadd v0, v2
    jump block1(v0, v1)
block1(v4: i64, v5: i64):
    v6 = icmp eq v4, v3
    v7 = iconst.i64 16
    v8 = iadd v4, v7
    v9 = select v6, v4, v8
    brif v6, block3, block2
block2:
    v10 = iconst.i64 3
    v11 = imul v5, v10
    v12 = isub v4, v0
    v13 = iadd v11, v12
    jump block1(v9, v13)
block3:
    return v5
}";

#[test]
fn unroll_follows_a_decided_select_on_the_cursor() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_UNROLL_SYMSEL", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f: Function = before.clone();
    let n = pliron_clif_opt::unroll::run_with(
        &mut f,
        &mut Analysis::default(),
        &rustc_hash::FxHashSet::default(),
        &pliron_clif_opt::vmap::VMap::default(),
        &std::collections::HashMap::default(),
        true,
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
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
}
