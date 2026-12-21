//! Unit tests for `edgesel` comparison-implication folding (`PLIRON_EDGESEL_CMP=1`).

use pliron_clif_opt::edgesel;

const TOPOSORT_CLIF: &str = r#"
function u0:0(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = icmp ult v0, v1
    brif v2, block1, block3
block1:
    v3 = iconst.i64 100
    v4 = icmp ult v0, v3
    brif v4, block2, block3
block2:
    v5 = iconst.i64 1
    v6 = iadd v0, v5
    v7 = icmp ult v0, v1
    v8 = select v7, v6, v0
    return v8
block3:
    return v0
}
"#;

#[test]
fn edgesel_cmp_folds_dominated_select() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "edgesel_cmp_child", "--nocapture"])
        .env("PLIRON_EDGESEL_CMP", "1")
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
fn edgesel_cmp_child() {
    let mut func = cranelift_reader::parse_functions(TOPOSORT_CLIF)
        .unwrap()
        .remove(0);
    let n = edgesel::run(&mut func);
    let disp = func.display().to_string();
    assert!(n >= 1, "expected select folded, got n={n}:\n{disp}");
    assert!(!disp.contains("select "), "select should be folded:\n{disp}");
}

#[test]
fn edgesel_cmp_off_keeps_select() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "edgesel_cmp_off_child", "--nocapture"])
        .env("PLIRON_EDGESEL_CMP", "0")
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
#[ignore]
fn edgesel_cmp_off_child() {
    let mut func = cranelift_reader::parse_functions(TOPOSORT_CLIF)
        .unwrap()
        .remove(0);
    let n = edgesel::run(&mut func);
    assert_eq!(n, 0);
}
