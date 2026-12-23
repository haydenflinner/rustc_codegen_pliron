//! Step `nfold0` (`PLIRON_NFOLD_EARLY`): an if-converted
//! `Enumerate<slice::Iter>::next` join selects on the end test twice and
//! re-tests it after the join. `fold_same_cond_selects` takes the inner
//! select away, `split_rejoin_tests` copies the join into each arm.

use cranelift_codegen::ir::{Function, Opcode};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::jumpthread;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap_or_else(|e| panic!("{e}\n{src}")).remove(0)
}

fn verify(f: &Function) {
    cranelift_codegen::verifier::verify_function(f, &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()))
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
}

fn count(f: &Function, op: Opcode) -> usize {
    f.layout.blocks().flat_map(|b| f.layout.block_insts(b)).filter(|&i| f.dfg.insts[i].opcode() == op).count()
}

fn same(before: &Function, after: &Function) {
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{}", after.display());
    }
}

#[test]
fn a_select_under_a_select_on_the_same_test_folds() {
    let src = "function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = icmp eq v0, v1
    v5 = iconst.i64 0
    v6 = select v4, v5, v2
    v7 = select v4, v5, v6
    v8 = select v4, v6, v3
    v9 = select v4, v8, v2
    v10 = iadd v7, v9
    return v10
}";
    let before = parse(src);
    let mut f = before.clone();
    let n = jumpthread::fold_same_cond_selects(&mut f);
    verify(&f);
    same(&before, &f);
    assert_eq!(n, 3, "{}", f.display());
}

#[test]
fn a_select_on_another_test_stays() {
    let src = "function %f(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = icmp eq v0, v1
    v11 = icmp ult v0, v1
    v5 = iconst.i64 0
    v6 = select v11, v5, v2
    v7 = select v4, v5, v6
    return v7
}";
    let mut f = parse(src);
    assert_eq!(jumpthread::fold_same_cond_selects(&mut f), 0, "{}", f.display());
}

/// `for (i, w) in ws.iter().enumerate()` as the first jumpthread leaves
/// it: block1 is the header's `Option` join and tests `p == end` again.
const LOOP: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 8
    v20 = ishl v1, v3
    v21 = iconst.i64 2047
    v22 = band v1, v21
    v23 = iadd v0, v22
    jump block1(v0, v2, v2)
block1(v4: i64, v5: i64, v6: i64):
    v7 = icmp eq v4, v23
    brif v7, block2, block3
block2:
    jump block4(v2, v5)
block3:
    v8 = iconst.i64 4
    v9 = iadd v4, v8
    v10 = iconst.i64 1
    v11 = iadd v5, v10
    jump block4(v9, v11)
block4(v12: i64, v13: i64):
    v14 = select v7, v4, v12
    brif v7, block5, block6
block5:
    return v6
block6:
    v15 = imul v5, v14
    v16 = iadd v6, v15
    jump block1(v14, v13, v16)
}";

#[test]
fn a_join_that_retests_its_branch_is_split_into_the_arms() {
    let before = parse(LOOP);
    let mut f = before.clone();
    let n = jumpthread::split_rejoin_tests(&mut f);
    verify(&f);
    same(&before, &f);
    assert_eq!(n, 1, "{}", f.display());
    // Only the header tests `v7` now.
    assert_eq!(count(&f, Opcode::Brif), 1, "{}", f.display());
    assert_eq!(count(&f, Opcode::Select), 0, "{}", f.display());
}

#[test]
fn a_join_read_past_both_successors_stays() {
    // block7 is reached from both of the join's successors and reads v12.
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v7 = icmp eq v0, v1
    brif v7, block2, block3
block2:
    jump block4(v2)
block3:
    v8 = iconst.i64 4
    v9 = iadd v0, v8
    jump block4(v9)
block4(v12: i64):
    brif v7, block5, block6
block5:
    jump block7
block6:
    jump block7
block7:
    return v12
}";
    let mut f = parse(src);
    assert_eq!(jumpthread::split_rejoin_tests(&mut f), 0, "{}", f.display());
}
