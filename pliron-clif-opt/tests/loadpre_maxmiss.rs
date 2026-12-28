//! `PLIRON_LOADPRE_MAXMISS=<N>` (opt-in): skip `edge_pre` when it would insert
//! more than `N` compensating loads to serve a single load. On
//! `ripgrep::PikeVM::search_imp`, unbounded `edge_pre` replaced 7 loads of
//! `v2+84` with 48 and 4 loads of `v2+36` with 19 (`+41.4 KB` whole module,
//! `+366` TurboFan insns, `+116` `mov`s vs `MAXMISS=2`).

use std::process::Command;

use cranelift_codegen::flowgraph::ControlFlowGraph;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{check, Config, Facts};
use pliron_clif_opt::loadfwd;

/// 4-pred join: 1 pred (`block1`) stores `v2` into `[v0]`; 3 preds
/// (`block2..4`) clobber memory through an external pointer `v1`.
/// `block5` loads `[v0]` -> `real == 3` compensating loads needed.
const THREE_MISS: &str = r#"
function u0:0(i64, i64, i32, i32) -> i32 system_v {
block0(v0: i64, v1: i64, v2: i32, v3: i32):
    br_table v3, block4, [block1, block2, block3]

block1:
    store notrap v2, v0+0
    jump block5

block2:
    store notrap v2, v1+0
    jump block5

block3:
    store notrap v2, v1+4
    jump block5

block4:
    store notrap v2, v1+8
    jump block5

block5:
    v10 = load.i32 notrap v0+0
    return v10
}
"#;

/// 2-pred join: 1 pred stores `v2` into `[v0]`, 1 pred clobbers via `v1`.
/// `block3` loads `[v0]` -> `real == 1` compensating load needed.
const ONE_MISS: &str = r#"
function u0:0(i64, i64, i32, i32) -> i32 system_v {
block0(v0: i64, v1: i64, v2: i32, v3: i32):
    brif v3, block1, block2

block1:
    store notrap v2, v0+0
    jump block3

block2:
    store notrap v2, v1+0
    jump block3

block3:
    v10 = load.i32 notrap v0+0
    return v10
}
"#;

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().pop().unwrap()
}

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("verifier failed: {e}\n{}", f.display()));
}

fn run_lf(f: &mut Function) -> usize {
    let cfg = ControlFlowGraph::with_function(f);
    let pf = pliron_clif_opt::proots::facts_cfg(f, &cfg);
    let ps = loadfwd::param_src(f);
    let ev = Default::default();
    let ei = Default::default();
    let eo = Default::default();
    let eb = Default::default();
    let er = Default::default();
    let en = Default::default();
    let ec = Default::default();
    let enc = Default::default();
    let ew = Default::default();
    loadfwd::run(
        f, &cfg, &pf, &ps, &ev, &ev, &ei, &eo, &eb, &er, &en, &ec, &enc, &ew,
    )
}

fn rerun(name: &str, maxmiss: Option<&str>) -> bool {
    if std::env::var_os("PLIRON_LOADPRE_MAXMISS_CHILD").is_some() {
        return false;
    }
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg(name)
        .env("PLIRON_LOADPRE_MAXMISS_CHILD", "1")
        .env("PLIRON_LOADPRE", "1");
    if let Some(v) = maxmiss {
        cmd.env("PLIRON_LOADPRE_MAXMISS", v);
    } else {
        cmd.env_remove("PLIRON_LOADPRE_MAXMISS");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "child {name} failed (maxmiss={maxmiss:?}):\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

#[test]
fn skips_three_miss_under_cap_two() {
    if rerun("skips_three_miss_under_cap_two", Some("2")) {
        return;
    }
    let orig = parse(THREE_MISS);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert_eq!(n, 0, "expected 3-miss PRE skipped with MAXMISS=2:\n{}", f.display());
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}

#[test]
fn keeps_one_miss_under_cap_two() {
    if rerun("keeps_one_miss_under_cap_two", Some("2")) {
        return;
    }
    let orig = parse(ONE_MISS);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert!(n >= 1, "expected 1-miss PRE kept with MAXMISS=2:\n{}", f.display());
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}

#[test]
fn zero_disables_cap_and_keeps_three_miss() {
    if rerun("zero_disables_cap_and_keeps_three_miss", Some("0")) {
        return;
    }
    let orig = parse(THREE_MISS);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert!(n >= 1, "expected 3-miss PRE allowed when MAXMISS=0:\n{}", f.display());
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}

#[test]
fn default_skips_three_miss() {
    if rerun("default_skips_three_miss", None) {
        return;
    }
    let orig = parse(THREE_MISS);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert_eq!(n, 0, "expected default MAXMISS=2 to skip 3-miss PRE:\n{}", f.display());
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}
