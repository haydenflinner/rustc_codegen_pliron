//! aarch64 `PLIRON_A64_CAS_FLAGS=1`: `AtomicCASLoop` (i32/i64) leaves NZCV
//! equal to `cmp oldval, expected` on both exits, so an immediately following
//! `cmp oldval, expected` is elided by `FLAGDUP` without ever dropping the CAS.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn count_cmp(asm: &str) -> usize {
    asm.lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("cmp ") || t.starts_with("subs ")
        })
        .count()
}

#[test]
fn cas_elides_redundant_post_loop_cmp() {
    let val = std::env::var("PLIRON_A64_CAS_FLAGS").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("cas_elides_redundant_post_loop_cmp")
                .env("PLIRON_A64_CAS_FLAGS", mode)
                .env("PLIRON_A64_FLAGDUP", "1")
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_A64_CAS_FLAGS={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    // Emitted machine code for `atomic_cas_loop_64` has 1 internal `cmp` (not
    // shown as a separate vcode line). The post-loop `icmp eq v3, v1` emits a
    // separate `cmp` vcode line unless `PLIRON_A64_CAS_FLAGS=1` elides it.
    let asm64 = compile(
        "
function %cas64(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = atomic_cas.i64 v0, v1, v2
    v4 = icmp eq v3, v1
    brif v4, block1, block2
block1:
    v5 = iconst.i64 1
    return v5
block2:
    return v3
}
",
    );
    let asm32 = compile(
        "
function %cas32(i64, i32, i32) -> i32 apple_aarch64 {
block0(v0: i64, v1: i32, v2: i32):
    v3 = atomic_cas.i32 v0, v1, v2
    v4 = icmp eq v3, v1
    brif v4, block1, block2
block1:
    v5 = iconst.i32 1
    return v5
block2:
    return v3
}
",
    );
    assert!(asm64.contains("atomic_cas_loop_64"), "CAS must never be elided:\n{asm64}");
    assert!(asm32.contains("atomic_cas_loop_32"), "CAS must never be elided:\n{asm32}");
    if on {
        assert_eq!(count_cmp(&asm64), 0, "expected redundant cmp elided (i64):\n{asm64}");
        assert_eq!(count_cmp(&asm32), 0, "expected redundant cmp elided (i32):\n{asm32}");
    } else {
        assert_eq!(count_cmp(&asm64), 1, "expected baseline cmp (i64):\n{asm64}");
        assert_eq!(count_cmp(&asm32), 1, "expected baseline cmp (i32):\n{asm32}");
    }
}
