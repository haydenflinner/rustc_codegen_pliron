//! `PLIRON_IVSTEP_DERIVED=1`: strength-reduces shift-derived and narrowed-offset
//! lockstep loop parameters (`j = (i + c) << k -> j + (c << k)` and
//! `j = ireduce(i) + base + c -> j + c`), matching `image::horizontal_sample`,
//! and drops the dead root counter cycle.

#[test]
fn ivstep_derived_rewrites_shift_and_narrow_and_drops_dead_root() {
    let src = "function %f(i64, i64, i32, i32, i64) -> f32x4 {
block0(v0: i64, v1: i64, v2: i32, v3: i32, v4: i64):
    v5 = iconst.i64 0
    v6 = f32const 0.0
    v7 = splat.f32x4 v6
    v8 = iconst.i64 4
    v9 = iconst.i32 1
    v10 = iconst.i64 1
    v11 = iconst.i64 2
    jump block1(v5, v7, v5, v2)
block1(v12: i64, v13: f32x4, v14: i64, v15: i32):
    jump block2
block2:
    v16 = iadd.i64 v0, v14
    v17 = load.f32 notrap v16
    v18 = uextend.i64 v15
    v19 = ishl.i64 v18, v8
    v20 = iadd.i64 v1, v19
    v21 = load.f32x4 notrap v20
    v22 = splat.f32x4 v17
    v23 = fmul.f32x4 v21, v22
    v24 = fadd.f32x4 v23, v13
    v25 = icmp.i64 eq v14, v4
    brif v25, block5(v24), block3
block3:
    v26 = ireduce.i32 v12
    v27 = iadd.i32 v26, v2
    v28 = iadd.i32 v27, v9
    v29 = icmp.i32 ult v28, v3
    brif v29, block4, block6(v28)
block4:
    v30 = iadd.i64 v12, v10
    v31 = ishl.i64 v30, v11
    jump block1(v30, v24, v31, v28)
block5(v32: f32x4):
    return v32
block6(v33: i32) cold:
    trap user1
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let before = f.display().to_string();
    assert!(before.contains("ishl v30"), "{before}");
    assert!(before.contains("ireduce.i32"), "{before}");

    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::ivscale::run_derived(&mut f, &mut an);
    assert_eq!(n, 2, "expected both shift-derived and narrowed-offset rewrites, got {n}\n{}", f.display());

    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags)
        .unwrap_or_else(|e| panic!("verifier failed:\n{}\n{e}", f.display()));

    let after = f.display().to_string();
    assert!(!after.contains("ireduce.i32"), "ireduce should be eliminated:\n{after}");
    assert!(
        after.contains("iadd") && after.contains("iconst.i64 4"),
        "expected shift-derived param to step by +4:\n{after}"
    );
    assert!(
        after.contains("iconst.i32 1"),
        "expected narrowed param to step by +1:\n{after}"
    );
    let h = f.layout.blocks().nth(1).unwrap();
    assert_eq!(
        f.dfg.block_params(h).len(),
        3,
        "dead root counter param should be removed:\n{after}"
    );
}

#[test]
fn ivstep_derived_rejects_mismatched_entry_and_live_shift() {
    // Entry passes `(0, 8)` instead of `(0, 0 << 2)`, so Rule A must skip.
    let src = "function %f(i64, i64, i32, i32, i64) -> f32x4 {
block0(v0: i64, v1: i64, v2: i32, v3: i32, v4: i64):
    v5 = iconst.i64 0
    v6 = iconst.i64 8
    v7 = f32const 0.0
    v8 = splat.f32x4 v7
    v9 = iconst.i64 4
    v10 = iconst.i32 1
    v11 = iconst.i64 1
    v12 = iconst.i64 2
    jump block1(v5, v8, v6, v2)
block1(v13: i64, v14: f32x4, v15: i64, v16: i32):
    v17 = iadd.i64 v0, v15
    v18 = load.f32 notrap v17
    v19 = uextend.i64 v16
    v20 = ishl.i64 v19, v9
    v21 = iadd.i64 v1, v20
    v22 = load.f32x4 notrap v21
    v23 = splat.f32x4 v18
    v24 = fmul.f32x4 v22, v23
    v25 = fadd.f32x4 v24, v14
    v26 = icmp.i64 eq v15, v4
    brif v26, block4(v25), block2
block2:
    v27 = ireduce.i32 v13
    v28 = iadd.i32 v27, v2
    v29 = iadd.i32 v28, v10
    v30 = icmp.i32 ult v29, v3
    brif v30, block3, block5(v29)
block3:
    v31 = iadd.i64 v13, v11
    v32 = ishl.i64 v31, v12
    jump block1(v31, v25, v32, v29)
block4(v33: f32x4):
    return v33
block5(v34: i32) cold:
    trap user1
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::ivscale::run_derived(&mut f, &mut an);
    assert_eq!(n, 1, "only narrowed-offset rule should fire:\n{}", f.display());
    let after = f.display().to_string();
    assert!(after.contains("ishl v31"), "mismatched shift must remain:\n{after}");
    let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
    cranelift_codegen::verify_function(&f, &flags)
        .unwrap_or_else(|e| panic!("verifier failed:\n{}\n{e}", f.display()));
}

#[test]
fn ivstep_derived_rejects_live_shift_result() {
    // `v32 = ishl v31, 2` has a second use in the exit block, so Rule A must skip.
    let src = "function %f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 1
    v4 = iconst.i64 2
    jump block1(v2, v2)
block1(v5: i64, v6: i64):
    v7 = iadd.i64 v5, v3
    v8 = ishl.i64 v7, v4
    v9 = icmp.i64 eq v6, v1
    brif v9, block2(v8), block1(v7, v8)
block2(v10: i64):
    return v10
}";
    let mut f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut an = pliron_clif_opt::pipeline::Analysis::default();
    let n = pliron_clif_opt::ivscale::run_derived(&mut f, &mut an);
    assert_eq!(n, 0, "live shift result must not be rewritten:\n{}", f.display());
}
