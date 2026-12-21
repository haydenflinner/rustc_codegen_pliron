//! Regression test for `PLIRON_COST_NOPAD` (`vcode.rs`): `pliron_cost_take()`
//! (used by `PLIRON_IVSR=2`'s `ivsr::pick`) must be bit-identical across
//! `PLIRON_PLACE_PHASE` values (`0`, `4`, `8`, `12`, `48`) with default
//! `PLIRON_LOOPALIGN=16`, `PLIRON_ALIGN64=1`, `PLIRON_PADJUMP=2`, and
//! `PLIRON_ALIGNFT=2`.
//!
//! Previously, `PLIRON_PADJUMP=2` and `PLIRON_ALIGNFT=2` emitted 4-byte
//! jump-covered alignment pads before updating `pad_cum`, and `LOOPALIGN=16`
//! had a residual offset leak even with both jump covers off. See
//! `docs/history/2026-12-20-exec-without-attrs-determinism.md`.

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::process::Command;

const CLIF: &str = "
function %phase_cost(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = iconst.i64 1
    v6 = iconst.i64 3
    v7 = iconst.i64 7
    v5 = icmp ugt v1, v3
    brif v5, block1(v3, v2), block4(v2)

block1(v10: i64, v11: i64):
    v12 = ishl v10, v6
    v13 = iadd v0, v12
    v14 = load.i64 v13
    v15 = iadd v11, v14
    v16 = iadd v10, v4
    v17 = icmp ult v16, v1
    brif v17, block2(v16, v15), block3(v15)

block2(v20: i64, v21: i64):
    v22 = band v21, v20
    v23 = icmp eq v22, v3
    brif v23, block1(v20, v21), block5(v20, v21)

block5(v30: i64, v31: i64):
    v32 = bxor v31, v30
    v33 = iadd v32, v7
    jump block1(v30, v33)

block3(v40: i64):
    v41 = iadd v40, v4
    return v41

block4(v50: i64):
    return v50
}
";

const CHILD: &str = "cost_phase_child_hidden";

fn run_child(phase: u32, extra_env: &[(&str, &str)]) -> [u64; 2] {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--ignored", "--exact", CHILD, "--nocapture"]);
    cmd.env("PLIRON_PLACE_PHASE", phase.to_string());
    cmd.env("PLIRON_LOOPALIGN", "16");
    cmd.env("PLIRON_ALIGN64", "1");
    cmd.env("PLIRON_PADJUMP", "2");
    cmd.env("PLIRON_ALIGNFT", "2");
    cmd.env_remove("PLIRON_COST_NOPAD");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn child test");
    assert!(
        out.status.success(),
        "child failed for phase={phase} env={extra_env:?}:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix("COST_BITS="))
        .unwrap_or_else(|| panic!("missing COST_BITS in:\n{stdout}"));
    let mut parts = line.split(',');
    [
        parts.next().unwrap().parse().unwrap(),
        parts.next().unwrap().parse().unwrap(),
    ]
}

#[test]
#[ignore]
fn cost_phase_child_hidden() {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup(target_lexicon::Triple::host())
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(CLIF).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    cranelift_codegen::pliron_cost_begin();
    let res = ctx.compile(&*isa, &mut ControlPlane::default());
    cranelift_codegen::pliron_cost_end();
    res.unwrap();
    let cost = cranelift_codegen::pliron_cost_take().expect("expected cost reading");
    println!("COST_BITS={},{}", cost[0].to_bits(), cost[1].to_bits());
}

#[test]
fn pliron_cost_is_phase_invariant() {
    let base = run_child(0, &[]);
    for phase in [4, 8, 12, 48] {
        let got = run_child(phase, &[]);
        assert_eq!(
            got,
            base,
            "pliron_cost_take() drifted between phase=0 ({:?}) and phase={phase} ({:?})",
            [f64::from_bits(base[0]), f64::from_bits(base[1])],
            [f64::from_bits(got[0]), f64::from_bits(got[1])],
        );
    }
}
