//! `PLIRON_SELKNOWN_PARAM`: a join parameter whose incoming edges a region's
//! facts decide. zip's `Option` join of `chunks_exact(32)` passes the
//! chunk's length as `phi(0, 32)` on the iterator's `has_next` test; the
//! loop body runs where `select(has_next, ptr, 0) != 0`, so `has_next` holds
//! and the length is 32 there. A parameter of a loop header (the guard
//! defined inside the loop) stays. Differentially checked.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn run(src: &str) -> (Function, Function) {
    unsafe { std::env::set_var("PLIRON_SELKNOWN_PARAM", "1") };
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::edgeknown::selects(&mut after);
    let cfg = Config { trials: 512, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
    (before, after)
}

#[test]
fn chunk_length_is_the_constant_where_the_chunk_exists() {
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 32
    v4 = iconst.i64 0
    v5 = icmp uge v0, v3
    brif v5, block2, block1

block1:
    jump block3(v4)

block2:
    jump block3(v3)

block3(v6: i64):
    v7 = select v5, v2, v4
    v8 = icmp eq v7, v4
    brif v8, block4, block5

block4:
    return v4

block5:
    v9 = icmp ult v1, v6
    v10 = uextend.i64 v9
    return v10
}";
    let (_, after) = run(src);
    let s = after.display().to_string();
    assert!(s.contains("ult v1, v3"), "{s}");
}

#[test]
fn loop_header_param_stays() {
    // `v6` is the header's parameter, 0 on entry and 32 on the back edge.
    // Past the loop `v11 == 0` holds, which contradicts the back edge's
    // guard `v11 != 0` — but that guard is the header's own test, a later
    // trip's, so the back edge was taken before it and `v6` is 32 whenever
    // the loop ran. Only a guard defined above the join counts.
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i64 32
    v4 = iconst.i64 0
    jump block1(v4, v0)

block1(v6: i64, v11: i64):
    v5 = icmp ne v11, v4
    brif v5, block2, block3

block2:
    v13 = iconst.i64 -1
    v12 = iadd v11, v13
    jump block1(v3, v12)

block3:
    v9 = icmp ult v1, v6
    v10 = uextend.i64 v9
    return v10
}";
    let (_, after) = run(src);
    let s = after.display().to_string();
    assert!(s.contains("ult v1, v6"), "{s}");
}
