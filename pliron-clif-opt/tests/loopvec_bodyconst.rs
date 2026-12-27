//! `PLIRON_LOOPVEC_BODYCONST`: pure `Iconst`/`F32const`/`F64const` defs
//! sitting inside a post-tested loop body (`info.body`) and used in the
//! counting exit block (`xb`) must not disable `exit_bare` (which raises the
//! vector floor from `vf` to `vf + 1` and drops exact-`vf` loops like
//! `png::filter::filter_internal`'s 32-lane `Paeth` loop under `u1s`).

use std::process::Command;

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::loopvec::{self, WideCaps};
use pliron_clif_opt::pipeline::Analysis;
use rustc_hash::{FxHashMap, FxHashSet};
use target_lexicon::PointerWidth;

/// Post-tested `u8` copy loop of trip count 32 whose body defines a pure
/// `iconst.i64 0` passed out through the counting exit `block2` (`xb`) to
/// `block3`.
const SRC: &str = r#"
function u0:0(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = iconst.i64 32
    jump block1(v2)

block1(v4: i64):
    v5 = iconst.i64 0
    v6 = iadd v0, v4
    v7 = load.i8 notrap v6
    v8 = iadd v1, v4
    store notrap v7, v8
    v9 = iconst.i64 1
    v10 = iadd v4, v9
    v11 = icmp ult v10, v3
    brif v11, block1(v10), block2

block2:
    return v5
}
"#;

fn tcfg() -> TargetFrontendConfig {
    TargetFrontendConfig {
        default_call_conv: CallConv::SystemV,
        pointer_width: PointerWidth::U64,
        page_size_align_log2: 12,
    }
}

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("verifier failed: {e}\n{}", f.display()));
}

fn run_vec(f: &mut Function) -> usize {
    let mut na = FxHashSet::default();
    let v0 = f.dfg.block_params(f.layout.entry_block().unwrap())[0];
    let v1 = f.dfg.block_params(f.layout.entry_block().unwrap())[1];
    na.insert(v0);
    na.insert(v1);
    loopvec::run(
        f,
        &mut Analysis::default(),
        "bodyconst_test",
        &na,
        tcfg(),
        true,
        true,
        true,
        &FxHashMap::default(),
        WideCaps::BASE,
    )
}

fn run_sub(name: &str, val: &str) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .arg("--exact")
        .arg(name)
        .arg("--nocapture")
        .env("PLIRON_LOOPVEC_BODYCONST_CHILD", "1")
        .env("PLIRON_LOOPVEC_BODYCONST", val)
        .output()
        .unwrap();
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), s)
}

#[test]
fn body_iconst_keeps_exit_bare_and_matches_scalar() {
    if std::env::var_os("PLIRON_LOOPVEC_BODYCONST_CHILD").is_none() {
        let (ok, out) = run_sub("body_iconst_keeps_exit_bare_and_matches_scalar", "1");
        assert!(ok, "child =1 failed:\n{out}");
        return;
    }
    let orig = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = orig.clone();
    let n = run_vec(&mut f);
    assert!(n > 0, "expected vectorization:\n{}", f.display());
    verify(&f);
    let txt = f.display().to_string();
    assert!(
        !txt.contains("= iconst.i64 33"),
        "exit_bare was dropped (need raised to 33):\n{txt}"
    );
    assert!(
        txt.contains("= iconst.i64 32"),
        "expected floor 32:\n{txt}"
    );
    let cfg = Config {
        trials: 8,
        fuel: 200_000,
        seed: 7,
    };
    check(&orig, &f, &Facts::default(), &cfg)
        .unwrap_or_else(|m| panic!("diffcheck mismatch: {m:?}\n{}", f.display()));
}

#[test]
fn body_iconst_off_raises_floor_to_33() {
    if std::env::var_os("PLIRON_LOOPVEC_BODYCONST_CHILD").is_none() {
        let (ok, out) = run_sub("body_iconst_off_raises_floor_to_33", "0");
        assert!(ok, "child =0 failed:\n{out}");
        return;
    }
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let n = run_vec(&mut f);
    assert!(n > 0, "expected vectorization:\n{}", f.display());
    verify(&f);
    let txt = f.display().to_string();
    assert!(
        txt.contains("= iconst.i64 33"),
        "expected =0 to lose exit_bare (need=33):\n{txt}"
    );
}
