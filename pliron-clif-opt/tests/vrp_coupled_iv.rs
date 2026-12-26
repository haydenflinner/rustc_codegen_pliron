//! Regression tests for `PLIRON_VRP_COUPLED_IV`: coupled countdown/ascending
//! induction-variable bounds (`rem` init `K`, backedge `rem - 1`, `rem != 0`
//! guard dominating latch -> sibling `idx` init `c0`, step `+s`, and 1-step
//! delayed copies, e.g. Rust `(16..80).step_by(2)`).

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings;
use cranelift_codegen::verifier::verify_function;
use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vrp;

const STEP_BY_CLIF: &str = "function %step_by() -> i64 {
block0:
    v0 = iconst.i64 16
    v1 = iconst.i64 31
    v2 = iconst.i64 18
    jump block1(v0, v1, v2)
block1(v10: i64, v11: i64, v12: i64):
    v13 = iconst.i64 1
    v14 = ushr v10, v13
    v15 = iconst.i64 40
    v16 = icmp ult v14, v15
    brif v16, block2, block5
block2:
    v17 = iconst.i64 0
    v18 = icmp ne v11, v17
    brif v18, block3, block6
block3:
    v19 = iconst.i64 81
    v20 = icmp uge v12, v19
    brif v20, block5, block4
block4:
    v21 = iconst.i64 80
    v22 = isub v21, v12
    v23 = iconst.i64 2
    v24 = icmp uge v22, v23
    v25 = isub v11, v13
    v26 = iadd v12, v23
    brif v24, block1(v12, v25, v26), block6
block5:
    trap user1
block6:
    return v10
}";

// Unsoundness guard: no `rem != 0` guard dominates the latch, so `rem` wraps
// past 0 and `idx` is unbounded! VRP must NOT fold `icmp uge v12, 81`.
const UNGUARDED_CLIF: &str = "function %unguarded(i8) -> i64 {
block0(v99: i8):
    v1 = iconst.i64 31
    v2 = iconst.i64 18
    jump block1(v1, v2)
block1(v11: i64, v12: i64):
    v19 = iconst.i64 81
    v20 = icmp uge v12, v19
    brif v20, block3, block2
block2:
    v13 = iconst.i64 1
    v23 = iconst.i64 2
    v25 = isub v11, v13
    v26 = iadd v12, v23
    brif v99, block1(v25, v26), block4
block3:
    trap user1
block4:
    return v12
}";

#[test]
fn vrp_coupled_iv_folds_step_by_checks_and_rejects_unguarded() {
    if std::env::var_os("COUPLED_IV_CHILD").is_some() {
        let want = std::env::var("PLIRON_VRP_COUPLED_IV").unwrap() == "1";
        let flags = settings::Flags::new(settings::builder());
        let facts = pliron_clif_opt::vfacts::VFacts::default();

        let mut func: Function = cranelift_reader::parse_functions(STEP_BY_CLIF)
            .expect("parse")
            .remove(0);
        let mut an = Analysis::default();
        let k = vrp::run_with_opts(&mut func, &mut an, &facts, true);
        verify_function(&func, &flags).expect("verify");
        if want {
            assert!(
                k >= 6,
                "expected all 3 checks + 3 brifs folded when PLIRON_VRP_COUPLED_IV=1, got k={k}"
            );
        } else {
            assert_eq!(k, 0, "expected 0 folds when PLIRON_VRP_COUPLED_IV=0, got k={k}");
        }

        // Unguarded countdown must never fold even when enabled!
        let mut unguarded: Function = cranelift_reader::parse_functions(UNGUARDED_CLIF)
            .expect("parse")
            .remove(0);
        let mut an2 = Analysis::default();
        let ku = vrp::run_with_opts(&mut unguarded, &mut an2, &facts, true);
        verify_function(&unguarded, &flags).expect("verify");
        assert_eq!(ku, 0, "unguarded countdown must never fold bounds check");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for val in ["0", "1"] {
        let st = std::process::Command::new(&exe)
            .args([
                "--exact",
                "vrp_coupled_iv_folds_step_by_checks_and_rejects_unguarded",
                "--nocapture",
            ])
            .env("COUPLED_IV_CHILD", "1")
            .env("PLIRON_VRP_COUPLED_IV", val)
            .status()
            .unwrap();
        assert!(st.success(), "child failed for PLIRON_VRP_COUPLED_IV={val}");
    }
}
