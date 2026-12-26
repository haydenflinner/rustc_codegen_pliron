//! Tests for opt-in `PLIRON_SELORD_BSWAP` and `PLIRON_ICMPK_KEEP_SHARED`.
//!
//! Run in subprocesses because `pliron_cfg` parses `PLIRON_*` once per process.

use std::process::Command;

use cranelift_reader::parse_functions;
use pliron_clif_opt::{clifpeep, edgeknown};

/// Mirrors `csv`'s `Row::visit_map` field dispatch:
/// `block0` tests `v0 == 0x656d_616e` ("name"); the false arm runs
/// `memcmpk`'s exact `bswap` + `ult/ugt` + `uext` + `iadd(-1)` + `select`
/// + `icmp eq 0`, which is mathematically impossible to be true.
const BSWAP_DUP_SRC: &str = r#"
function u0:0(i32) -> i32 {
block0(v0: i32):
    v1 = iconst.i32 0x656d616e
    v2 = icmp eq v0, v1
    brif v2, block2, block1

block1:
    v3 = bswap.i32 v0
    v4 = iconst.i32 0x6e616d65
    v5 = icmp ult v3, v4
    v6 = icmp ugt v3, v4
    v7 = uextend.i32 v6
    v8 = iconst.i32 -1
    v9 = iadd v7, v8
    v10 = select v5, v9, v7
    v11 = iconst.i32 0
    v12 = icmp eq v10, v11
    brif v12, block2, block3

block2:
    v13 = iconst.i32 1
    return v13

block3:
    v14 = iconst.i32 2
    return v14
}
"#;

/// High-bit constant equality must swap cleanly; relational `ult` must NOT.
const BSWAP_REL_SRC: &str = r#"
function u0:0(i32) -> i8 {
block0(v0: i32):
    v1 = bswap.i32 v0
    v2 = iconst.i32 0x81234567
    v3 = icmp ult v1, v2
    return v3
}
"#;

/// Multi-arm length test sharing `len = v0 - v1` across 3 compares (`2, 4, 3`),
/// plus a single-use `v0 - v1 == 0` compare that should still fold to `v0 == v1`.
const SHARED_SUB_SRC: &str = r#"
function u0:0(i64, i64) -> i32 {
block0(v0: i64, v1: i64):
    v2 = isub.i64 v0, v1
    v3 = iconst.i64 2
    v4 = icmp eq v2, v3
    brif v4, block1, block2

block2:
    v5 = iconst.i64 4
    v6 = icmp eq v2, v5
    brif v6, block1, block3

block3:
    v7 = iconst.i64 3
    v8 = icmp eq v2, v7
    brif v8, block1, block4

block1:
    v9 = iconst.i32 1
    return v9

block4:
    v10 = iconst.i32 0
    return v10
}
"#;

fn run_sub(name: &str, envs: &[(&str, &str)]) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.arg("--exact").arg(name).arg("--nocapture");
    cmd.env("PLIRON_SELORD_BSWAP_CHILD", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), s)
}

#[test]
fn child_selord_bswap_collapses_dup_check() {
    if std::env::var_os("PLIRON_SELORD_BSWAP_CHILD").is_none() {
        return;
    }
    let mut f = parse_functions(BSWAP_DUP_SRC).unwrap().remove(0);
    clifpeep::iconst128(&mut f, true, true, false);
    edgeknown::retests(&mut f);
    let txt = format!("{f}");
    if pliron_cfg::env_is("PLIRON_SELORD_BSWAP", "1") {
        assert!(!txt.contains("bswap"), "expected bswap eliminated:\n{txt}");
        assert!(!txt.contains("select"), "expected select eliminated:\n{txt}");
        assert!(txt.contains("jump block3"), "expected block1 -> jump block3:\n{txt}");
    } else {
        assert!(txt.contains("bswap"), "expected bswap kept when off:\n{txt}");
        assert!(txt.contains("select"), "expected select kept when off:\n{txt}");
    }

    let mut fr = parse_functions(BSWAP_REL_SRC).unwrap().remove(0);
    clifpeep::iconst128(&mut fr, true, true, false);
    let rtxt = format!("{fr}");
    assert!(rtxt.contains("bswap"), "relational ult must keep bswap:\n{rtxt}");
}

#[test]
fn child_icmpk_keep_shared_isub() {
    if std::env::var_os("PLIRON_SELORD_BSWAP_CHILD").is_none() {
        return;
    }
    let mut f = parse_functions(SHARED_SUB_SRC).unwrap().remove(0);
    clifpeep::iconst128(&mut f, true, true, false);
    let txt = format!("{f}");
    if pliron_cfg::env_is("PLIRON_ICMPK_KEEP_SHARED", "1") {
        assert!(txt.contains("isub"), "expected shared isub kept:\n{txt}");
        assert!(!txt.contains("iadd"), "expected no iadd(-K) fanout:\n{txt}");
    } else {
        assert!(!txt.contains("isub"), "expected icmpk to rewrite isub when off:\n{txt}");
        assert!(txt.contains("iadd"), "expected iadd(-K) fanout when off:\n{txt}");
    }
}

#[test]
fn selord_bswap_and_icmpk_gates() {
    let (ok, s) = run_sub(
        "child_selord_bswap_collapses_dup_check",
        &[("PLIRON_SELORD_BSWAP", "1")],
    );
    assert!(ok, "bswap=1 failed:\n{s}");
    let (ok, s) = run_sub(
        "child_selord_bswap_collapses_dup_check",
        &[("PLIRON_SELORD_BSWAP", "0")],
    );
    assert!(ok, "bswap=0 failed:\n{s}");
    let (ok, s) = run_sub(
        "child_icmpk_keep_shared_isub",
        &[("PLIRON_ICMPK_KEEP_SHARED", "1")],
    );
    assert!(ok, "icmpk_keep_shared=1 failed:\n{s}");
    let (ok, s) = run_sub(
        "child_icmpk_keep_shared_isub",
        &[("PLIRON_ICMPK_KEEP_SHARED", "0")],
    );
    assert!(ok, "icmpk_keep_shared=0 failed:\n{s}");
}
