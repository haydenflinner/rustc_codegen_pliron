//! x64 redundant zeroing elision (`PLIRON_X64_ZERO_REUSE`, opt-in `=1`).
//!
//! Runs in subprocesses because `vcode.rs` caches `PLIRON_X64_ZERO_REUSE`
//! in a process-global `OnceLock`.

#![cfg(target_arch = "x86_64")]

use std::process::Command;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::settings::{self, Configurable};

/// 20 loop-carried zero-initialized `i64` block params exceed the 15
/// allocatable x86-64 GPRs, forcing `regalloc2` to spill and rematerialize
/// `gpr_zero` into the same scratch GPR multiple times in `block0`.
const MULTI_ZERO_CLIF: &str = r#"
function u0:0(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    jump block1(v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1, v1)

block1(
    v10: i64, v11: i64, v12: i64, v13: i64, v14: i64,
    v15: i64, v16: i64, v17: i64, v18: i64, v19: i64,
    v20: i64, v21: i64, v22: i64, v23: i64, v24: i64,
    v25: i64, v26: i64, v27: i64, v28: i64, v29: i64
):
    v40 = load.i64 notrap v0+0
    v41 = load.i64 notrap v0+8
    v42 = icmp eq v40, v41
    brif v42, block2, block3

block2:
    v50 = load.i64 notrap v0+16
    v51 = load.i64 notrap v0+24
    v52 = load.i64 notrap v0+32
    v53 = load.i64 notrap v0+40
    v54 = load.i64 notrap v0+48
    v55 = load.i64 notrap v0+56
    v56 = load.i64 notrap v0+64
    v57 = load.i64 notrap v0+72
    v58 = load.i64 notrap v0+80
    v59 = load.i64 notrap v0+88
    v60 = load.i64 notrap v0+96
    v61 = load.i64 notrap v0+104
    v62 = load.i64 notrap v0+112
    v63 = load.i64 notrap v0+120
    v64 = load.i64 notrap v0+128
    v65 = load.i64 notrap v0+136
    v66 = load.i64 notrap v0+144
    v67 = load.i64 notrap v0+152
    v68 = load.i64 notrap v0+160
    v69 = load.i64 notrap v0+168
    jump block1(v50, v51, v52, v53, v54, v55, v56, v57, v58, v59, v60, v61, v62, v63, v64, v65, v66, v67, v68, v69)

block3:
    v70 = iadd v10, v11
    v71 = iadd v12, v13
    v72 = iadd v14, v15
    v73 = iadd v16, v17
    v74 = iadd v18, v19
    v75 = iadd v20, v21
    v76 = iadd v22, v23
    v77 = iadd v24, v25
    v78 = iadd v26, v27
    v79 = iadd v28, v29
    v80 = iadd v70, v71
    v81 = iadd v72, v73
    v82 = iadd v74, v75
    v83 = iadd v76, v77
    v84 = iadd v78, v79
    v85 = iadd v80, v81
    v86 = iadd v82, v83
    v87 = iadd v84, v85
    v88 = iadd v86, v87
    return v88
}
"#;

fn compile_len_and_disasm(clif: &str) -> (usize, String) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    (cc.code_buffer().len(), cc.vcode.clone().unwrap())
}

fn count_mnem(dis: &str, mnem: &str) -> usize {
    dis.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

fn run_sub(name: &str, val: &str, extra: &[(&str, &str)]) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg(name)
        .arg("--nocapture")
        .env("PLIRON_X64_ZERO_REUSE_CHILD", "1")
        .env("PLIRON_X64_ZERO_REUSE", val);
    for (k, v) in extra {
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
fn child_zero_reuse_check() {
    if std::env::var_os("PLIRON_X64_ZERO_REUSE_CHILD").is_none() {
        return;
    }
    let (len, dis) = compile_len_and_disasm(MULTI_ZERO_CLIF);
    let gz = count_mnem(&dis, "gpr_zero");
    eprintln!("len={len} gz={gz}");
    if std::env::var("PLIRON_X64_ZERO_REUSE").as_deref() == Ok("1") {
        let base_len: usize = std::env::var("BASE_LEN").unwrap().parse().unwrap();
        let base_gz: usize = std::env::var("BASE_GZ").unwrap().parse().unwrap();
        assert!(
            len < base_len || gz < base_gz,
            "expected smaller code buffer / fewer gpr_zero with ZERO_REUSE=1 (base len={base_len} gz={base_gz}, got len={len} gz={gz}):\n{dis}"
        );
    }
}

#[test]
fn x64_zero_reuse_gate() {
    let (ok0, s0) = run_sub("child_zero_reuse_check", "0", &[]);
    assert!(ok0, "ZERO_REUSE=0 failed:\n{s0}");
    let line = s0.lines().find(|l| l.starts_with("len=")).unwrap();
    let mut parts = line.split_whitespace();
    let blen = parts.next().unwrap().strip_prefix("len=").unwrap();
    let bgz = parts.next().unwrap().strip_prefix("gz=").unwrap();

    let (ok1, s1) = run_sub(
        "child_zero_reuse_check",
        "1",
        &[("BASE_LEN", blen), ("BASE_GZ", bgz)],
    );
    assert!(ok1, "ZERO_REUSE=1 failed:\n{s1}");
}
