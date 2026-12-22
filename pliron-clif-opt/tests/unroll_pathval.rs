//! `PLIRON_UNROLL_PATHVAL=1`: `unroll`'s trip walk evaluates a loop's entry
//! count through block parameters along the edges that can run. sha2's
//! SHA-512 rounds `for t in (16..80).step_by(16)` enter the loop with
//! `StepBy`'s count as a join of `64 >> 4` and `(64 >> 4) + 1` behind the
//! dead test `64 & 15 != 0`; without the knob the count is undecided and
//! the loop stays. Checked against the interpreter.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

const SRC: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 64
    v2 = iconst.i64 4
    v3 = ushr v1, v2
    v4 = iconst.i64 15
    v5 = band v1, v4
    v6 = iconst.i64 0
    v7 = icmp ne v5, v6
    brif v7, block1, block2(v3)
block1:
    v8 = iconst.i64 1
    v9 = iadd v3, v8
    jump block2(v9)
block2(v10: i64):
    v11 = iconst.i64 7
    v20 = iconst.i8 1
    v21 = iconst.i64 9
    v22 = select v20, v10, v21
    jump block3(v22, v11)
block3(v12: i64, v13: i64):
    v14 = iconst.i64 0
    v15 = icmp ne v12, v14
    brif v15, block4, block5
block4:
    v16 = iconst.i64 1
    v17 = isub v12, v16
    v18 = imul v13, v0
    v19 = bxor v18, v12
    jump block3(v17, v19)
block5:
    return v13
}";

fn unroll(f: &mut Function) -> usize {
    pliron_clif_opt::unroll::run_with(
        f,
        &mut Analysis::default(),
        &rustc_hash::FxHashSet::default(),
        &pliron_clif_opt::vmap::VMap::default(),
        &std::collections::HashMap::default(),
        false,
    )
}

#[test]
fn unroll_takes_a_count_joined_behind_a_dead_test() {
    // Opt-in; this test binary holds only this test.
    unsafe { std::env::set_var("PLIRON_UNROLL_PATHVAL", "1") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f: Function = before.clone();
    let n = unroll(&mut f);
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
