//! Unit tests for `vrp::backtrack_bound_fixes` (`PLIRON_VRP_BACKTRACK=1`).

use pliron_clif_opt::pipeline::Analysis;
use pliron_clif_opt::vrp;

const BACKTRACK_CLIF: &str = r#"
function u0:0(i64, i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v10 = iconst.i64 13
    v11 = icmp uge v0, v10
    brif v11, block1, block9
block1:
    v12 = iconst.i64 -12
    v13 = iadd v0, v12
    v14 = icmp ule v1, v13
    brif v14, block2, block9
block2:
    v15 = iconst.i64 4
    v16 = iadd v2, v15
    v17 = icmp ugt v2, v16
    brif v17, block9, block3
block3:
    v18 = icmp ule v16, v0
    brif v18, block4, block9
block4:
    v19 = iconst.i64 -1
    v20 = iadd v1, v19
    v21 = iadd v2, v19
    v22 = iconst.i64 0
    jump block5(v22)
block5(v30: i64):
    v31 = icmp ne v30, v2
    brif v31, block6, block9
block6:
    v32 = isub v1, v30
    v33 = icmp ult v3, v32
    brif v33, block7, block9
block7:
    v34 = isub v20, v30
    v35 = icmp ult v34, v0
    brif v35, block8, block9
block8:
    v36 = isub v21, v30
    v37 = icmp ult v36, v0
    brif v37, block10, block9
block10:
    v38 = iconst.i64 1
    v39 = iadd v30, v38
    jump block5(v39)
block9:
    return v0
}
"#;

#[test]
fn backtrack_eliminates_both_bounds_checks() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "backtrack_child", "--nocapture"])
        .env("PLIRON_VRP_BACKTRACK", "1")
        .env("PLIRON_SUB_BOUND_FOLD", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore]
fn backtrack_child() {
    let mut func = cranelift_reader::parse_functions(BACKTRACK_CLIF)
        .unwrap()
        .remove(0);
    let mut an = Analysis::default();
    let k = vrp::run(&mut func, &mut an);
    let disp = func.display().to_string();
    assert!(k >= 2, "expected both bounds checks folded, got k={k}:\n{disp}");
    assert!(
        !disp.contains("icmp ult v34, v0") && !disp.contains("icmp ult v36, v0"),
        "expected both ult checks replaced with iconst 1:\n{disp}"
    );
}

#[test]
fn backtrack_off_by_default_keeps_checks() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "backtrack_off_child", "--nocapture"])
        .env("PLIRON_VRP_BACKTRACK", "0")
        .env("PLIRON_SUB_BOUND_FOLD", "0")
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
#[ignore]
fn backtrack_off_child() {
    let mut func = cranelift_reader::parse_functions(BACKTRACK_CLIF)
        .unwrap()
        .remove(0);
    let mut an = Analysis::default();
    let k = vrp::run(&mut func, &mut an);
    let disp = func.display().to_string();
    assert_eq!(k, 0, "expected no folds when disabled:\n{disp}");
}
