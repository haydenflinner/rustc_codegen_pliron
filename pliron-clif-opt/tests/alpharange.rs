//! Differential checks for `PLIRON_ALPHARANGE=1` (`alpharange::run`).

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{check, Config, Facts};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn verify_and_diff(before: &Function, after: &Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(after, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
    check(before, after, &Facts::default(), &Config::default())
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
}

#[test]
fn ascii_alpha_four_block_folds_with_exact_semantics() {
    // Same shape as `lol_html`'s `tag_name_state`:
    //   'a'..'z' -> 1, 'A'..'Z' -> 1, < 'A' -> 2, else (mid or > 'z') -> 3.
    let src = "
function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 97
    v2 = icmp uge v0, v1
    brif v2, block1, block2
block1:
    v3 = iconst.i32 122
    v4 = icmp ule v0, v3
    brif v4, block4, block6
block2:
    v5 = iconst.i32 65
    v6 = icmp uge v0, v5
    brif v6, block3, block5
block3:
    v7 = iconst.i32 90
    v8 = icmp ule v0, v7
    brif v8, block4, block6
block4:
    v10 = iconst.i32 1
    return v10
block5:
    v11 = iconst.i32 2
    return v11
block6:
    v12 = iconst.i32 3
    return v12
}";
    let before = parse(src);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    let n = pliron_clif_opt::alpharange::run(&mut after, &cfg);
    assert_eq!(n, 1, "expected paired alpha fold:\n{}", after.display());
    assert!(after.display().to_string().contains("band"), "{}", after.display());
    verify_and_diff(&before, &after);
}

#[test]
fn non_aligned_pair_does_not_fold() {
    // [0x30, 0x45] carries across bit 0x20 — must NOT fold.
    let src = "
function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 0x50
    v2 = icmp uge v0, v1
    brif v2, block1, block2
block1:
    v3 = iconst.i32 0x65
    v4 = icmp ule v0, v3
    brif v4, block4, block5
block2:
    v5 = iconst.i32 0x30
    v6 = icmp uge v0, v5
    brif v6, block3, block5
block3:
    v7 = iconst.i32 0x45
    v8 = icmp ule v0, v7
    brif v8, block4, block5
block4:
    v10 = iconst.i32 1
    return v10
block5:
    v11 = iconst.i32 0
    return v11
}";
    let mut f = parse(src);
    let cfg = ControlFlowGraph::with_function(&f);
    assert_eq!(pliron_clif_opt::alpharange::run(&mut f, &cfg), 0);
}

#[test]
fn block_arg_iconst_in_absorbed_blocks_rematerialized_and_collapsed() {
    // Reproduces `lol_html`'s `tag_name_state` ICE: `b1` and `b3` each define
    // their own `iconst.i64 -1` and pass it as a `BlockArg` to the shared miss
    // target `block6(x, -1)`. Without rematerializing block-local `iconst`
    // args and equating equal `iconst`s in `dest_eq`, `b_mid` referenced the
    // deleted `v342` from `b1` (verifier failure / egraph `Value(u32::MAX)` ICE).
    let src = "
function %f(i32, i64) -> i64 {
block0(v0: i32, v10: i64):
    v1 = iconst.i32 97
    v2 = icmp uge v0, v1
    brif v2, block1, block2
block1:
    v3 = iconst.i32 122
    v4 = icmp ule v0, v3
    v342 = iconst.i64 -1
    brif v4, block4(v10), block6(v10, v342)
block2:
    v5 = iconst.i32 65
    v6 = icmp uge v0, v5
    v343 = iconst.i64 42
    brif v6, block3, block5(v10, v343)
block3:
    v7 = iconst.i32 90
    v8 = icmp ule v0, v7
    v344 = iconst.i64 -1
    brif v8, block4(v10), block6(v10, v344)
block4(v20: i64):
    return v20
block5(v21: i64, v22: i64):
    v23 = iadd v21, v22
    return v23
block6(v24: i64, v25: i64):
    v26 = iadd v24, v25
    return v26
}";
    let before = parse(src);
    let mut after = before.clone();
    let cfg = ControlFlowGraph::with_function(&after);
    let n = pliron_clif_opt::alpharange::run(&mut after, &cfg);
    assert_eq!(n, 1, "expected paired alpha fold:\n{}", after.display());
    verify_and_diff(&before, &after);
    // `block6(v10, -1)` from `b1` and `b3` must be recognized as equal so no
    // `b_mid` (> hi2) block is emitted.
    let txt = after.display().to_string();
    assert!(!txt.contains("icmp ugt"), "expected b_mid collapsed:\n{txt}");
}
