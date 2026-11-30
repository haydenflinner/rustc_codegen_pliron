//! The successor-param reuse path: when the header's arm already feeds a
//! live-out value into an existing successor param, every *other* edge
//! into that successor must supply the same value at that slot. A `brif`
//! latch's residual arm — or any other in-loop pred — passing `i - 1`
//! where the exit reads `i` slipped through the `harm` hit's early
//! `continue` (fuzz seed 20107 ran forever: the exit got the
//! next-iteration value, never the current one).

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vmap::VMap;
use rustc_hash::FxHashMap;

fn rotate(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::looprot::run_with(
        &mut after,
        &mut Analysis::default(),
        &mut VMap::default(),
        false,
        &FxHashMap::default(),
    );
    (before, after, k)
}

/// `i` counted down by a `brif` latch whose residual arm exits early with
/// `i - 1`; the header's arm exits with `acc` and the exit block also
/// reads `acc` directly. Reuse must see the arm's slot-0 arg is `i - 1`,
/// not `acc`, and refuse.
const WRONG_ARM: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 1
    v11 = iconst.i64 7
    v12 = band v0, v11
    jump block1(v12, v1)
block1(v3: i64, v4: i64):
    v6 = icmp eq v3, v1
    brif v6, block9(v4), block2
block2:
    v5 = band v3, v2
    v7 = isub v3, v2
    v8 = iadd v4, v3
    brif v5, block9(v7), block1(v7, v8)
block9(v9: i64):
    v10 = iadd v9, v4
    return v10
}";

/// Same shape, but a plain body block (not a latch) is the extra pred of
/// the exit — the outside-edge case.
const WRONG_PRED: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 1
    v11 = iconst.i64 7
    v12 = band v0, v11
    jump block1(v12, v1)
block1(v3: i64, v4: i64):
    v6 = icmp eq v3, v1
    brif v6, block9(v4), block2
block2:
    v5 = band v3, v2
    v7 = isub v3, v2
    brif v5, block9(v7), block3
block3:
    v8 = iadd v4, v3
    jump block1(v7, v8)
block9(v9: i64):
    v10 = iadd v9, v4
    return v10
}";

/// The reuse's good case: the residual arm does pass `acc` (the value the
/// header feeds that slot), so rotation is sound and should fire.
const RIGHT_ARM: &str = "function %f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    v2 = iconst.i64 1
    v11 = iconst.i64 7
    v12 = band v0, v11
    jump block1(v12, v1)
block1(v3: i64, v4: i64):
    v6 = icmp eq v3, v1
    brif v6, block9(v4), block2
block2:
    v5 = band v3, v2
    v7 = isub v3, v2
    v8 = iadd v4, v3
    brif v5, block9(v4), block1(v7, v8)
block9(v9: i64):
    v10 = iadd v9, v4
    return v10
}";

#[test]
fn live_residual_arm_wrong_slot_bails() {
    let (_, after, k) = rotate(WRONG_ARM);
    assert_eq!(k, 0, "rotated past a wrong-value residual arm:\n{}", after.display());
}

#[test]
fn outside_pred_wrong_slot_bails() {
    let (_, after, k) = rotate(WRONG_PRED);
    assert_eq!(k, 0, "rotated past a wrong-value outside edge:\n{}", after.display());
}

#[test]
fn live_residual_arm_right_slot_rotates() {
    let (before, after, k) = rotate(RIGHT_ARM);
    assert_ne!(k, 0, "did not rotate:\n{}", after.display());
    let cfg = Config { trials: 64, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}
