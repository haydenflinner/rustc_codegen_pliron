//! `PLIRON_SUB_BOUND_FOLD=1`: folds `v + K` wraparound checks and
//! `v + K <= base` upper-bound checks when `base >= M` and every edge into
//! `v`'s block proves `v <= base - M` (`0 <= K <= M`), matching
//! `lz4_flex::compress_internal`'s bounded probe loop.

#[test]
fn folds_sub_bound_wrap_and_upper_checks_in_loop() {
    unsafe {
        std::env::set_var("PLIRON_SUB_BOUND_FOLD", "1");
    }
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 13
    v3 = icmp ult v1, v2
    brif v3, block6, block1
block1:
    v4 = iconst.i64 -12
    v5 = iadd v1, v4
    v6 = iconst.i64 1
    v7 = icmp ult v5, v6
    brif v7, block6, block2
block2:
    jump block3(v6)
block3(v8: i64):
    v9 = iconst.i64 8
    v10 = iadd v8, v9
    v11 = icmp ugt v8, v10
    brif v11, block7, block4
block4:
    v12 = icmp ule v10, v1
    brif v12, block5, block7
block5:
    v13 = iadd v0, v8
    v14 = load.i64 notrap v13
    v15 = iconst.i64 1
    v16 = iadd v8, v15
    v17 = icmp uge v5, v16
    brif v17, block3(v16), block6
block6:
    v18 = iconst.i64 0
    return v18
block7:
    trap user1
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::vrp::run_with_opts(&mut f, &mut an, &Default::default(), true);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert!(n >= 2, "expected both wrap and upper checks folded, got {n}:\n{}", f.display());
    let text = f.display().to_string();
    // block3 and block4 must jump unconditionally (no brif to trap block7).
    assert!(!text.contains("brif v11"), "{text}");
    assert!(!text.contains("brif v12"), "{text}");
}

#[test]
fn folds_sub_bound_via_non_underflowing_diff_guard() {
    unsafe {
        std::env::set_var("PLIRON_SUB_BOUND_FOLD", "1");
    }
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp ule v2, v1
    brif v3, block1, block7
block1:
    v4 = isub v1, v2
    v5 = iconst.i64 13
    v6 = icmp ult v4, v5
    brif v6, block6, block2
block2:
    v7 = iconst.i64 -12
    v8 = iadd v1, v7
    v9 = icmp ult v8, v2
    brif v9, block6, block3(v2)
block3(v10: i64):
    v11 = iconst.i64 8
    v12 = iadd v10, v11
    v13 = icmp ugt v10, v12
    brif v13, block7, block4
block4:
    v14 = icmp ule v12, v1
    brif v14, block5, block7
block5:
    v15 = iadd v0, v10
    v16 = load.i64 notrap v15
    v17 = iconst.i64 1
    v18 = iadd v10, v17
    v19 = icmp uge v8, v18
    brif v19, block3(v18), block6
block6:
    v20 = iconst.i64 0
    return v20
block7:
    trap user1
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::vrp::run_with_opts(&mut f, &mut an, &Default::default(), true);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert!(n >= 2, "expected both wrap and upper checks folded, got {n}:\n{}", f.display());
    let text = f.display().to_string();
    assert!(!text.contains("brif v13"), "{text}");
    assert!(!text.contains("brif v14"), "{text}");
}

#[test]
fn does_not_fold_sub_bound_without_no_underflow_guard() {
    unsafe {
        std::env::set_var("PLIRON_SUB_BOUND_FOLD", "1");
    }
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v4 = isub v1, v2
    v5 = iconst.i64 13
    v6 = icmp ult v4, v5
    brif v6, block6, block2
block2:
    v7 = iconst.i64 -12
    v8 = iadd v1, v7
    v9 = icmp ult v8, v2
    brif v9, block6, block3(v2)
block3(v10: i64):
    v11 = iconst.i64 8
    v12 = iadd v10, v11
    v13 = icmp ugt v10, v12
    brif v13, block7, block4
block4:
    v14 = icmp ule v12, v1
    brif v14, block5, block7
block5:
    v15 = iadd v0, v10
    v16 = load.i64 notrap v15
    return v16
block6:
    v20 = iconst.i64 0
    return v20
block7:
    trap user1
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let _ = pliron_clif_opt::vrp::run_with_opts(&mut f, &mut an, &Default::default(), true);
    let text = f.display().to_string();
    assert!(text.contains("brif v13"), "must not fold when v1 - v2 could underflow:\n{text}");
    assert!(text.contains("brif v14"), "must not fold when v1 - v2 could underflow:\n{text}");
}
