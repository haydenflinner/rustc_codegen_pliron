//! `PLIRON_TAILMERGE_STORE=1`: merge identical small `store; jump exit`
//! blocks whose successor returns (e.g. duplicated `sret` `return None`
//! blocks in `grisu::format_exact_opt` / `grisu::format_shortest`).

use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::tailmerge;

fn block_count(f: &cranelift_codegen::ir::Function) -> usize {
    f.layout.blocks().count()
}

fn verify_and_diff(before: &cranelift_codegen::ir::Function, after: &cranelift_codegen::ir::Function) {
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(after, &flags)
        .unwrap_or_else(|e| panic!("{e}\n{}", after.display()));
    let s = check(
        before,
        after,
        &Facts::default(),
        &Config {
            trials: 64,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("{m}\n{}", after.display()));
    assert!(s.compared > 0, "{:?}", s.why);
}

#[test]
fn merges_identical_sret_store_jump_exit_blocks() {
    unsafe { std::env::set_var("PLIRON_TAILMERGE_STORE", "1") };
    const SRC: &str = "function %t(i64, i32, i32) {
block0(v0: i64, v1: i32, v2: i32):
    brif v1, block1, block4
block4:
    brif v2, block2, block3
block1:
    v10 = iconst.i32 0
    store.i32 notrap v10, v0
    jump block9
block2:
    v11 = iconst.i32 0
    store.i32 notrap v11, v0
    jump block9
block3:
    v12 = iconst.i32 1
    store.i32 notrap v12, v0
    jump block9
block9:
    return
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    let n = tailmerge::run(&mut f);
    assert_eq!(n, 1, "expected block1 and block2 merged:\n{}", f.display());
    assert_eq!(block_count(&f), block_count(&before) - 1);
    verify_and_diff(&before, &f);
}

#[test]
fn skips_store_jump_to_non_return_block() {
    unsafe { std::env::set_var("PLIRON_TAILMERGE_STORE", "1") };
    const SRC: &str = "function %t(i64, i32, i32) -> i32 {
block0(v0: i64, v1: i32, v2: i32):
    brif v1, block1, block2
block1:
    v10 = iconst.i32 0
    store.i32 notrap v10, v0
    jump block3
block2:
    v11 = iconst.i32 0
    store.i32 notrap v11, v0
    jump block3
block3:
    brif v2, block4, block5
block4:
    v20 = iconst.i32 1
    return v20
block5:
    v21 = iconst.i32 2
    return v21
}";
    let before = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = before.clone();
    assert_eq!(tailmerge::run(&mut f), 0, "must not merge non-exit store blocks:\n{}", f.display());
}
