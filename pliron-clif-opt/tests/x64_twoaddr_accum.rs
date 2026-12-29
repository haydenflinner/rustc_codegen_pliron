#![cfg(target_arch = "x86_64")]

//! `PLIRON_X64_TWOADDR_ACCUM=1`: under non-AVX 2-address SSE, keep a
//! single-use loop-header accumulator parameter in the tied destination
//! register of `fadd`/`fmul` so the backedge needs no `movdqa` copy.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::isa::lookup;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use std::process::Command;
use std::str::FromStr;

const ACCUM_CLIF: &str = "function %f(i64, i64, i64) -> f32x4 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    v4 = f32const 0.0
    v5 = splat.f32x4 v4
    v6 = iconst.i64 2
    v7 = iconst.i64 4
    jump block1(v5, v3)
block1(v8: f32x4, v9: i64):
    jump block2
block2:
    v10 = iadd.i64 v0, v9
    v11 = load.f32 notrap v10
    v12 = ishl.i64 v9, v6
    v13 = iadd.i64 v1, v12
    v14 = load.f32x4 notrap v13
    v15 = splat.f32x4 v11
    v16 = fmul.f32x4 v14, v15
    v17 = fadd.f32x4 v16, v8
    v18 = icmp.i64 eq v9, v2
    brif v18, block4(v17), block3
block3:
    v19 = iadd.i64 v9, v7
    jump block1(v17, v19)
block4(v20: f32x4):
    return v20
}";

fn compile_disasm(src: &str) -> String {
    let mut sb = settings::builder();
    sb.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(sb);
    let triple = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa = lookup(triple).unwrap().finish(flags).unwrap();
    let f = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn count_loop_movdqa(vcode: &str) -> usize {
    let mut in_body = false;
    let mut n = 0;
    for line in vcode.lines() {
        let t = line.trim();
        if t.contains("mulps") {
            in_body = true;
        }
        if in_body && t.contains("movdqa") {
            n += 1;
        }
        if in_body && (t.starts_with("jmp ") || t.starts_with("jne ") || t.contains("ret")) {
            in_body = false;
        }
    }
    n
}

#[test]
fn x64_twoaddr_accum_eliminates_backedge_movdqa() {
    if let Ok(mode) = std::env::var("PLIRON_TEST_CHILD_MODE") {
        let vcode = compile_disasm(ACCUM_CLIF);
        assert!(vcode.contains("addps"), "expected SSE addps in:\n{vcode}");
        let copies = count_loop_movdqa(&vcode);
        match mode.as_str() {
            "off" => assert!(copies >= 1, "expected backedge movdqa when off:\n{vcode}"),
            "on" | "default" => {
                assert_eq!(copies, 0, "expected zero backedge movdqa when {mode}:\n{vcode}")
            }
            _ => unreachable!(),
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for (mode, val) in [("off", Some("0")), ("on", Some("1")), ("default", None)] {
        let mut cmd = Command::new(&exe);
        cmd.arg("--exact")
            .arg("x64_twoaddr_accum_eliminates_backedge_movdqa")
            .env("PLIRON_TEST_CHILD_MODE", mode);
        match val {
            Some(v) => {
                cmd.env("PLIRON_X64_TWOADDR_ACCUM", v);
            }
            None => {
                cmd.env_remove("PLIRON_X64_TWOADDR_ACCUM");
            }
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "child mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
