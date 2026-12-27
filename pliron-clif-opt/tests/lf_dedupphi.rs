//! `PLIRON_LF_DEDUPPHI=1` (opt-in): `loadfwd::pre()` must not append a
//! duplicate block parameter when an existing parameter of the same block
//! already carries the exact same value (including coinductively across
//! two joins or through a pending `fwd` alias).

use std::process::Command;

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{check, Config, Facts};
use pliron_clif_opt::loadfwd;

const DIAMOND: &str = r#"
function u0:0(i64, i32, i32, i32) -> i32 system_v {
block0(v0: i64, v1: i32, v2: i32, v3: i32):
    brif v1, block1, block2

block1:
    store notrap v2, v0+0
    jump block3(v2)

block2:
    store notrap v3, v0+0
    jump block3(v3)

block3(v4: i32):
    v5 = load.i32 notrap v0+0
    v6 = iadd v4, v5
    return v6
}
"#;

const MISMATCHED: &str = r#"
function u0:0(i64, i32, i32, i32) -> i32 system_v {
block0(v0: i64, v1: i32, v2: i32, v3: i32):
    brif v1, block1, block2

block1:
    store notrap v2, v0+0
    jump block3(v2)

block2:
    store notrap v3, v0+0
    jump block3(v2)

block3(v4: i32):
    v5 = load.i32 notrap v0+0
    v6 = iadd v4, v5
    return v6
}
"#;

const COIND_LOOP: &str = r#"
function u0:0(i64, i32, i32, i32, i32) -> i32 system_v {
block0(v0: i64, v1: i32, v2: i32, v3: i32, v4: i32):
    store notrap v2, v0+0
    jump block1(v2, v4)

block1(v5: i32, v6: i32):
    v7 = load.i32 notrap v0+0
    v8 = iconst.i32 1
    v9 = isub v6, v8
    v10 = icmp eq v9, v1
    brif v10, block3(v7), block2(v7, v9)

block2(v11: i32, v12: i32):
    v13 = iadd v11, v3
    store notrap v13, v0+0
    jump block1(v13, v12)

block3(v14: i32):
    return v14
}
"#;

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("verifier failed: {e}\n{}", f.display()));
}

fn parse(src: &str) -> Function {
    cranelift_reader::parse_functions(src).unwrap().pop().unwrap()
}

fn rerun(name: &str, val: &str) -> bool {
    if std::env::var_os("PLIRON_LF_DEDUPPHI_CHILD").is_some() {
        return false;
    }
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .arg("--exact")
        .arg(name)
        .env("PLIRON_LF_DEDUPPHI_CHILD", "1")
        .env("PLIRON_LF_DEDUPPHI", val)
        .env("PLIRON_LOADPRE", "1")
        .env("PLIRON_LF_TRIVPHI", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child {name} failed (PLIRON_LF_DEDUPPHI={val}):\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

fn run_lf(f: &mut Function) -> usize {
    let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(f);
    let pf = pliron_clif_opt::proots::facts_cfg(f, &cfg);
    let ps = loadfwd::param_src(f);
    let empty_v = Default::default();
    let empty_i = Default::default();
    let empty_o = Default::default();
    let empty_b = Default::default();
    let empty_r = Default::default();
    let empty_n = Default::default();
    let empty_cf = Default::default();
    let empty_nc = Default::default();
    let empty_wc = Default::default();
    loadfwd::run(
        f, &cfg, &pf, &ps, &empty_v, &empty_v, &empty_i, &empty_o, &empty_b, &empty_r, &empty_n,
        &empty_cf, &empty_nc, &empty_wc,
    )
}

fn block_param_count(f: &Function, idx: usize) -> usize {
    let b = f.layout.blocks().nth(idx).unwrap();
    f.dfg.num_block_params(b)
}

#[test]
fn dedup_exact_existing_param() {
    if rerun("dedup_exact_existing_param", "1") {
        return;
    }
    let orig = parse(DIAMOND);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert!(n >= 1, "expected loadfwd PRE to fire:\n{}", f.display());
    assert_eq!(
        block_param_count(&f, 3),
        1,
        "expected PRE param to reuse existing join param:\n{}",
        f.display()
    );
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}

#[test]
fn off_switch_keeps_dup_param() {
    if rerun("off_switch_keeps_dup_param", "0") {
        return;
    }
    let mut f = parse(DIAMOND);
    let n = run_lf(&mut f);
    verify(&f);
    assert!(n >= 1, "expected loadfwd PRE to fire:\n{}", f.display());
    assert_eq!(
        block_param_count(&f, 3),
        2,
        "expected PLIRON_LF_DEDUPPHI=0 to keep duplicate param:\n{}",
        f.display()
    );
}

#[test]
fn mismatched_edge_never_merges() {
    if rerun("mismatched_edge_never_merges", "1") {
        return;
    }
    let orig = parse(MISMATCHED);
    let mut f = orig.clone();
    let n = run_lf(&mut f);
    verify(&f);
    assert!(n >= 1, "expected loadfwd PRE to fire:\n{}", f.display());
    assert_eq!(
        block_param_count(&f, 3),
        2,
        "must not merge PRE param when one edge differs:\n{}",
        f.display()
    );
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}

#[test]
fn dedup_coinductive_loop_param() {
    if rerun("dedup_coinductive_loop_param", "1") {
        return;
    }
    let orig = parse(COIND_LOOP);
    let mut f = orig.clone();
    let _ = run_lf(&mut f);
    verify(&f);
    assert_eq!(
        block_param_count(&f, 1),
        2,
        "expected loop header PRE param to reuse v5:\n{}",
        f.display()
    );
    assert!(check(&orig, &f, &Facts::default(), &Config::default()).is_ok());
}
