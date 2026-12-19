//! Regression test for `PLIRON_VCONST_DEDUP` (`VCodeConstants::insert`
//! deduplicating identical `VCodeConstantData::Generated` entries).

use std::process::Command;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use target_lexicon::Triple;

const CHILD_ENV: &str = "PLIRON_VCONST_DEDUP_CHILD";

fn build_isa() -> std::sync::Arc<dyn isa::TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    isa::lookup(Triple::host()).unwrap().finish(flags).unwrap()
}

fn child_run() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let cc = if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        "apple_aarch64"
    } else {
        "system_v"
    };
    // On aarch64, `vconst.i8x16` goes through `VCodeConstantData::Generated`.
    // On x86-64, `vconst.i8x16` uses `VCodeConstantData::Pool` (already
    // deduplicated by Cranelift), whereas `shuffle` masks (`shuffle_0_15_mask`
    // in `isa/x64/lower/isle.rs`) go through `VCodeConstantData::Generated`.
    let clif = if cfg!(target_arch = "x86_64") {
        let mask = "[1 0 3 2 5 4 7 6 9 8 11 10 13 12 15 14]";
        format!(
            "\
function %dup_vconst(i64, i32) {cc} {{
block0(v0: i64, v1: i32):
    v2 = load.i8x16 notrap v0+64
    br_table v1, block1, [block2, block3, block4]

block1:
    v10 = shuffle v2, v2, {mask}
    store.i8x16 notrap v10, v0+0
    return

block2:
    v20 = shuffle v2, v2, {mask}
    store.i8x16 notrap v20, v0+16
    return

block3:
    v30 = shuffle v2, v2, {mask}
    store.i8x16 notrap v30, v0+32
    return

block4:
    v40 = shuffle v2, v2, {mask}
    store.i8x16 notrap v40, v0+48
    return
}}"
        )
    } else {
        let pat = "0x0102030405060708090a0b0c0d0e0f10";
        format!(
            "\
function %dup_vconst(i64, i32) {cc} {{
block0(v0: i64, v1: i32):
    br_table v1, block1, [block2, block3, block4]

block1:
    v10 = vconst.i8x16 {pat}
    store.i8x16 notrap v10, v0+0
    return

block2:
    v20 = vconst.i8x16 {pat}
    store.i8x16 notrap v20, v0+16
    return

block3:
    v30 = vconst.i8x16 {pat}
    store.i8x16 notrap v30, v0+32
    return

block4:
    v40 = vconst.i8x16 {pat}
    store.i8x16 notrap v40, v0+48
    return
}}"
        )
    };
    let f: Function = cranelift_reader::parse_functions(&clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    let isa = build_isa();
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let bytes = ctx.compiled_code().unwrap().code_buffer();
    println!("SIZE={}", bytes.len());
}

fn run_child(dedup: Option<&str>) -> usize {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "vconst_dedup_child", "--nocapture"])
        .env(CHILD_ENV, "1");
    match dedup {
        Some(v) => {
            cmd.env("PLIRON_VCONST_DEDUP", v);
        }
        None => {
            cmd.env_remove("PLIRON_VCONST_DEDUP");
        }
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "dedup={dedup:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("SIZE="))
        .unwrap_or_else(|| panic!("missing SIZE= in:\n{stdout}"))
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn vconst_dedup_child() {
    child_run();
}

#[test]
fn duplicate_generated_vconsts_share_one_pool_slot() {
    let sz_off = run_child(Some("0"));
    let sz_on = run_child(Some("1"));
    let sz_def = run_child(None);
    eprintln!("vconst_dedup: off={sz_off} B, on={sz_on} B, default={sz_def} B");
    assert!(
        sz_on < sz_off,
        "PLIRON_VCONST_DEDUP=1 must shrink 4 identical vconsts: off={sz_off} on={sz_on}"
    );
    assert_eq!(sz_def, sz_on, "default must match PLIRON_VCONST_DEDUP=1");
}
