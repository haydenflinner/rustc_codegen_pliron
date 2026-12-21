//! `PLIRON_BITCAST_FOLD=1`: constant-fold scalar `bitcast` of `f32const`/
//! `f64const` to same-width integers in `jumpthread::eval` /
//! `fold_const_branches` (eliminates dead `RawVec` zero-fill arms in
//! `vec![0.0; N]`, e.g. `k_matmul_prep`).

use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::jumpthread;

fn run_fold(src: &str, expect_jumps: bool) {
    unsafe { std::env::set_var("PLIRON_BITCAST_FOLD", "1") };
    let before = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut f = before.clone();
    let n = jumpthread::fold_const_branches(&mut f);
    assert!(n > 0, "expected fold_const_branches to fire:\n{}", f.display());
    if expect_jumps {
        let text = f.display().to_string();
        assert!(!text.contains("brif"), "expected brif folded:\n{text}");
    }
    jumpthread::remove_unreachable_blocks(&mut f);
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    let s = check(
        &before,
        &f,
        &Facts::default(),
        &Config {
            trials: 64,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("{m}\n{}", f.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}

#[test]
fn folds_f64_pos_zero_bitcast_branch() {
    run_fold(
        "function %t() -> i32 {
block0:
    v0 = f64const 0.0
    v1 = bitcast.i64 v0
    v2 = iconst.i64 0
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i32 42
    return v4
block2:
    v5 = iconst.i32 99
    return v5
}",
        true,
    );
}

#[test]
fn preserves_f64_neg_zero_sign_bit() {
    run_fold(
        "function %t() -> i32 {
block0:
    v0 = f64const -0.0
    v1 = bitcast.i64 v0
    v2 = iconst.i64 0
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i32 1
    return v4
block2:
    v5 = iconst.i32 2
    return v5
}",
        true,
    );
}

#[test]
fn folds_f32_const_bitcast_branch() {
    run_fold(
        "function %t() -> i32 {
block0:
    v0 = f32const 0.0
    v1 = bitcast.i32 v0
    v2 = iconst.i32 0
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i32 7
    return v4
block2:
    v5 = iconst.i32 8
    return v5
}",
        true,
    );
}
