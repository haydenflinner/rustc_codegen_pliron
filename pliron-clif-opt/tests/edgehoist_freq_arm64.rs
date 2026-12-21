//! ARM64 regression test for `PLIRON_EH_FREQ=1` default (2026-12-20):
//! `PLIRON_EDGEHOIST` must not hoist a cold/exit edge block's regalloc moves
//! ahead of the hot loop's conditional branch on AArch64.
//!
//! Previously `PLIRON_EH_FREQ` defaulted to `0` on AArch64 (`pliron_x64_target()`
//! only enabled it on x86-64), which hoisted 3-5 cold-call `stp`/`stur` spills
//! into `lz4_flex::count_same_bytes` when `PLIRON_IVSCALE=1` or
//! `step_ptr_backedge` emptied `block454`.

#![cfg(target_arch = "aarch64")]

use std::process::Command;
use std::str::FromStr;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use target_lexicon::Triple;

const CLIF: &str = "
function %ehfreq_arm64(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v0+16
    v4 = iconst.i64 -1
    brif v2, block1, block3(v1, v2)

block1:
    v5 = load.i64 notrap v0
    brif v5, block2, block3(v3, v3)

block2:
    v6 = iadd v5, v4
    store notrap v6, v0
    jump block1

block3(v8: i64, v9: i64) cold:
    v10 = isub v8, v9
    return v10
}";

fn compile_vcode() -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let isa = isa::lookup(Triple::from_str("aarch64-apple-darwin").unwrap())
        .unwrap()
        .finish(flags)
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(CLIF).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn block1_inst_count(asm: &str) -> usize {
    let mut n = 0usize;
    let mut inside = false;
    for line in asm.lines() {
        if line.starts_with("block") && line.contains(':') {
            inside = line.split("; ").nth(1).unwrap_or("").trim() == "block1";
        } else if inside && !line.trim().is_empty() {
            n += 1;
        }
    }
    n
}

fn run_child(eh_freq: Option<&str>) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "edgehoist_arm64_child", "--ignored", "--nocapture"]);
    cmd.env_remove("PLIRON_EH_FREQ");
    if let Some(v) = eh_freq {
        cmd.env("PLIRON_EH_FREQ", v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "child failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse_header_insts(out: &str) -> usize {
    out.lines()
        .find_map(|l| l.strip_prefix("HEADERINSTS="))
        .unwrap_or_else(|| panic!("missing HEADERINSTS:\n{out}"))
        .parse()
        .unwrap()
}

#[test]
#[ignore]
fn edgehoist_arm64_child() {
    let asm = compile_vcode();
    let n = block1_inst_count(&asm);
    println!("{asm}");
    println!("HEADERINSTS={n}");
}

#[test]
fn edgehoist_leaves_cold_loop_exit_moves_off_hot_header_arm64() {
    let off = run_child(Some("0"));
    let def = run_child(None);
    let n_off = parse_header_insts(&off);
    let n_def = parse_header_insts(&def);
    assert!(
        n_def < n_off,
        "expected default PLIRON_EH_FREQ=1 to keep exit moves out of block1 (def={n_def}, off={n_off})\n--- OFF ---\n{off}\n--- DEF ---\n{def}"
    );
    assert!(
        def.contains("; block1->block3"),
        "expected dedicated exit edge block under default PLIRON_EH_FREQ=1:\n{def}"
    );
}
