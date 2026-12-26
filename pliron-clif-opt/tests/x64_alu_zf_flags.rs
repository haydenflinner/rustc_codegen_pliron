//! x86-64 `PLIRON_X64_ALU_ZF_FLAGS=1` (opt-in): elide a redundant
//! `testq`/`testl r, r` after a 64/32-bit ALU op (including an `emit_lea`
//! self-base `lea` shrunk to `add`) when every reachable flag consumer before
//! CF/OF are overwritten only reads ZF/SF/PF — and keep intervening self-base
//! `lea`s (e.g. pointer increments) as real flag-preserving `lea` instead of
//! shrinking them to flag-clobbering `add`.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn compile_x64(clif: &str, on: bool) -> (String, Vec<u8>) {
    unsafe {
        std::env::set_var("PLIRON_FLAGDUP", "1");
        std::env::set_var("PLIRON_X64_ALU_ZF_FLAGS", if on { "1" } else { "0" });
    }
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
    let cc = ctx.compiled_code().unwrap();
    (cc.vcode.clone().unwrap(), cc.code_buffer().to_vec())
}

fn count_mnem(asm: &str, mnem: &str) -> usize {
    asm.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

/// Montgomery-style countdown loop: update memory at pointer, then decrement
/// counter, advance pointer by 8, and branch on counter != 0. Without
/// `PLIRON_X64_ALU_ZF_FLAGS=1`, both `iadd`s shrink to `addq`, clobbering
/// EFLAGS and keeping `testq`. With it on, the pointer advance stays a real
/// `leaq` and `testq` is elided.
const COUNTDOWN_PTR_LOOP: &str = "
function %countdown_ptr(i64, i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64, v2: i64):
    v3 = iconst.i64 0
    jump block1(v0, v1)
block1(v4: i64, v5: i64):
    v6 = load.i64 v5
    v7 = iadd v6, v2
    store.i64 v7, v5
    v8 = iconst.i64 -1
    v9 = iadd v4, v8
    v10 = iconst.i64 8
    v11 = iadd v5, v10
    v12 = icmp ne v9, v3
    brif v12, block1(v9, v11), block2(v7)
block2(v13: i64):
    return v13
}
";

#[test]
fn countdown_ptr_loop_elides_test_and_keeps_lea() {
    let _env = env_lock();
    let (off_asm, off_bytes) = compile_x64(COUNTDOWN_PTR_LOOP, false);
    let (on_asm, on_bytes) = compile_x64(COUNTDOWN_PTR_LOOP, true);
    assert!(
        count_mnem(&off_asm, "testq") >= 1,
        "expected testq when off:\n{off_asm}"
    );
    assert_eq!(
        count_mnem(&on_asm, "testq"),
        0,
        "expected testq elided when on:\n{on_asm}"
    );
    // Machine bytes must include a real 0x8d LEA encoding for the preserved
    // pointer advance and differ from the off build.
    assert_ne!(off_bytes, on_bytes);
    assert!(
        on_bytes.contains(&0x8d),
        "expected real 0x8d LEA encoding for preserved pointer step in {on_bytes:02x?}\n{on_asm}"
    );
}

/// 32-bit countdown loop with pointer step: `testl` must be elided.
const COUNTDOWN_I32_LOOP: &str = "
function %countdown_i32(i32, i64, i64) -> i64 system_v {
block0(v0: i32, v1: i64, v2: i64):
    v14 = iconst.i32 0
    jump block1(v0, v1)
block1(v3: i32, v4: i64):
    v6 = load.i64 v4
    v7 = iadd v6, v2
    store.i64 v7, v4
    v8 = iconst.i32 -1
    v9 = iadd v3, v8
    v10 = iconst.i64 8
    v11 = iadd v4, v10
    v12 = icmp ne v9, v14
    brif v12, block1(v9, v11), block2(v7)
block2(v13: i64):
    return v13
}
";

#[test]
fn countdown_i32_loop_elides_testl() {
    let _env = env_lock();
    let (off_asm, _) = compile_x64(COUNTDOWN_I32_LOOP, false);
    let (on_asm, _) = compile_x64(COUNTDOWN_I32_LOOP, true);
    assert!(count_mnem(&off_asm, "testl") >= 1, "{off_asm}");
    assert_eq!(count_mnem(&on_asm, "testl"), 0, "{on_asm}");
}

/// Adversarial soundness test: `addq $-1, %r` followed by `icmp sle r', 0`
/// (`jle`, which reads ZF | SF | OF). `addq` sets OF=1 on `i64::MIN - 1`,
/// whereas `testq` clears OF=0! Eliding `testq` here would be a miscompile
/// (branching on `SF != OF` instead of `SF != 0`). `testq` MUST stay!
const SIGNED_LE_AFTER_ADD: &str = "
function %sle_after_add(i64) -> i64 system_v {
block0(v0: i64):
    v1 = iconst.i64 -1
    v2 = iadd v0, v1
    v3 = iconst.i64 0
    v4 = icmp sle v2, v3
    brif v4, block1(v2), block2(v3)
block1(v5: i64):
    return v5
block2(v6: i64):
    return v6
}
";

#[test]
fn adversarial_signed_le_keeps_testq() {
    let _env = env_lock();
    let (on_asm, _) = compile_x64(SIGNED_LE_AFTER_ADD, true);
    assert!(
        count_mnem(&on_asm, "testq") >= 1 || count_mnem(&on_asm, "cmpq") >= 1,
        "MUST keep testq/cmpq when consumer reads OF (jle/jg):\n{on_asm}"
    );
}

/// Adversarial soundness test: `addq $-1, %r` followed by `select` using
/// `icmp sgt r', 0` (`cmovg`, which reads ZF | SF | OF). MUST keep `testq`!
const SIGNED_GT_CMOV_AFTER_ADD: &str = "
function %sgt_cmov(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 -1
    v3 = iadd v0, v2
    v4 = iconst.i64 0
    v5 = icmp sgt v3, v4
    v6 = select v5, v3, v1
    return v6
}
";

#[test]
fn adversarial_signed_gt_cmov_keeps_testq() {
    let _env = env_lock();
    let (on_asm, _) = compile_x64(SIGNED_GT_CMOV_AFTER_ADD, true);
    assert!(
        count_mnem(&on_asm, "testq") >= 1 || count_mnem(&on_asm, "cmpq") >= 1,
        "MUST keep testq/cmpq when cmovg reads OF:\n{on_asm}"
    );
}
