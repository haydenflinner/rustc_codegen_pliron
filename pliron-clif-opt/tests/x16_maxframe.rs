//! Regression tests for AArch64 `PLIRON_X16_MAXFRAME` (reserving `x16` on
//! large frames to avoid `str x16, [sp, #-0x10]!` / `ldr x16, [sp], #0x10`
//! brackets) and `PLIRON_SLOT_VECALIGN` (aligning sized slots >= 16 B to 16 B
//! so `I8X16` accesses hit scaled `ldr q`/`str q, [sp, #uimm12]`).

#![cfg(target_arch = "aarch64")]

use std::process::Command;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use target_lexicon::Triple;

const CHILD_ENV: &str = "PLIRON_X16_MAXFRAME_CHILD";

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
    let cc = if cfg!(target_os = "macos") {
        "apple_aarch64"
    } else {
        "system_v"
    };
    let clif = format!(
        "\
function %far_vec_slots(i64, i64) {cc} {{
    ss0 = explicit_slot 8, align = 8
    ss1 = explicit_slot 308, align = 8
    ss2 = explicit_slot 32, align = 8

block0(v0: i64, v1: i64):
    v2 = stack_addr.i64 ss2
    v3 = load.i8x16 notrap v2+0
    v4 = load.i8x16 notrap v2+16
    v5 = stack_addr.i64 ss1
    store.i8x16 notrap v3, v5+0
    store.i8x16 notrap v4, v5+16
    store.i8x16 notrap v3, v0+0
    store.i64 notrap v1, v5+288
    return
}}"
    );
    let f: Function = cranelift_reader::parse_functions(&clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    let isa = build_isa();
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    let saves = asm
        .lines()
        .filter(|l| l.contains("str x16, [sp, #-16]!") || l.contains("str\tx16, [sp, #-0x10]!"))
        .count();
    let adds = asm
        .lines()
        .filter(|l| l.contains("add x16, sp,") || l.contains("add\tx16, sp,"))
        .count();
    let pairs = asm
        .lines()
        .filter(|l| {
            (l.contains("ldp q") || l.contains("stp q") || l.contains("ldp\tq") || l.contains("stp\tq"))
                && l.contains("[x16")
        })
        .count();
    println!("X16_SAVES={saves}");
    println!("X16_ADDS={adds}");
    println!("X16_PAIRS={pairs}");
    println!("ASM_BEGIN\n{asm}ASM_END");
}

fn run_child(
    max_frame: Option<&str>,
    vec_align: Option<&str>,
    basecache: Option<&str>,
) -> (usize, usize, usize, String) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "x16_maxframe_child", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("PLIRON_X16", "1");
    for (k, v) in [
        ("PLIRON_X16_MAXFRAME", max_frame),
        ("PLIRON_SLOT_VECALIGN", vec_align),
        ("PLIRON_X16_BASECACHE", basecache),
    ] {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "mf={max_frame:?} va={vec_align:?} bc={basecache:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parse = |key: &str| -> usize {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("missing {key} in:\n{stdout}"))
            .trim()
            .parse()
            .unwrap()
    };
    (
        parse("X16_SAVES="),
        parse("X16_ADDS="),
        parse("X16_PAIRS="),
        stdout.into_owned(),
    )
}

#[test]
fn x16_maxframe_child() {
    child_run();
}

#[test]
fn x16_maxframe_and_vecalign_eliminate_scratch_brackets() {
    let (s0, a0, _, _) = run_child(Some("0"), Some("0"), Some("0"));
    let (s_mf, a_mf, _, _) = run_child(Some("256"), Some("0"), Some("0"));
    let (s_both, a_both, _, out_both) = run_child(Some("256"), Some("1"), Some("0"));
    let (s_def, a_def, _, out_def) = run_child(None, None, None);
    let (s_bc, a_bc, p_bc, out_bc) = run_child(Some("256"), Some("0"), Some("1"));
    eprintln!(
        "(0,0,0): saves={s0} adds={a0}; (256,0,0): saves={s_mf} adds={a_mf}; (256,1,0): saves={s_both} adds={a_both}; default: saves={s_def} adds={a_def}; (256,0,1): saves={s_bc} adds={a_bc} pairs={p_bc}"
    );
    assert!(s0 > 0, "baseline (mf=0, va=0) must emit x16 scratch saves");
    assert_eq!(s_mf, 0, "mf=256 must reserve x16 and emit no scratch saves");
    assert_eq!(s_both, 0, "mf=256, va=1 must emit no scratch saves");
    assert!(
        a_both < a_mf,
        "va=1 must align slot+0 I8X16 accesses and drop add x16, sp, #off:\n{out_both}"
    );
    assert_eq!(s_def, 0, "default must reserve x16 on large frames");
    assert_eq!(
        a_def, a_both,
        "default must match (mf=256, va=1):\n{out_def}"
    );
    assert_eq!(s_bc, 0, "basecache=1 must emit no scratch saves");
    assert!(
        a_bc < a_mf && p_bc >= 1,
        "basecache=1 must cache x16 = sp + 8 and fuse ldp/stp q,[x16]:\n{out_bc}"
    );
}
