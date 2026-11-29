//! `PLIRON_INVPARAM_PROFIT=1`: a mixed loop split must pay for the edges it
//! reroutes. chars_alpha's scan loop is the negative shape: one no-op edge
//! passes the count back unchanged, while the hot edges increment it; moving
//! the count to a preheader fragments the hot loop for one saved edge value.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::pipeline::Analysis;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

/// One invariant-passing edge (the miss) against one incrementing edge (the
/// hit), one invariant value: cost 1, benefit 1, so the profitability guard
/// keeps the single-header loop (ties reject).
const COUNT_SCAN: &str = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0, v1)

block1(v2: i64, v3: i64):
    v4 = icmp eq v2, v1
    brif v4, block4, block2

block2:
    v5 = uload8.i64 notrap v2
    v100 = iconst.i64 97
    v6 = icmp uge v5, v100
    brif v6, block3, block5

block3:
    v101 = iconst.i64 1
    v7 = iadd v2, v101
    v8 = iadd v3, v101
    jump block1(v7, v8)

block5:
    v102 = iconst.i64 1
    v9 = iadd v2, v102
    jump block1(v9, v3)

block4:
    return v3
}
";

/// serde_json's escape-scan shape: one inner edge carries three invariant
/// values and only one outer re-entry pays the forwarding block. Benefit 3,
/// cost 1, so the same guard keeps the profitable split.
const MULTI_INVARIANT_SCAN: &str = "
function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v4 = iconst.i64 0
    jump block1(v4, v0, v1, v4)

block1(v5: i64, v2: i64, v3: i64, v20: i64):
    v6 = iadd v2, v5
    v7 = uload8.i64 notrap v6
    v101 = iconst.i64 34
    v8 = icmp eq v7, v101
    brif v8, block3(v5, v2, v3, v20), block2

block2:
    v102 = iconst.i64 1
    v10 = iadd v5, v102
    v11 = icmp ult v10, v3
    brif v11, block1(v10, v2, v3, v20), block4(v20)

block3(v12: i64, v13: i64, v14: i64, v21: i64):
    v103 = iconst.i64 1
    v15 = iadd v12, v103
    v16 = iadd v13, v15
    v17 = isub v14, v15
    v104 = iconst.i64 1
    v22 = iadd v21, v104
    v105 = iconst.i64 0
    v18 = icmp eq v17, v105
    v19 = iconst.i64 0
    brif v18, block4(v22), block1(v19, v16, v17, v22)

block4(v30: i64):
    return v30
}
";

#[test]
fn minority_single_invariant_does_not_split() {
    unsafe { std::env::set_var("PLIRON_INVPARAM_PROFIT", "1") };
    let mut f = parse(COUNT_SCAN);
    let k = pliron_clif_opt::invparam::run(&mut f, &mut Analysis::default());
    assert_eq!(k, 0, "minority single-invariant edge still split the loop:\n{}", f.display());
}

#[test]
fn profitable_multi_invariant_still_splits() {
    unsafe { std::env::set_var("PLIRON_INVPARAM_PROFIT", "1") };
    let mut f = parse(MULTI_INVARIANT_SCAN);
    let k = pliron_clif_opt::invparam::run(&mut f, &mut Analysis::default());
    assert!(k > 0, "profitable invariant split was refused:\n{}", f.display());
}
