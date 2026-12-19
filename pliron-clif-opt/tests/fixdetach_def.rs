//! Regression test for `PLIRON_RA2_FIXDETACH=4` (fixed-def detachment:
//! entry arguments and call results detached after their defining inst so the
//! remainder of the bundle can take any register, e.g. callee-saved across calls).

use std::process::Command;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa;
use cranelift_codegen::settings::{self, Configurable};
use target_lexicon::Triple;

const CHILD_ENV: &str = "PLIRON_FIXDETACH_DEF_CHILD";

fn build_isa() -> std::sync::Arc<dyn isa::TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    isa::lookup(Triple::host()).unwrap().finish(flags).unwrap()
}

fn count_fixdetach_child() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let cc = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "apple_aarch64"
    } else if cfg!(windows) {
        "windows_fastcall"
    } else {
        "system_v"
    };
    let clif = format!(
        "\
function %args_across_cfg_calls(i64, i64, i64, i64, i64, i64, i64) -> i64 {cc} {{
    sig0 = (i64, i64, i64, i64) -> i64 {cc}
    fn0 = %ext sig0

block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64, v5: i64, v6: i64):
    brif v6, block1, block2

block1:
    v11 = call fn0(v1, v2, v3, v4)
    v12 = call fn0(v0, v11, v5, v2)
    v13 = iadd v12, v0
    v14 = iadd v13, v1
    v15 = iadd v14, v3
    jump block3(v15)

block2:
    v20 = iadd v0, v1
    v21 = call fn0(v4, v5, v20, v3)
    v22 = call fn0(v2, v21, v0, v4)
    v23 = iadd v22, v5
    v24 = iadd v23, v2
    jump block3(v24)

block3(v30: i64):
    v31 = call fn0(v30, v0, v1, v2)
    v32 = iadd v31, v3
    v33 = iadd v32, v4
    v34 = iadd v33, v5
    return v34
}}"
    );
    let f: Function = cranelift_reader::parse_functions(&clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    let isa = build_isa();
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = ctx.compiled_code().unwrap().vcode.clone().unwrap();
    let movs = asm
        .lines()
        .filter(|l| {
            let s = l.trim();
            s.contains("\tmov ") || s.starts_with("mov ") || s.starts_with("movq ")
        })
        .count();
    let sp_ops = asm.lines().filter(|l| l.contains("[sp") || l.contains("(%rsp")).count();
    let total = asm
        .lines()
        .filter(|l| {
            let s = l.trim();
            !s.is_empty() && !s.starts_with("block") && !s.ends_with(':')
        })
        .count();
    println!("FIXDETACH_MOVS={movs}");
    println!("FIXDETACH_SP={sp_ops}");
    println!("FIXDETACH_TOT={total}");
}

fn run_child(mode: &str) -> (usize, usize, usize, String) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--exact", "fixdetach_def_child", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("PLIRON_RA2_FIXDETACH", mode)
        .env("PLIRON_RA_CHECK", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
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
    (parse("FIXDETACH_MOVS="), parse("FIXDETACH_SP="), parse("FIXDETACH_TOT="), stdout.into_owned())
}

#[test]
fn fixdetach_def_child() {
    count_fixdetach_child();
}

#[test]
fn fixdetach_mode4_beats_mode0_on_cfg_calls() {
    let (mov0, sp0, tot0, _) = run_child("0");
    let (mov4, sp4, tot4, _) = run_child("4");
    eprintln!("mode0: mov={mov0} sp={sp0} tot={tot0}; mode4: mov={mov4} sp={sp4} tot={tot4}");
    assert!(
        mov4 < mov0 && sp4 <= sp0 && tot4 < tot0,
        "expected FIXDETACH=4 to strictly improve over FIXDETACH=0: mode0=({mov0},{sp0},{tot0}) mode4=({mov4},{sp4},{tot4})"
    );
}
