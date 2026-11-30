//! `loopidiom::trip_max` bounds a slice loop by the guard on its length:
//! `end = start + uextend(len) * 4` behind `len <u 9` gives at most 9
//! trips (8 plus the conservative round-up). After loop rotation the
//! guarded block is entered from two `brif`s, each with its own copy of
//! the guard, and the length arrives as a block param — the bound must
//! take the max over both edges. loopvec/punroll use it to skip
//! 16-lane / x8 clones that can never run (bench `arrayvec`).

use cranelift_codegen::dominator_tree::DominatorTree;
use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::{Block, Function, Value};

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

const SRC: &str = "
function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = iconst.i64 0
    v9 = iconst.i32 9
    v4 = iconst.i64 4
    v36 = iconst.i64 36
    v32 = iconst.i64 32
    v2 = imul v1, v36
    v14 = iadd v0, v2
    jump block1(v0, v3)

block1(v15: i64, v72: i64):
    v22 = icmp eq v15, v14
    brif v22, block3(v72), block2(v15, v72)

block2(v82: i64, v83: i64):
    v24 = iadd v82, v36
    v30 = iadd v82, v32
    v31 = load.i32 notrap v30
    v33 = uextend.i64 v31
    v80 = icmp ult v31, v9
    brif v80, block7(v82, v83, v24, v33), block6

block12(v187: i64, v197: i64):
    v91 = iadd v187, v32
    v92 = load.i32 notrap v91
    v93 = uextend.i64 v92
    v90 = iadd v187, v36
    v94 = icmp ult v92, v9
    brif v94, block7(v187, v197, v90, v93), block6

block7(v85: i64, v86: i64, v87: i64, v88: i64):
    v47 = imul v88, v4
    v48 = iadd v85, v47
    jump block8(v85, v86)

block8(v49: i64, v74: i64):
    v56 = icmp ne v49, v48
    brif v56, block9(v49, v74), block11(v74)

block9(v95: i64, v96: i64):
    v58 = iadd v95, v4
    v63 = load.i32 notrap v95
    v64 = uextend.i64 v63
    v66 = iadd v96, v64
    v99 = icmp ne v58, v48
    brif v99, block9(v58, v66), block11(v66)

block11(v97: i64):
    v84 = icmp eq v87, v14
    brif v84, block3(v97), block12(v87, v97)

block6:
    trap user1

block3(v70: i64):
    return v70
}
";

fn block(n: u32) -> Block {
    Block::from_u32(n)
}

fn val(f: &Function, name: &str) -> Value {
    // Values keep their textual numbers through the reader.
    let n: u32 = name.trim_start_matches('v').parse().unwrap();
    let v = Value::from_u32(n);
    assert!(f.dfg.value_is_valid(v), "{name}");
    v
}

#[test]
fn slice_loop_bounded_by_len_guard() {
    let f = parse(SRC);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(9);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).expect("entry arg");
    assert_eq!(iv0, val(&f, "v49"));
    let m = pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, val(&f, "v48"), 4, false);
    assert_eq!(m, Some(9));
    // The byte span is structurally `len * 4`, so the four-byte step hits
    // the `!=` bound exactly: this is a fact, not only a cost bound, and a
    // peel of eight copies may delete the residual loop.
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max_exact(&f, &cfg, &dt, h, iv0, val(&f, "v48"), 4, false, true, false),
        Some(9)
    );
}

/// A peeled counted loop's bound can be an `isub len, 0` cparm leaves
/// behind when a branch arg folds to `0` through the subtract: `len - 0`
/// is `len`, so the guard bound on `len` is the trip span and the entry
/// `0 != len` check is what proves `len >= c` for the peeled `+ 1`.
const SRC_SUB0: &str = "
function %f(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 9
    v2 = iconst.i32 0
    v3 = icmp ult v0, v1
    brif v3, block1, block9

block1:
    v4 = isub.i32 v0, v2
    v5 = icmp ne v2, v4
    brif v5, block2(v2), block9

block2(v6: i32):
    v10 = iconst.i32 1
    v7 = iadd.i32 v6, v10
    v11 = icmp eq v7, v4
    brif v11, block9, block3(v7)

block3(v12: i32):
    v13 = iadd.i32 v12, v10
    v14 = icmp ne v13, v4
    brif v14, block3(v13), block9

block9:
    v15 = iconst.i32 0
    return v15
}
";

#[test]
fn isub_zero_bound_counts_like_its_base() {
    let f = parse(SRC_SUB0);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(3);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).expect("entry arg");
    assert_eq!(iv0, val(&f, "v7"));
    let bound = val(&f, "v4");
    // `len <u 9` and `len != 0` on the way in: at most 8 trips (plus the
    // round-up), and the bound is a fact the peel may delete the loop on.
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, bound, 1, false),
        Some(9)
    );
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max_exact(&f, &cfg, &dt, h, iv0, bound, 1, false, true, false),
        Some(9)
    );
}

#[test]
fn isub_zero_bound_without_entry_check_is_not_exact() {
    // Same shape but the `0 != len` entry guard is gone: `len` may be 0,
    // `iv0 - 1 == bound` is no longer provable, so only the cost bound
    // stands — the residual must stay.
    let src = SRC_SUB0.replace("v5 = icmp ne v2, v4", "v5 = iconst.i32 1");
    let f = parse(&src);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(3);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).unwrap();
    let bound = val(&f, "v4");
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, bound, 1, false),
        Some(9)
    );
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max_exact(&f, &cfg, &dt, h, iv0, bound, 1, false, true, false),
        None
    );
}

#[test]
fn unguarded_length_has_no_small_bound() {
    // Drop the guard on the rotated entry: block12 now branches on `v22`,
    // which says nothing about `v92`, so the param's max is unbounded.
    let src = SRC.replace("brif v94, block7(v187", "brif v22, block7(v187");
    let f = parse(&src);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(9);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).unwrap();
    let m = pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, val(&f, "v48"), 4, false);
    assert!(m.is_none_or(|m| m > 1 << 30), "{m:?}");
}

/// `x % 9` after the full-width magic expansion, then truncated to i32:
/// arrayvec's `let n = (x % 9) as u32; for j in 0..n`. Even though the
/// remainder opcode is gone, the exact magic quotient sequence still proves
/// the i32 bound is at most 8.
const SRC_MAGICREM: &str = "
function %f(i64) -> i32 {
block0(v0: i64):
    v1 = iconst.i64 -2049638230412172401
    v2 = iconst.i64 3
    v3 = iconst.i64 9
    v4 = umulhi v0, v1
    v5 = ushr v4, v2
    v6 = imul v5, v3
    v7 = isub v0, v6
    v8 = ireduce.i32 v7
    v9 = iconst.i32 0
    jump block1(v9)

block1(v10: i32):
    v11 = icmp ult v10, v8
    brif v11, block2, block3

block2:
    v12 = iconst.i32 1
    v13 = iadd v10, v12
    jump block1(v13)

block3:
    return v8
}
";

#[test]
fn magic_remainder_bounds_counted_loop() {
    let f = parse(SRC_MAGICREM);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(1);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).unwrap();
    let bound = val(&f, "v8");
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, bound, 1, false),
        Some(9)
    );
    assert_eq!(
        pliron_clif_opt::loopidiom::trip_max_exact(&f, &cfg, &dt, h, iv0, bound, 1, false, false, false),
        Some(9)
    );
}

#[test]
fn lookalike_wrong_magic_has_no_remainder_bound() {
    // The recognition is not just `x - q*d`: a wrong multiplier is not the
    // full-width division by 9, so no `<= 8` fact exists.
    let src = SRC_MAGICREM.replace("-2049638230412172401", "-2049638230412172400");
    let f = parse(&src);
    let cfg = ControlFlowGraph::with_function(&f);
    let dt = DominatorTree::with_function(&f, &cfg);
    let h = block(1);
    let iv0 = pliron_clif_opt::loopidiom::entry_arg(&f, &cfg, &dt, h, 0).unwrap();
    let bound = val(&f, "v8");
    assert!(
        pliron_clif_opt::loopidiom::trip_max(&f, &cfg, &dt, h, iv0, bound, 1, false)
            .is_none_or(|m| m > 1 << 30)
    );
    assert!(
        pliron_clif_opt::loopidiom::trip_max_exact(&f, &cfg, &dt, h, iv0, bound, 1, false, false, false)
            .is_none_or(|m| m > 1 << 30)
    );
}
