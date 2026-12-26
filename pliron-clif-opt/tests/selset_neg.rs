//! `PLIRON_SELSET_NEG`: negated membership predicates (`x != K1 && x != K2 && ...`)
//! held in `select (x == K), 0, rest` / `select (x != K), rest, 0` / `band` chains
//! fold to the same range-check + bitmask test as positive `selset`, with
//! `brif` hit/miss targets swapped. Differentially checked.

use cranelift_codegen::ir::Function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};

const NEG_SELECT_CHAIN: &str = "function %f(i8) -> i64 {
block0(v0: i8):
    v1 = iconst.i8 32
    v2 = iconst.i8 9
    v3 = iconst.i8 13
    v4 = iconst.i8 10
    v5 = iconst.i8 0
    v6 = icmp eq v0, v1
    v7 = icmp eq v0, v2
    v8 = icmp eq v0, v3
    v9 = icmp ne v0, v4
    v10 = select v8, v5, v9
    v11 = select v7, v5, v10
    v12 = select v6, v5, v11
    brif v12, block1, block2
block1:
    v13 = iconst.i64 1
    return v13
block2:
    v14 = iconst.i64 0
    return v14
}";

const NEG_BAND_AND_FRONT: &str = "function %f(i8) -> i64 {
block0(v0: i8):
    v1 = iconst.i8 32
    v2 = icmp ne v0, v1
    brif v2, block1, block3
block1:
    v3 = iconst.i8 9
    v4 = iconst.i8 13
    v5 = iconst.i8 10
    v6 = iconst.i8 0
    v7 = icmp ne v0, v3
    v8 = icmp ne v0, v4
    v9 = icmp ne v0, v5
    v10 = band v8, v9
    v11 = select v7, v10, v6
    brif v11, block2, block3
block2:
    v12 = iconst.i64 7
    return v12
block3:
    v13 = iconst.i64 42
    return v13
}";

fn verify_and_diff(src: &str, expect_mask: &str) {
    if std::env::var_os("PLIRON_SELSET_NEG").is_none() {
        // SAFETY: every test in this binary enables the knob when unset;
        // passing `PLIRON_SELSET_NEG=0` overrides it to verify must-fail-off.
        unsafe { std::env::set_var("PLIRON_SELSET_NEG", "1"); }
    }
    let before: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut after = before.clone();
    let k = pliron_clif_opt::selset::run(&mut after);
    assert_eq!(k, 1, "expected selset to rewrite negated chain:\n{}", after.display());
    let text = after.display().to_string();
    assert!(
        text.contains("ushr"),
        "expected bitmask shift in rewritten CLIF:\n{text}"
    );
    assert!(
        text.contains(expect_mask),
        "expected mask {expect_mask} in rewritten CLIF:\n{text}"
    );
    cranelift_codegen::verify_function(
        &after,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap();
    let cfg = Config { trials: 512, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n{text}");
    }
}

#[test]
fn negated_select_chain_folds_to_bitmask() {
    verify_and_diff(NEG_SELECT_CHAIN, "0x0001_0000_2600");
}

#[test]
fn negated_band_and_front_branch_fold_to_bitmask() {
    verify_and_diff(NEG_BAND_AND_FRONT, "0x0001_0000_2600");
}

#[test]
fn different_variable_not_rewritten() {
    let src = "function %f(i8, i8) -> i64 {
block0(v0: i8, v1: i8):
    v2 = iconst.i8 32
    v3 = iconst.i8 9
    v4 = iconst.i8 10
    v5 = iconst.i8 0
    v6 = icmp eq v0, v2
    v7 = icmp eq v1, v3
    v8 = icmp ne v0, v4
    v9 = select v7, v5, v8
    v10 = select v6, v5, v9
    brif v10, block1, block2
block1:
    v11 = iconst.i64 1
    return v11
block2:
    v12 = iconst.i64 0
    return v12
}";
    let mut f: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    assert_eq!(pliron_clif_opt::selset::run(&mut f), 0);
}
