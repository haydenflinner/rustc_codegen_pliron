//! `PLIRON_EQBRTAB=1` (opt-in, `cheap_br_table()` targets only): lower small
//! 2..=5-case constant equality chains spanning `< 16` values (e.g. httparse's
//! `\0`/`\n`/`\r` byte checks) into a single `br_table` without touching native
//! `MIN_CASES = 6`.

use std::process::Command;

use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_cfg::target::Target;
use pliron_clif_opt::diffcheck::{Config, Facts, check};
use pliron_clif_opt::eqtree;

const SRC: &str = r#"
function u0:0(i32) -> i32 system_v {
block0(v0: i32):
    v1 = iconst.i32 0
    v2 = icmp eq v0, v1
    brif v2, block4, block1

block1:
    v3 = iconst.i32 10
    v4 = icmp eq v0, v3
    brif v4, block5, block2

block2:
    v5 = iconst.i32 13
    v6 = icmp eq v0, v5
    brif v6, block6, block3

block3:
    v7 = iconst.i32 99
    return v7

block4:
    v8 = iconst.i32 1
    return v8

block5:
    v9 = iconst.i32 2
    return v9

block6:
    v10 = iconst.i32 3
    return v10
}
"#;

fn verify(f: &Function) {
    let mut b = settings::builder();
    b.enable("enable_verifier").unwrap();
    cranelift_codegen::verifier::verify_function(f, &settings::Flags::new(b))
        .unwrap_or_else(|e| panic!("verifier failed: {e}\n{}", f.display()));
}

fn run_sub(name: &str, val: &str) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .arg("--exact")
        .arg(name)
        .arg("--nocapture")
        .env("PLIRON_EQBRTAB_CHILD", "1")
        .env("PLIRON_EQBRTAB", val)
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
fn eqbrtab_on_wasm_emits_br_table_and_matches() {
    if std::env::var_os("PLIRON_EQBRTAB_CHILD").is_none() {
        let (ok, out) = run_sub("eqbrtab_on_wasm_emits_br_table_and_matches", "1");
        assert!(ok, "child =1 failed:\n{out}");
        return;
    }
    let orig = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let mut f = orig.clone();
    let n = eqtree::run_with_opts(&mut f, &Target::wasm32(), true);
    assert_eq!(n, 1, "expected br_table rewrite on wasm32:\n{}", f.display());
    verify(&f);
    let txt = f.display().to_string();
    assert!(txt.contains("br_table"), "expected br_table:\n{txt}");
    let cfg = Config {
        trials: 16,
        fuel: 50_000,
        seed: 42,
    };
    check(&orig, &f, &Facts::default(), &cfg)
        .unwrap_or_else(|m| panic!("diffcheck mismatch: {m:?}\n{}", f.display()));
}

#[test]
fn eqbrtab_off_keeps_chain() {
    if std::env::var_os("PLIRON_EQBRTAB_CHILD").is_none() {
        let (ok, out) = run_sub("eqbrtab_off_keeps_chain", "0");
        assert!(ok, "child =0 failed:\n{out}");
        return;
    }
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let n = eqtree::run_with_opts(&mut f, &Target::wasm32(), true);
    assert_eq!(n, 0, "expected PLIRON_EQBRTAB=0 to leave chain alone:\n{}", f.display());
}

#[test]
fn eqbrtab_on_native_keeps_chain() {
    if std::env::var_os("PLIRON_EQBRTAB_CHILD").is_none() {
        let (ok, out) = run_sub("eqbrtab_on_native_keeps_chain", "1");
        assert!(ok, "child native failed:\n{out}");
        return;
    }
    let mut f = cranelift_reader::parse_functions(SRC).unwrap().remove(0);
    let n = eqtree::run_with_opts(&mut f, &Target::host(), true);
    assert_eq!(n, 0, "expected native target to keep MIN_CASES=6:\n{}", f.display());
}
