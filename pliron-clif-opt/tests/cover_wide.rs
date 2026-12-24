//! `clifpeep::cover` on a value wider than 64 bits: `ireduce.i64 (ushr x, 64)`
//! of an `i128` reads the high word, which a 64-bit mask cannot describe. The
//! shift by 64 overflowed the mask (a panic with overflow checks, `>> 0`
//! without: the low word's bits claimed for the high word's). blind-sig's
//! `u128` arithmetic reached it through `mask01`. Differentially checked.

use pliron_clif_opt::diffcheck::{Config, Facts, check};

#[test]
fn high_word_of_i128_keeps_its_mask() {
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 255
    v3 = band v0, v2
    v4 = uextend.i128 v3
    v5 = uextend.i128 v1
    v6 = iconst.i64 64
    v7 = ishl v5, v6
    v8 = bor v4, v7
    v9 = ushr v8, v6
    v10 = ireduce.i64 v9
    v11 = band v10, v2
    return v11
}";
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    pliron_clif_opt::clifpeep::mask01(&mut after);
    assert!(after.display().to_string().contains("band v10"), "{}", after.display());
    let cfg = Config { trials: 512, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{}", after.display());
    }
}
