//! `PLIRON_IVSCALE=1`: scales a unit-step loop counter `i` to `i << k` when
//! every non-compare use is `ishl i, k` and every latch edge guards `i <_u lim`
//! with `lim <=_u u_max >> k`, matching `lz4_flex::count_same_bytes`.

#[test]
fn scales_chunks_exact_counter_by_8() {
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 3
    v4 = ushr v1, v3
    v5 = iconst.i64 1
    jump block1(v0, v5)
block1(v6: i64, v7: i64):
    v8 = load.i64 notrap v6
    v9 = icmp eq v8, v2
    brif v9, block2, block3
block2:
    v10 = icmp ult v7, v4
    v11 = ishl v7, v3
    v12 = iadd v0, v11
    v13 = iadd v7, v5
    brif v10, block1(v12, v13), block4
block3:
    v14 = ishl v7, v3
    return v14
block4 cold:
    return v11
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::ivscale::run(&mut f, &mut an);
    cranelift_codegen::verify_function(
        &f,
        &cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder()),
    )
    .unwrap_or_else(|e| panic!("{e}\n{}", f.display()));
    assert_eq!(n, 1, "expected counter scaled:\n{}", f.display());
    let text = f.display().to_string();
    // Both in-loop and exit `ishl v7, 3` vanish; step becomes `+ 8`.
    assert!(!text.contains("ishl.i64 v7"), "{text}");
    assert!(!text.contains("ishl v7"), "{text}");
    assert!(text.contains("iconst.i64 8"), "{text}");
}

#[test]
fn does_not_scale_without_shift_safe_bound() {
    let src = "function %f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 3
    v5 = iconst.i64 1
    jump block1(v0, v5)
block1(v6: i64, v7: i64):
    v8 = load.i64 notrap v6
    v9 = icmp eq v8, v2
    brif v9, block2, block3
block2:
    v10 = icmp ult v7, v1
    v11 = ishl v7, v3
    v12 = iadd v0, v11
    v13 = iadd v7, v5
    brif v10, block1(v12, v13), block4
block3:
    return v1
block4 cold:
    return v11
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::ivscale::run(&mut f, &mut an);
    assert_eq!(n, 0, "must not scale unbounded limit:\n{}", f.display());
}
