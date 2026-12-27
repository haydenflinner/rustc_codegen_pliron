//! `PLIRON_SLP_ACC_SEL=1`: SLP packing of loop-carried select-based lane
//! accumulators (`f64x2` / `f32x4` / `i64x2` / `i32x4`), including `bitcast`
//! (`total_cmp`), narrowed bitmap tests (`(ireduce.i32(mask) & (1<<k)) != 0`),
//! exit-only `brif` trampolines, and shadow latch params.
//!
//! Run with `PLIRON_SLP_ACC_SEL=0` to verify the positive tests fail without
//! the rule.

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_codegen::verify_function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::slp::run_with;
use rustc_hash::FxHashSet;

fn knob() {
    if std::env::var_os("PLIRON_SLP_ACC_SEL").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC_SEL", "1") };
    }
    if std::env::var_os("PLIRON_SLP_ACC").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC", "1") };
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn run_slp(func: &mut Function, x64: bool, cmp64: bool) -> usize {
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let k = run_with(func, &mut an, &na, true, x64, cmp64);
    let flags = settings::Flags::new(settings::builder());
    verify_function(func, &flags)
        .unwrap_or_else(|e| panic!("verify failed: {e}\n{}", func.display()));
    k
}

fn same(before: &Function, after: &Function, trials: u32) {
    let s = check(
        before,
        after,
        &Facts::default(),
        &Config {
            trials,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("mismatch: {m:?}\n{}", after.display()));
    assert!(s.compared > 0, "no trial compared: {:?}", s.why);
}

/// `aggregate_nullable_lanes<f64, Sum, 2>` with direct integer `select`
/// condition (`band(ireduce.i32(mask), 1|2)`), header exit `brif` passing the
/// accumulator params to the exit block, and a shadow copy of lane 0/1 on the
/// back edge (`licm` store-promotion shape).
#[test]
fn slp_acc_sel_f64x2_nullable_sum_with_shadow_and_exit_brif() {
    knob();
    let src = "function %f(i64, i64, i64) -> f64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 31
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const 0.0
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i64 8
        v19 = iconst.i64 16
        v20 = iconst.i64 2
        jump block1(v0, v2, v15, v15, v15)

    block1(v30: i64, v31: i64, v32: f64, v33: f64, v34: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33, v34), block2

    block2:
        v40 = load.f64 notrap v30
        v41 = ireduce.i32 v31
        v42 = band v41, v16
        v43 = fadd v32, v40
        v44 = select v42, v43, v32
        v45 = iadd v30, v18
        v46 = load.f64 notrap v45
        v47 = band v41, v17
        v48 = fadd v33, v46
        v49 = select v47, v48, v33
        v50 = iadd v30, v19
        v51 = ushr v31, v20
        jump block1(v50, v51, v44, v49, v49)

    block3(v60: f64, v61: f64, v62: f64):
        v63 = fadd v60, v61
        v64 = fadd v63, v62
        return v64
    }";
    let before = parse(src);
    let mut after = before.clone();
    let k = run_slp(&mut after, false, true);
    assert!(k > 0, "expected f64x2 nullable sum to pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("load.f64x2"), "expected f64x2 load:\n{text}");
    assert!(text.contains("fadd.f64x2") || text.contains("fadd "), "expected fadd:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// `aggregate_nullable_lanes<f64, Min, 2>` with `f64::total_cmp` (`bitcast.i64`,
/// `sshr 63`, `ushr 1`, `bxor`, `icmp slt`) combined with narrowed validity
/// bitmap tests (`icmp ne (band (ireduce.i32 mask), 1|2), 0`).
#[test]
fn slp_acc_sel_f64x2_nullable_min_total_cmp() {
    knob();
    let src = "function %f(i64, i64, i64) -> f64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 31
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const +Inf
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i32 0
        v19 = iconst.i64 63
        v20 = iconst.i64 1
        v21 = iconst.i64 8
        v22 = iconst.i64 16
        v23 = iconst.i64 2
        jump block1(v0, v2, v15, v15)

    block1(v30: i64, v31: i64, v32: f64, v33: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.f64 notrap v30
        v41 = ireduce.i32 v31
        v42 = band v41, v16
        v43 = icmp ne v42, v18
        v44 = bitcast.i64 v40
        v45 = sshr v44, v19
        v46 = ushr v45, v20
        v47 = bxor v44, v46
        v48 = bitcast.i64 v32
        v49 = sshr v48, v19
        v50 = ushr v49, v20
        v51 = bxor v48, v50
        v52 = icmp slt v47, v51
        v53 = band v43, v52
        v54 = select v53, v40, v32
        v60 = iadd v30, v21
        v61 = load.f64 notrap v60
        v62 = band v41, v17
        v63 = icmp ne v62, v18
        v64 = bitcast.i64 v61
        v65 = sshr v64, v19
        v66 = ushr v65, v20
        v67 = bxor v64, v66
        v68 = bitcast.i64 v33
        v69 = sshr v68, v19
        v70 = ushr v69, v20
        v71 = bxor v68, v70
        v72 = icmp slt v67, v71
        v73 = band v63, v72
        v74 = select v73, v61, v33
        v80 = iadd v30, v22
        v81 = ushr v31, v23
        jump block1(v80, v81, v54, v74)

    block3(v90: f64, v91: f64):
        v92 = fadd v90, v91
        return v92
    }";
    let before = parse(src);
    let mut after = before.clone();
    let k = run_slp(&mut after, false, true);
    assert!(k > 0, "expected f64x2 nullable min to pack:\n{after}");
    let text = format!("{after}");
    assert_eq!(
        text.matches("load.f64x2").count(),
        1,
        "DAG memo must emit load.f64x2 once:\n{text}"
    );
    assert!(text.contains("bitcast.i64x2"), "expected i64x2 bitcast:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// `aggregate_nullable_lanes<f64, Max, 2>` with `icmp sgt` and `valid` on the
/// RHS of `band`.
#[test]
fn slp_acc_sel_f64x2_nullable_max_total_cmp() {
    knob();
    let src = "function %f(i64, i64, i64) -> f64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 31
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const -Inf
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i32 0
        v19 = iconst.i64 63
        v20 = iconst.i64 1
        v21 = iconst.i64 8
        v22 = iconst.i64 16
        v23 = iconst.i64 2
        jump block1(v0, v2, v15, v15)

    block1(v30: i64, v31: i64, v32: f64, v33: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.f64 notrap v30
        v41 = ireduce.i32 v31
        v42 = band v41, v16
        v43 = icmp ne v42, v18
        v44 = bitcast.i64 v40
        v45 = sshr v44, v19
        v46 = ushr v45, v20
        v47 = bxor v44, v46
        v48 = bitcast.i64 v32
        v49 = sshr v48, v19
        v50 = ushr v49, v20
        v51 = bxor v48, v50
        v52 = icmp sgt v47, v51
        v53 = band v52, v43
        v54 = select v53, v40, v32
        v60 = iadd v30, v21
        v61 = load.f64 notrap v60
        v62 = band v41, v17
        v63 = icmp ne v62, v18
        v64 = bitcast.i64 v61
        v65 = sshr v64, v19
        v66 = ushr v65, v20
        v67 = bxor v64, v66
        v68 = bitcast.i64 v33
        v69 = sshr v68, v19
        v70 = ushr v69, v20
        v71 = bxor v68, v70
        v72 = icmp sgt v67, v71
        v73 = band v72, v63
        v74 = select v73, v61, v33
        v80 = iadd v30, v22
        v81 = ushr v31, v23
        jump block1(v80, v81, v54, v74)

    block3(v90: f64, v91: f64):
        v92 = fadd v90, v91
        return v92
    }";
    let before = parse(src);
    let mut after = before.clone();
    let k = run_slp(&mut after, false, true);
    assert!(k > 0, "expected f64x2 nullable max to pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("icmp sgt"), "expected vector icmp sgt:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// 4-lane `f32x4` nullable Sum accumulator.
#[test]
fn slp_acc_sel_f32x4_nullable_sum() {
    knob();
    let src = "function %f(i64, i64, i64) -> f32 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 15
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f32const 0.0
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i32 4
        v19 = iconst.i32 8
        v20 = iconst.i64 16
        v21 = iconst.i64 4
        jump block1(v0, v2, v15, v15, v15, v15)

    block1(v30: i64, v31: i64, v32: f32, v33: f32, v34: f32, v35: f32):
        v36 = icmp eq v30, v14
        brif v36, block3(v32, v33, v34, v35), block2

    block2:
        v40 = ireduce.i32 v31
        v41 = load.f32 notrap v30+0
        v42 = band v40, v16
        v43 = fadd v32, v41
        v44 = select v42, v43, v32
        v45 = load.f32 notrap v30+4
        v46 = band v40, v17
        v47 = fadd v33, v45
        v48 = select v46, v47, v33
        v49 = load.f32 notrap v30+8
        v50 = band v40, v18
        v51 = fadd v34, v49
        v52 = select v50, v51, v34
        v53 = load.f32 notrap v30+12
        v54 = band v40, v19
        v55 = fadd v35, v53
        v56 = select v54, v55, v35
        v57 = iadd v30, v20
        v58 = ushr v31, v21
        jump block1(v57, v58, v44, v48, v52, v56)

    block3(v60: f32, v61: f32, v62: f32, v63: f32):
        v64 = fadd v60, v61
        v65 = fadd v62, v63
        v66 = fadd v64, v65
        return v66
    }";
    let before = parse(src);
    let mut after = before.clone();
    let k = run_slp(&mut after, true, false);
    assert!(k > 0, "expected f32x4 nullable sum to pack even without cmp64:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("load.f32x4"), "expected f32x4 load:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// 2-lane `i64x2` conditional Sum accumulator + `cmp64 = false` SSE2 guard.
#[test]
fn slp_acc_sel_i64x2_and_sse2_cmp64_guard() {
    knob();
    let src = "function %f(i64, i64, i64) -> i64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 31
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = iconst.i64 0
        v16 = iconst.i64 1
        v17 = iconst.i64 2
        v18 = iconst.i64 16
        jump block1(v0, v2, v15, v15)

    block1(v30: i64, v31: i64, v32: i64, v33: i64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.i64 notrap v30+0
        v41 = band v31, v16
        v42 = iadd v32, v40
        v43 = select v41, v42, v32
        v44 = load.i64 notrap v30+8
        v45 = band v31, v17
        v46 = iadd v33, v44
        v47 = select v45, v46, v33
        v48 = iadd v30, v18
        v49 = ushr v31, v17
        jump block1(v48, v49, v43, v47)

    block3(v60: i64, v61: i64):
        v62 = iadd v60, v61
        return v62
    }";
    let before = parse(src);
    // Baseline SSE2 (`cmp64 = false`): with `PLIRON_SLP_ACC_SEL_CMP64=0`, must
    // skip 64-bit vector `icmp`; with default-on (`!= "0"`), packs cleanly.
    let mut sse2 = before.clone();
    if std::env::var("PLIRON_SLP_ACC_SEL_CMP64").as_deref() == Ok("0") {
        assert_eq!(
            run_slp(&mut sse2, true, false),
            0,
            "must not emit i64x2 icmp when cmp64=false and PLIRON_SLP_ACC_SEL_CMP64=0"
        );
    } else {
        assert!(
            run_slp(&mut sse2, true, false) > 0,
            "expected i64x2 pack on SSE2 with PLIRON_SLP_ACC_SEL_CMP64 default-on:\n{sse2}"
        );
        same(&before, &sse2, 256);
    }
    // AArch64 / SSE4.2+ (`cmp64 = true`): must pack cleanly.
    let mut after = before.clone();
    assert!(run_slp(&mut after, false, true) > 0, "expected i64x2 pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("load.i64x2"), "expected i64x2 load:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// Non-nullable `f64x2` `fcmp lt` select accumulator.
#[test]
fn slp_acc_sel_f64x2_fcmp_min() {
    knob();
    let src = "function %f(i64, i64) -> f64 {
    block0(v0: i64, v1: i64):
        v10 = iconst.i64 31
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const +Inf
        v16 = iconst.i64 16
        jump block1(v0, v15, v15)

    block1(v30: i64, v32: f64, v33: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.f64 notrap v30+0
        v41 = fcmp lt v40, v32
        v42 = select v41, v40, v32
        v43 = load.f64 notrap v30+8
        v44 = fcmp lt v43, v33
        v45 = select v44, v43, v33
        v46 = iadd v30, v16
        jump block1(v46, v42, v45)

    block3(v60: f64, v61: f64):
        v62 = fadd v60, v61
        return v62
    }";
    let before = parse(src);
    let mut after = before.clone();
    assert!(run_slp(&mut after, false, true) > 0, "expected fcmp select pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("fcmp lt"), "expected vector fcmp:\n{text}");
    assert!(text.contains("bitselect"), "expected vector bitselect:\n{text}");
    same(&before, &after, 256);
}

/// Negative soundness test: an intermediate `p`-dependent value (`fadd(p_0, x)`)
/// escapes to a store outside the select tree. Must refuse cleanly instead of
/// dropping `p_0` and leaving a dangling use.
#[test]
fn slp_acc_sel_rejects_escaping_intermediate_p_use() {
    knob();
    let src = "function %f(i64, i64, i64, i64) -> f64 {
    block0(v0: i64, v1: i64, v2: i64, v3: i64):
        v10 = iconst.i64 15
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const 0.0
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i64 16
        v19 = iconst.i64 2
        jump block1(v0, v2, v15, v15)

    block1(v30: i64, v31: i64, v32: f64, v33: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.f64 notrap v30+0
        v41 = ireduce.i32 v31
        v42 = band v41, v16
        v43 = fadd v32, v40
        store notrap v43, v3+0
        v44 = select v42, v43, v32
        v45 = load.f64 notrap v30+8
        v46 = band v41, v17
        v47 = fadd v33, v45
        v48 = select v46, v47, v33
        v49 = iadd v30, v18
        v50 = ushr v31, v19
        jump block1(v49, v50, v44, v48)

    block3(v60: f64, v61: f64):
        v62 = fadd v60, v61
        return v62
    }";
    let before = parse(src);
    let mut after = before.clone();
    assert_eq!(run_slp(&mut after, false, true), 0);
    same(&before, &after, 64);
}

/// Negative soundness test: cross-lane dependency (lane 1 reads lane 0's `p_0`
/// via `select(c, fadd(p_0, x), p_0)`). Must refuse cleanly instead of capturing
/// `p_0` in `Pack::Splat(p_0)`.
#[test]
fn slp_acc_sel_rejects_cross_lane_param_capture() {
    knob();
    let src = "function %f(i64, i64, i64) -> f64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i64 15
        v11 = band v1, v10
        v12 = iconst.i64 4
        v13 = ishl v11, v12
        v14 = iadd v0, v13
        v15 = f64const 0.0
        v16 = iconst.i32 1
        v17 = iconst.i32 2
        v18 = iconst.i64 16
        v19 = iconst.i64 2
        jump block1(v0, v2, v15, v15)

    block1(v30: i64, v31: i64, v32: f64, v33: f64):
        v35 = icmp eq v30, v14
        brif v35, block3(v32, v33), block2

    block2:
        v40 = load.f64 notrap v30+0
        v41 = ireduce.i32 v31
        v42 = band v41, v16
        v43 = fadd v32, v40
        v44 = select v42, v43, v32
        v45 = load.f64 notrap v30+8
        v46 = band v41, v17
        v47 = fadd v32, v45
        v48 = select v46, v47, v33
        v49 = iadd v30, v18
        v50 = ushr v31, v19
        jump block1(v49, v50, v44, v48)

    block3(v60: f64, v61: f64):
        v62 = fadd v60, v61
        return v62
    }";
    let before = parse(src);
    let mut after = before.clone();
    assert_eq!(run_slp(&mut after, false, true), 0);
    same(&before, &after, 64);
}
