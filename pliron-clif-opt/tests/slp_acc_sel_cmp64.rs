//! `PLIRON_SLP_ACC_SEL_CMP64=1`: allow `PLIRON_SLP_ACC_SEL` to emit 64-bit
//! vector integer compares (`icmp.i64x2`) on baseline SSE2 x86-64 (where
//! `cmp64` is false), e.g. `arrow_arith::aggregate::min/max` `f64::total_cmp`.
//! Paired with the 2-op `lower_i64x2_sshr_imm(..., 63)` rule in
//! `vendor/cranelift-codegen/src/isa/x64/lower.isle`.
//!
//! Run with `PLIRON_SLP_ACC_SEL_CMP64=0` to verify the positive test fails
//! without the rule.

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_codegen::verify_function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::slp::run_with;
use rustc_hash::FxHashSet;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

#[test]
fn slp_acc_sel_cmp64_x64_f64x2_total_cmp_packs() {
    if std::env::var_os("PLIRON_SLP_ACC").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC", "1") };
    }
    if std::env::var_os("PLIRON_SLP_ACC_SEL").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC_SEL", "1") };
    }
    if std::env::var_os("PLIRON_SLP_ACC_SEL_CMP64").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC_SEL_CMP64", "1") };
    }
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
    let mut an = Analysis::default();
    let na = FxHashSet::default();
    let k = run_with(&mut after, &mut an, &na, true, true, false);
    let flags = settings::Flags::new(settings::builder());
    verify_function(&after, &flags)
        .unwrap_or_else(|e| panic!("verify failed: {e}\n{}", after.display()));
    assert!(k > 0, "expected f64x2 total_cmp min to pack on SSE2 x64:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("load.f64x2"), "expected f64x2 load:\n{text}");
    assert!(text.contains("icmp slt"), "expected icmp.i64x2 slt:\n{text}");
    assert!(text.contains("bitselect"), "expected bitselect:\n{text}");
    let s = check(
        &before,
        &after,
        &Facts::default(),
        &Config {
            trials: 64,
            ..Config::default()
        },
    )
    .unwrap_or_else(|m| panic!("mismatch: {m:?}\n{}", after.display()));
    assert!(s.compared > 0, "no trial compared: {:?}", s.why);
}
