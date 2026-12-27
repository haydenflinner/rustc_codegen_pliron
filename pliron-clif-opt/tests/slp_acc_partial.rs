//! `PLIRON_SLP_ACC_PARTIAL=1`: partial-width `i16x8` SLP packing for
//! loop-carried Paeth-style byte filter loops (`png::filter::unfilter`
//! 2/3/4/6/8-bpp), including coupled `(a, c)` params, strength-reduced
//! `c * 3` shadow params, `uload8.i32 -> ireduce.i16` leaves, `unarrow` +
//! `paddb` + `uwiden_low`, and adjacent 2/4/8-byte loads/stores.
//!
//! Run with `PLIRON_SLP_ACC_PARTIAL=0` to verify the positive tests fail
//! without the rule.

use cranelift_codegen::ir::{Function, Value};
use cranelift_codegen::settings;
use cranelift_codegen::verify_function;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::slp::run_with;
use rustc_hash::FxHashSet;

fn knob() {
    if std::env::var_os("PLIRON_SLP_ACC").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC", "1") };
    }
    if std::env::var_os("PLIRON_SLP_ACC_PARTIAL").is_none() {
        unsafe { std::env::set_var("PLIRON_SLP_ACC_PARTIAL", "1") };
    }
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().remove(0)
}

fn run_slp(func: &mut Function, na: &FxHashSet<Value>, x64: bool) -> usize {
    let mut an = Analysis::default();
    let k = run_with(func, &mut an, na, true, x64, !x64);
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

fn paeth_3bpp_src(a1_init: i64, shadow_init: i64) -> String {
    format!(
        "function %f(i64, i64, i64) -> i64 {{
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i16 0
        v11 = iconst.i16 {a1_init}
        v12 = iconst.i16 {shadow_init}
        v13 = iconst.i64 0
        v14 = iconst.i64 3
        v15 = iconst.i64 1
        v16 = iconst.i16 3
        v17 = icmp.i64 ult v13, v2
        brif v17, block1(v13, v10, v10, v13, v12, v10, v10, v11, v10), block2

    block1(v30: i64, v31: i16, v32: i16, v33: i64, v34: i16, v35: i16, v36: i16, v37: i16, v38: i16):
        v40 = imul v35, v16
        v41 = imul v36, v16
        v42 = iadd.i64 v0, v33
        v43 = iadd.i64 v1, v33
        ; channel 0
        v50 = load.i8 notrap v42
        v51 = uload8.i32 notrap v43
        v52 = ireduce.i16 v51
        v53 = iadd v38, v52
        v54 = isub v41, v53
        v55 = smin v38, v52
        v56 = icmp sle v54, v55
        v57 = smax v38, v52
        v58 = icmp sge v54, v57
        v59 = select v58, v55, v36
        v60 = select v56, v57, v59
        v61 = ireduce.i8 v60
        v62 = iadd v50, v61
        store notrap v62, v42
        ; channel 1
        v70 = load.i8 notrap v42+1
        v71 = uload8.i32 notrap v43+1
        v72 = ireduce.i16 v71
        v73 = iadd v37, v72
        v74 = isub v40, v73
        v75 = smin v37, v72
        v76 = icmp sle v74, v75
        v77 = smax v37, v72
        v78 = icmp sge v74, v77
        v79 = select v78, v75, v35
        v80 = select v76, v77, v79
        v81 = ireduce.i8 v80
        v82 = iadd v70, v81
        store notrap v82, v42+1
        ; channel 2 (uses shadow param v34 = c2 * 3)
        v90 = load.i8 notrap v42+2
        v91 = uload8.i32 notrap v43+2
        v92 = ireduce.i16 v91
        v93 = iadd v31, v92
        v94 = isub v34, v93
        v95 = smin v31, v92
        v96 = icmp sle v94, v95
        v97 = smax v31, v92
        v98 = icmp sge v94, v97
        v99 = select v98, v95, v32
        v100 = select v96, v97, v99
        v101 = ireduce.i8 v100
        v102 = iadd v90, v101
        store notrap v102, v42+2
        ; next-iteration state (duplicate reloads of prev)
        v110 = uextend.i16 v62
        v111 = uextend.i16 v82
        v112 = uextend.i16 v102
        v113 = uload8.i32 notrap v43
        v114 = uload8.i32 notrap v43+1
        v115 = uload8.i32 notrap v43+2
        v116 = ireduce.i16 v113
        v117 = ireduce.i16 v114
        v118 = ireduce.i16 v115
        v119 = iadd v33, v14
        v120 = imul v118, v16
        v121 = iadd v30, v15
        v122 = icmp ult v121, v2
        brif v122, block1(v121, v112, v118, v119, v120, v117, v116, v111, v110), block2

    block2:
        return v13
    }}"
    )
}

#[test]
fn slp_acc_partial_paeth_3bpp_noalias() {
    knob();
    let before = parse(&paeth_3bpp_src(0, 0));
    let mut after = before.clone();
    // Mark `v0` (curr) and `v1` (prev) as noalias pointer parameters.
    let entry = after.layout.entry_block().unwrap();
    let params = after.dfg.block_params(entry);
    let mut na = FxHashSet::default();
    na.insert(params[0]);
    na.insert(params[1]);
    let k = run_slp(&mut after, &na, true);
    assert!(k > 0, "expected 3-bpp paeth bytes 1..3 to pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("i16x8"), "expected i16x8 vector type:\n{text}");
    assert!(text.contains("unarrow"), "expected unarrow (packuswb):\n{text}");
    assert!(text.contains("uwiden_low"), "expected uwiden_low (punpcklbw):\n{text}");
    assert!(text.contains("load.i16"), "expected merged 2-byte load.i16:\n{text}");
    assert!(text.contains("store.i16") || text.contains("store notrap v"), "expected merged store:\n{text}");
    // With `noalias`, `prev` is loaded once (`load.i16` count == 2: curr + prev),
    // NOT reloaded after stores (count would be 3).
    let n_load16 = text.matches("load.i16").count();
    assert_eq!(n_load16, 2, "expected curr+prev load.i16 (no reload):\n{text}");
    // Shadow param `v34` and scalar ch1/ch2 params dropped:
    // header had 9 params -> dropped 5 (a1, a2, c1, c2, s2), added 2 (a_v, c_v) => 6 params.
    let hdr = text.lines().find(|l| l.trim_start().starts_with("block1(")).unwrap();
    assert_eq!(hdr.split(',').count(), 6, "expected 6 header params after dropping shadow: {hdr}");
    same(&before, &after, 64);
}

#[test]
fn slp_acc_partial_paeth_3bpp_aliased_reloads() {
    knob();
    let before = parse(&paeth_3bpp_src(0, 0));
    let mut after = before.clone();
    // Without `noalias`, `prev` must be reloaded after the stores.
    let na = FxHashSet::default();
    let k = run_slp(&mut after, &na, true);
    assert!(k > 0, "expected aliased 3-bpp paeth to still pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("i16x8"), "expected i16x8:\n{text}");
    assert!(text.matches("load.i16").count() >= 3, "expected reload load.i16 without noalias:\n{text}");
    same(&before, &after, 64);
}

#[test]
fn slp_acc_partial_paeth_4bpp_packs_i32() {
    knob();
    let src = "function %f(i64, i64, i64) -> i64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i16 0
        v13 = iconst.i64 0
        v14 = iconst.i64 4
        v15 = iconst.i64 1
        v16 = iconst.i16 3
        v17 = icmp.i64 ult v13, v2
        brif v17, block1(v13, v13, v10, v10, v10, v10, v10, v10, v10, v10), block2

    block1(v30: i64, v33: i64, v34: i16, v35: i16, v36: i16, v37: i16, v38: i16, v39: i16, v40: i16, v41: i16):
        v42 = iadd.i64 v0, v33
        v43 = iadd.i64 v1, v33

        v50 = imul v38, v16
        v51 = load.i8 notrap v42
        v52 = uload8.i32 notrap v43
        v53 = ireduce.i16 v52
        v54 = iadd v34, v53
        v55 = isub v50, v54
        v56 = smin v34, v53
        v57 = smax v34, v53
        v58 = icmp sge v55, v57
        v59 = icmp sle v55, v56
        v60 = select v58, v56, v38
        v61 = select v59, v57, v60
        v62 = ireduce.i8 v61
        v63 = iadd v51, v62
        store notrap v63, v42

        v70 = imul v39, v16
        v71 = load.i8 notrap v42+1
        v72 = uload8.i32 notrap v43+1
        v73 = ireduce.i16 v72
        v74 = iadd v35, v73
        v75 = isub v70, v74
        v76 = smin v35, v73
        v77 = smax v35, v73
        v78 = icmp sge v75, v77
        v79 = icmp sle v75, v76
        v80 = select v78, v76, v39
        v81 = select v79, v77, v80
        v82 = ireduce.i8 v81
        v83 = iadd v71, v82
        store notrap v83, v42+1

        v90 = imul v40, v16
        v91 = load.i8 notrap v42+2
        v92 = uload8.i32 notrap v43+2
        v93 = ireduce.i16 v92
        v94 = iadd v36, v93
        v95 = isub v90, v94
        v96 = smin v36, v93
        v97 = smax v36, v93
        v98 = icmp sge v95, v97
        v99 = icmp sle v95, v96
        v100 = select v98, v96, v40
        v101 = select v99, v97, v100
        v102 = ireduce.i8 v101
        v103 = iadd v91, v102
        store notrap v103, v42+2

        v110 = imul v41, v16
        v111 = load.i8 notrap v42+3
        v112 = uload8.i32 notrap v43+3
        v113 = ireduce.i16 v112
        v114 = iadd v37, v113
        v115 = isub v110, v114
        v116 = smin v37, v113
        v117 = smax v37, v113
        v118 = icmp sge v115, v117
        v119 = icmp sle v115, v116
        v120 = select v118, v116, v41
        v121 = select v119, v117, v120
        v122 = ireduce.i8 v121
        v123 = iadd v111, v122
        store notrap v123, v42+3

        v130 = uextend.i16 v63
        v131 = uextend.i16 v83
        v132 = uextend.i16 v103
        v133 = uextend.i16 v123
        v134 = iadd v33, v14
        v135 = iadd v30, v15
        v136 = icmp ult v135, v2
        brif v136, block1(v135, v134, v130, v131, v132, v133, v53, v73, v93, v113), block2

    block2:
        return v13
    }";
    let before = parse(src);
    let mut after = before.clone();
    let na = FxHashSet::default();
    let k = run_slp(&mut after, &na, true);
    assert!(k > 0, "expected 4-bpp paeth to pack:\n{after}");
    let text = format!("{after}");
    assert!(text.contains("load.i32"), "expected merged load.i32:\n{text}");
    assert!(text.contains("unarrow"), "expected unarrow:\n{text}");
    same(&before, &after, 64);
}

#[test]
fn slp_acc_partial_rejects_out_of_u8_range_init() {
    knob();
    // `a1_init = 256` does not fit in `0..=255`, so `unarrow` (`packuswb`)
    // would saturate instead of wrapping/preserving. Must NOT pack!
    let mut func = parse(&paeth_3bpp_src(256, 0));
    let na = FxHashSet::default();
    let k = run_slp(&mut func, &na, true);
    assert_eq!(k, 0, "must reject init outside 0..=255:\n{func}");
}

#[test]
fn slp_acc_partial_rejects_extra_in_loop_use() {
    knob();
    let src = "function %f(i64, i64, i64) -> i64 {
    block0(v0: i64, v1: i64, v2: i64):
        v10 = iconst.i16 0
        v13 = iconst.i64 0
        v14 = iconst.i64 2
        v15 = iconst.i64 1
        v16 = iconst.i16 3
        v17 = icmp.i64 ult v13, v2
        brif v17, block1(v13, v13, v10, v10, v10, v10), block2

    block1(v30: i64, v33: i64, v34: i16, v35: i16, v36: i16, v37: i16):
        v42 = iadd.i64 v0, v33
        v43 = iadd.i64 v1, v33

        v50 = imul v36, v16
        v51 = load.i8 notrap v42
        v52 = uload8.i32 notrap v43
        v53 = ireduce.i16 v52
        v54 = iadd v34, v53
        v55 = isub v50, v54
        v56 = smin v34, v53
        v57 = smax v34, v53
        v58 = icmp sge v55, v57
        v59 = icmp sle v55, v56
        v60 = select v58, v56, v36
        v61 = select v59, v57, v60
        v62 = ireduce.i8 v61
        v63 = iadd v51, v62
        store notrap v63, v42

        ; Cross-channel dependency: channel 1 reads `v34` (a0) instead of `v35` (a1)!
        v70 = imul v37, v16
        v71 = load.i8 notrap v42+1
        v72 = uload8.i32 notrap v43+1
        v73 = ireduce.i16 v72
        v74 = iadd v34, v73
        v75 = isub v70, v74
        v76 = smin v35, v73
        v77 = smax v35, v73
        v78 = icmp sge v75, v77
        v79 = icmp sle v75, v76
        v80 = select v78, v76, v37
        v81 = select v79, v77, v80
        v82 = ireduce.i8 v81
        v83 = iadd v71, v82
        store notrap v83, v42+1

        v90 = uextend.i16 v63
        v91 = uextend.i16 v83
        v92 = iadd v33, v14
        v93 = iadd v30, v15
        v94 = icmp ult v93, v2
        brif v94, block1(v93, v92, v90, v91, v53, v73), block2

    block2:
        return v13
    }";
    let mut func = parse(src);
    let na = FxHashSet::default();
    let k = run_slp(&mut func, &na, true);
    assert_eq!(k, 0, "must reject cross-channel dependency:\n{func}");
}
