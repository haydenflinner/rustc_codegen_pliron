#![cfg(target_arch = "x86_64")]

//! x86-64 `PLIRON_X64_BOR_SHL_LEA=1`: multi-use `(x << s) | k` with disjoint
//! bits (`0 < k < (1 << s)`, positive `i32`) lowers to non-destructive
//! `lea k(r), dst` instead of `mov r, dst; or k, dst` (e.g. slice bounds
//! offset `&slice[idx..idx+4]` in `image::horizontal_sample`).

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa = cranelift_codegen::isa::lookup(t)
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

const MULTIUSE_I64: &str = r#"
function %multiuse_i64(i64) -> i64, i64 {
block0(v0: i64):
    v1 = iconst.i64 2
    v2 = ishl v0, v1
    v3 = iconst.i64 3
    v4 = bor v2, v3
    return v2, v4
}
"#;

const MULTIUSE_SYM_I32: &str = r#"
function %multiuse_sym_i32(i32) -> i32, i32 {
block0(v0: i32):
    v1 = iconst.i32 3
    v2 = ishl v0, v1
    v3 = iconst.i32 5
    v4 = bor v3, v2
    return v2, v4
}
"#;

const OVERLAP_NEGATIVE: &str = r#"
function %overlap_neg(i64) -> i64, i64 {
block0(v0: i64):
    v1 = iconst.i64 2
    v2 = ishl v0, v1
    v3 = iconst.i64 4
    v4 = bor v2, v3
    return v2, v4
}
"#;

const SINGLEUSE_NEGATIVE: &str = r#"
function %singleuse_neg(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 2
    v2 = ishl v0, v1
    v3 = iconst.i64 3
    v4 = bor v2, v3
    return v4
}
"#;

fn check_mode(on: bool) {
    let vc = compile(MULTIUSE_I64);
    let has_lea = vc.contains("leaq 3(");
    if on {
        assert!(has_lea, "expected leaq 3(...) with knob=1:\n{vc}");
        assert!(!vc.contains("orq"), "expected no orq with knob=1:\n{vc}");
    } else {
        assert!(!has_lea, "unexpected leaq 3(...) with knob=0:\n{vc}");
        assert!(vc.contains("orq"), "expected orq with knob=0:\n{vc}");
    }

    let vc = compile(MULTIUSE_SYM_I32);
    let has_lea = vc.contains("leal 5(");
    if on {
        assert!(has_lea, "expected leal 5(...) with knob=1:\n{vc}");
        assert!(!vc.contains("orl"), "expected no orl with knob=1:\n{vc}");
    } else {
        assert!(!has_lea, "unexpected leal 5(...) with knob=0:\n{vc}");
    }

    // Overlapping constant bit (4 & (1<<2) != 0) must stay `or`.
    let vc = compile(OVERLAP_NEGATIVE);
    assert!(!vc.contains("leaq 4("), "must not rewrite overlapping bits:\n{vc}");
    assert!(vc.contains("orq"), "expected orq for overlapping bits:\n{vc}");

    // Single-use shifted value must stay `or`.
    let vc = compile(SINGLEUSE_NEGATIVE);
    assert!(!vc.contains("leaq 3("), "must not rewrite single-use shift:\n{vc}");
    assert!(vc.contains("orq"), "expected orq for single-use shift:\n{vc}");
}

#[test]
fn bor_shl_lea_bidirectional() {
    if let Ok(mode) = std::env::var("BOR_SHL_LEA_CHILD") {
        check_mode(mode == "1");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("bor_shl_lea_bidirectional")
            .env("BOR_SHL_LEA_CHILD", mode)
            .env("PLIRON_X64_BOR_SHL_LEA", mode)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
