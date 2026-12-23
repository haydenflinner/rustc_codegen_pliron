//! `PLIRON_UNROLL_GUARD` with `PLIRON_UNROLL_EXITS`: a trip walk that has
//! used all its guards (`MAX_GUARDS`, 64) must not keep the next branch
//! into the same trapping block as an exit. `close_exits` would give that
//! block a parameter for the loop value it reads, the emitting walk would
//! then refuse it as a guard from the first branch on, run out of kept
//! exits and stop undecided, and `run_round`'s `trip(..).unwrap()`
//! panicked: rav1e's `cdef_analyze_superblock` (x86-64, where the guard is
//! on by default; ravif in image's tree).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

/// `for i in 0..22 { three bounds checks of 3i+1, 3i+2, 3i+3 against len,
/// all into one trap block that reads i; acc += x ^ i }`: 66 guards.
const SRC: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 7
    jump block1(v2, v3)
block1(v4: i64, v5: i64):
    v6 = iconst.i64 22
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
    v13 = iconst.i64 2
    v14 = iadd v9, v13
    v15 = icmp ult v14, v1
    brif v15, block4, block8
block4:
    v16 = iconst.i64 3
    v17 = iadd v9, v16
    v18 = icmp ult v17, v1
    brif v18, block5, block8
block5:
    v19 = bxor v0, v4
    v20 = iadd v5, v19
    v21 = iconst.i64 1
    v22 = iadd v4, v21
    jump block1(v22, v20)
block8 cold:
    v30 = iadd v4, v1
    trap user1
block9:
    return v5
}";

#[test]
fn guard_budget_spent_does_not_keep_the_trap_block_as_an_exit() {
    // This test binary holds only this test: the knobs are read once.
    unsafe { std::env::set_var("PLIRON_UNROLL_GUARD", "1") };
    unsafe { std::env::set_var("PLIRON_UNROLL_EXITS", "8") };
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f: Function = before.clone();
    pliron_clif_opt::unroll::run_with(
        &mut f,
        &mut Analysis::default(),
        &rustc_hash::FxHashSet::default(),
        &pliron_clif_opt::vmap::VMap::default(),
        &std::collections::HashMap::default(),
        false,
    );
    pliron_clif_opt::jumpthread::remove_unreachable_blocks(&mut f);
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &f, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", f.display());
    }
}
