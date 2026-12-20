//! `PLIRON_RED_ADD_CSE=1`: folds `iadd.T(ireduce.T(a), ireduce.T(b))` to
//! `ireduce.T(s)` when the same block already computes `s = iadd.W(a, b)`
//! (or `b, a`), matching `lz4_flex::compress_internal`'s hash update.

#[test]
fn folds_reduced_add_to_same_block_wide_add() {
    unsafe {
        std::env::set_var("PLIRON_RED_ADD_CSE", "1");
    }
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = ireduce.i32 v0
    v4 = ireduce.i32 v1
    v5 = iadd.i32 v3, v4
    store notrap v5, v2
    v6 = iadd.i64 v1, v0
    return v6
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let n = pliron_clif_opt::clifpeep::iconst128(&mut f, true, false, false);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert!(n >= 1, "expected red_add_cse to fire, got {n}:\n{}", f.display());
    let text = f.display().to_string();
    assert!(!text.contains("iadd.i32"), "narrow iadd should be gone:\n{text}");
    assert!(text.contains("ireduce.i32 v6"), "should reuse wide add v6:\n{text}");
}
