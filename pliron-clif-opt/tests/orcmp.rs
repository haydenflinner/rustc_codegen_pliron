//! orcmp (`PLIRON_ORCMP`, opt-in): a short-circuit chain of
//! compare-branches whose exit edges are identical merges into one
//! block computing the `bor`/`band` of the compares. Differentially
//! checked — the merge speculates covered loads and pure arithmetic,
//! which must be exactly invisible.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;

fn run(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let mut an = Analysis::default();
    let k = pliron_clif_opt::orcmp::run(&mut after, &mut an);
    (before, after, k)
}

fn diffcheck(before: &Function, after: &Function) {
    let cfg = Config {
        trials: 64,
        ..Config::default()
    };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

/// The brotli scan-loop shape: four equality tests against two keys,
/// the chain blocks reloading pair fields the head's wide copies
/// already cover.
const SCAN: &str = "function %f(i64, i32, i32, i64) -> i64 {
block0(v0: i64, v1: i32, v2: i32, v9: i64):
    v191 = load.i64 notrap v0
    v192 = load.i64 notrap v0+8
    v1997 = load.i32 notrap v0
    v194 = icmp.i32 eq v1, v1997
    brif v194, block63(v9), block45
block45:
    v1998 = load.i32 notrap v0+4
    v198 = icmp.i32 eq v1, v1998
    brif v198, block63(v9), block47
block47:
    v199 = icmp.i32 eq v2, v1997
    brif v199, block63(v9), block48
block48:
    v200 = icmp.i32 eq v2, v1998
    brif v200, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn scan_chain_merges() {
    let (before, after, k) = run(SCAN);
    assert_eq!(k, 1, "one chain merged:\n{}", after.display());
    let d = after.display().to_string();
    assert!(d.contains("bor"), "compare bor chain built:\n{d}");
    assert!(
        !d.contains("block45") && !d.contains("block47") && !d.contains("block48"),
        "chain blocks gone:\n{d}"
    );
    assert_eq!(
        d.lines().filter(|l| l.trim_start().starts_with("brif")).count(),
        1,
        "one branch survives:\n{d}"
    );
    diffcheck(&before, &after);
}

/// Pure extraction arithmetic in the chain blocks (the ushr/ireduce
/// of a wide-pair copy) hoists without any coverage requirement.
const EXTRACT: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v191 = load.i64 notrap v0
    v10 = ireduce.i32 v191
    v194 = icmp.i32 eq v10, v10
    brif v194, block63(v9), block45
block45:
    v20 = iconst.i64 32
    v11 = ushr.i64 v191, v20
    v12 = ireduce.i32 v11
    v198 = icmp.i32 eq v12, v10
    brif v198, block63(v9), block47
block47:
    v21 = iconst.i64 16
    v13 = ushr.i64 v191, v21
    v14 = ireduce.i32 v13
    v199 = icmp.i32 eq v14, v12
    brif v199, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn pure_extraction_chain_merges() {
    let (before, after, k) = run(EXTRACT);
    assert_eq!(k, 1, "extraction chain merged:\n{}", after.display());
    diffcheck(&before, &after);
}

/// An and-chain: the chain continues on the true edge, the shared
/// escape on the false edge.
const ANDCHAIN: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v10 = icmp eq v0, v1
    brif v10, block45, block63(v9)
block45:
    v11 = icmp ult v0, v1
    brif v11, block47, block63(v9)
block47:
    v12 = icmp ne v0, v1
    brif v12, block49, block63(v9)
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn and_chain_merges() {
    let (before, after, k) = run(ANDCHAIN);
    assert_eq!(k, 1, "and-chain merged:\n{}", after.display());
    let d = after.display().to_string();
    assert!(d.contains("band"), "compare band chain built:\n{d}");
    diffcheck(&before, &after);
}

/// The load in the chain block is NOT covered by any access in the
/// head — speculating it could fault, so nothing merges.
const WILD: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v10 = icmp eq v0, v1
    brif v10, block63(v9), block45
block45:
    v11 = load.i64 notrap v0
    v12 = icmp eq v11, v1
    brif v12, block63(v9), block47
block47:
    v14 = load.i64 notrap v0+8
    v13 = icmp ne v14, v1
    brif v13, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn uncovered_load_blocks_merge() {
    let (_, after, k) = run(WILD);
    assert_eq!(k, 0, "wild load must not speculate:\n{}", after.display());
}

/// A store in a chain block must not move.
const STORESHAPE: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v191 = load.i64 notrap v1
    v10 = icmp eq v0, v1
    brif v10, block63(v9), block45
block45:
    store.i64 notrap v0, v1
    v12 = icmp eq v0, v1
    brif v12, block63(v9), block47
block47:
    store.i64 notrap v0, v1+8
    v13 = icmp ne v0, v1
    brif v13, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn store_blocks_merge() {
    let (_, after, k) = run(STORESHAPE);
    assert_eq!(k, 0, "store must not hoist:\n{}", after.display());
}

/// A chain block with a second predecessor is not linear.
const TWOPRED: &str = "function %f(i64, i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v9: i64, v99: i8):
    v10 = icmp eq v0, v1
    brif v10, block63(v9), block45
block2:
    jump block45
block45:
    v12 = icmp eq v0, v1
    brif v12, block63(v9), block47
block47:
    v13 = icmp ne v0, v1
    brif v13, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn multi_pred_blocks_merge() {
    let (_, after, _) = run(TWOPRED);
    let d = after.display().to_string();
    assert!(
        d.contains("block45:"),
        "multi-pred chain block must not merge upward:\n{d}"
    );
}

/// Differing exit-edge arguments are not one outcome.
const DIFFARGS: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v10 = icmp eq v0, v1
    brif v10, block63(v9), block45
block45:
    v51 = iconst.i64 7
    v12 = icmp eq v0, v1
    brif v12, block63(v51), block47
block47:
    v13 = icmp ne v0, v1
    brif v13, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v52 = iconst.i64 1
    v53 = iadd v392, v52
    return v53
}";

#[test]
fn differing_args_block_merge() {
    let (_, after, k) = run(DIFFARGS);
    assert_eq!(k, 0, "different exit args are not one outcome:\n{}", after.display());
}

/// A chain block with params loses the merge (the param's definition
/// would vanish with the block).
const PARAMED: &str = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v9: i64):
    v10 = icmp eq v0, v1
    brif v10, block63(v9), block45(v1)
block45(v100: i64):
    v12 = icmp eq v0, v100
    brif v12, block63(v9), block47
block47:
    v13 = icmp ne v0, v1
    brif v13, block63(v9), block49
block49:
    v50 = iconst.i64 0
    return v50
block63(v392: i64):
    v51 = iconst.i64 1
    v52 = iadd v392, v51
    return v52
}";

#[test]
fn paramed_chain_block_blocks_merge() {
    let (_, after, _) = run(PARAMED);
    let d = after.display().to_string();
    assert!(
        d.contains("block45(v100: i64)"),
        "param'd chain block must not merge upward:\n{d}"
    );
}
