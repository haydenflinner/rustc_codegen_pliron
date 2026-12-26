//! Regression tests for `PLIRON_CMPPARAM_RECONST=1`:
//! reconstructs `icmp cc, lhs, p_m (+ off)` directly before `brif` uses when
//! an `i8` block parameter receives `icmp cc, lhs, arg_m + off` on every
//! incoming edge (the `csv_core::writer::{delimiter, terminator}` shape).

use std::process::Command;

const DELIM_SRC: &str = r#"
function %delim(i64, i64, i64) -> i8 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i8 notrap v0+265
    v4 = iconst.i64 0
    v5 = icmp eq v2, v4
    brif v3, block1, block2(v4, v5)
block1:
    v6 = iconst.i64 1
    v7 = icmp eq v2, v6
    jump block2(v6, v7)
block2(v8: i64, v9: i8):
    brif v9, block3, block4
block3:
    v10 = iconst.i8 1
    return v10
block4:
    v11 = iconst.i8 0
    return v11
}
"#;

const TERM_SRC: &str = r#"
function %term(i64, i64) -> i8 system_v {
block0(v0: i64, v1: i64):
    v2 = load.i8 notrap v0+265
    v3 = iconst.i64 0
    v4 = iconst.i64 2
    v5 = icmp ult v1, v4
    v6 = icmp eq v1, v3
    brif v2, block1, block2(v3, v5, v6)
block1:
    v7 = iconst.i64 1
    v8 = iadd v3, v7
    v9 = iconst.i64 3
    v10 = icmp ult v1, v9
    v11 = icmp eq v1, v7
    jump block2(v8, v10, v11)
block2(v12: i64, v13: i8, v14: i8):
    v15 = load.i8 notrap v0+272
    brif v15, block3, block4
block3:
    brif v14, block5, block6
block4:
    brif v13, block5, block6
block5:
    v16 = iconst.i8 1
    return v16
block6:
    v17 = iconst.i8 0
    return v17
}
"#;

const BAD_OFF_SRC: &str = r#"
function %bad_off(i64, i64) -> i8 system_v {
block0(v0: i64, v1: i64):
    v2 = load.i8 notrap v0+265
    v3 = iconst.i64 0
    v4 = iconst.i64 2
    v5 = icmp ult v1, v4
    brif v2, block1, block2(v3, v5)
block1:
    v6 = iconst.i64 1
    v7 = iconst.i64 4
    v8 = icmp ult v1, v7
    jump block2(v6, v8)
block2(v9: i64, v10: i8):
    brif v10, block3, block4
block3:
    v11 = iconst.i8 1
    return v11
block4:
    v12 = iconst.i8 0
    return v12
}
"#;

#[test]
fn cmpparam_reconst_delimiter_terminator_and_guard() {
    let mut f1 = cranelift_reader::parse_functions(DELIM_SRC).unwrap().remove(0);
    let k1 = pliron_clif_opt::edgeknown::reconst_cmp_params(&mut f1);
    let s1 = f1.display().to_string();
    assert_eq!(k1, 1, "expected delimiter reconst:\n{s1}");
    assert!(s1.contains("block2(v8: i64):"), "expected i8 param dropped:\n{s1}");

    let mut f2 = cranelift_reader::parse_functions(TERM_SRC).unwrap().remove(0);
    let k2 = pliron_clif_opt::edgeknown::reconst_cmp_params(&mut f2);
    let s2 = f2.display().to_string();
    assert_eq!(k2, 2, "expected terminator reconst:\n{s2}");
    assert!(s2.contains("block2(v12: i64):"), "expected both i8 params dropped:\n{s2}");

    let mut f3 = cranelift_reader::parse_functions(BAD_OFF_SRC).unwrap().remove(0);
    let k3 = pliron_clif_opt::edgeknown::reconst_cmp_params(&mut f3);
    assert_eq!(k3, 0, "mismatched offsets must not rewrite");
}

#[test]
fn cmpparam_reconst_knob_gate() {
    if std::env::var("CMPRECONST_GATE_INNER").is_ok() {
        let on = std::env::var("PLIRON_CMPPARAM_RECONST").as_deref() == Ok("1");
        assert_eq!(pliron_cfg::env_is("PLIRON_CMPPARAM_RECONST", "1"), on);
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for v in ["0", "1"] {
        let st = Command::new(&exe)
            .args(["--exact", "cmpparam_reconst_knob_gate", "--nocapture"])
            .env("CMPRECONST_GATE_INNER", "1")
            .env("PLIRON_CMPPARAM_RECONST", v)
            .status()
            .unwrap();
        assert!(st.success(), "child failed for PLIRON_CMPPARAM_RECONST={v}");
    }
}
