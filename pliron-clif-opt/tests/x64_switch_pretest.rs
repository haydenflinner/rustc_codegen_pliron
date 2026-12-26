#![cfg(target_arch = "x86_64")]

//! Opt-in x86-64 `br_table` lowering checks:
//! - `PLIRON_X64_SWITCH_PRETEST=1`: pad the jump table front with `s` copies
//!   of `default` and index by the raw narrow byte `c`, dropping `add $-s` and
//!   its `movzbl`.
//! - `PLIRON_X64_JT_BRANCH=1`: emit `cmpq $n, idx; jae default` inside
//!   `JmpTableSeq` instead of `mov $n; cmp; cmovb`.
//! - `PLIRON_X64_ZEXT_UEXT32=1`: treat `uextend.i32` as zeroing bits 32..63 so
//!   no redundant `mov r32, r32` precedes `br_table`.

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::isa::lookup;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use std::process::Command;
use std::str::FromStr;

const SWITCH_CLIF: &str = "function %f(i64) -> i32 {
block0(v0: i64):
    v1 = load.i8 v0
    v2 = iconst.i8 -9
    v3 = iadd.i8 v1, v2
    v4 = uextend.i32 v3
    br_table v4, block4, [block1, block2, block3, block4, block4, block2]
block1:
    v10 = iconst.i32 1
    return v10
block2:
    v11 = iconst.i32 2
    return v11
block3:
    v12 = iconst.i32 3
    return v12
block4:
    v13 = iconst.i32 0
    return v13
}";

const SWITCH_I8_WRAP_CLIF: &str = "function %f(i64) -> i32 {
block0(v0: i64):
    v1 = load.i8 v0
    v2 = iconst.i8 254
    v3 = isub.i8 v1, v2
    v4 = uextend.i32 v3
    br_table v4, block2, [block1, block1]
block1:
    v10 = iconst.i32 1
    return v10
block2:
    v11 = iconst.i32 0
    return v11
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
    let code = ctx.compiled_code().unwrap();
    let _ = &code.buffer;
    code.vcode.clone().unwrap()
}

#[test]
fn x64_switch_pretest_and_jt_branch_lower_cleanly() {
    if let Ok(mode) = std::env::var("PLIRON_TEST_CHILD_MODE") {
        let vcode = compile_disasm(SWITCH_CLIF);
        let wrap_vcode = compile_disasm(SWITCH_I8_WRAP_CLIF);
        match mode.as_str() {
            "off" => {
                assert!(
                    vcode.contains("leal -9(") || vcode.contains("addl    $-9") || vcode.contains("addb    $-9"),
                    "expected sub/add/lea -9 when off:\n{vcode}"
                );
                assert!(vcode.contains("cmovb"), "expected cmovb clamp when off:\n{vcode}");
            }
            "zext" => {
                assert!(vcode.contains("cmovb"), "expected cmovb clamp in zext mode:\n{vcode}");
                assert!(
                    !vcode.contains("movl %eax, %r9d") && !vcode.contains("movl %eax, %eax"),
                    "expected no redundant 32-bit zero-ext move:\n{vcode}"
                );
                eprintln!("=== zext ===\n{vcode}");
            }
            "pretest_branch" => {
                assert!(
                    !vcode.contains("cmovb"),
                    "expected no cmovb clamp with PLIRON_X64_JT_BRANCH=1:\n{vcode}"
                );
                assert!(
                    !vcode.contains("leal -9(") && !vcode.contains("addl    $-9") && !vcode.contains("addb    $-9"),
                    "expected no -9 subtraction with PLIRON_X64_SWITCH_PRETEST=1:\n{vcode}"
                );
                assert!(
                    !wrap_vcode.contains("cmovb"),
                    "expected wrap test to compile cleanly:\n{wrap_vcode}"
                );
                eprintln!("=== pretest_branch ===\n{vcode}");
            }
            _ => unreachable!(),
        }
        return;
    }

    let exe = std::env::current_exe().unwrap();
    for (mode, envs) in [
        ("off", vec![
            ("PLIRON_X64_SWITCH_PRETEST", "0"),
            ("PLIRON_X64_JT_BRANCH", "0"),
            ("PLIRON_X64_ZEXT_UEXT32", "0"),
        ]),
        ("zext", vec![
            ("PLIRON_X64_SWITCH_PRETEST", "0"),
            ("PLIRON_X64_JT_BRANCH", "0"),
            ("PLIRON_X64_ZEXT_UEXT32", "1"),
        ]),
        ("pretest_branch", vec![
            ("PLIRON_X64_SWITCH_PRETEST", "1"),
            ("PLIRON_X64_JT_BRANCH", "1"),
            ("PLIRON_X64_ZEXT_UEXT32", "1"),
        ]),
    ] {
        let mut cmd = Command::new(&exe);
        cmd.arg("--exact")
            .arg("x64_switch_pretest_and_jt_branch_lower_cleanly")
            .env("PLIRON_TEST_CHILD_MODE", mode);
        for (k, v) in envs {
            cmd.env(k, v);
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
