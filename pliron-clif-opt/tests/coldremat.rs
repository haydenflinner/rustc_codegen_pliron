//! `PLIRON_COLDREMAT` (step `coldremat`): a cold block's operand `a = x << K`
//! defined in hot code is rebuilt in the cold block, so a hot `a` whose
//! other uses take a shifted operand can die (image's
//! `filter_symmetric_row`: the panic's start index `i * 4` kept an `lsl`
//! per tap). Differentially checked.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn run(src: &str) -> (Function, Function, usize) {
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::clifpeep::cold_remat(&mut after);
    (before, after, k)
}

fn checked(before: &Function, after: &Function) {
    let cfg = Config { trials: 256, ..Config::default() };
    if let Err(m) = check(before, after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}

/// `v3 = v0 << 2` feeds a hot `iadd` (a shifted operand on aarch64) and the
/// cold block's report.
const TAP: &str = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 2
    v3 = ishl v0, v2
    v4 = iadd v1, v3
    v5 = icmp ult v0, v1
    brif v5, block1, block2
block1:
    return v4
block2 cold:
    return v3
}";

#[test]
fn the_cold_block_rebuilds_the_shift() {
    let (before, after, k) = run(TAP);
    assert_eq!(k, 1, "{}", after.display());
    let s = after.display().to_string();
    assert!(!s.contains("return v3"), "the cold block reads its own copy:\n{s}");
    checked(&before, &after);
}

/// A hot use that cannot take a shifted operand keeps `v3` alive anyway:
/// nothing to gain, nothing changes.
#[test]
fn a_hot_plain_use_keeps_it() {
    let (_, after, k) = run(&TAP.replace("block1:\n    return v4", "block1:\n    return v3"));
    assert_eq!(k, 0, "{}", after.display());
}
