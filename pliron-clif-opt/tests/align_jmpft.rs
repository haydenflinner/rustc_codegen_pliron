//! `PLIRON_ALIGN_JMPFT=1` (vendored Cranelift, opt-in): a loop head whose
//! layout predecessor is an in-loop block that only jumps into it is not
//! padded to 16 bytes, so that block falls through instead of taking a `b`
//! on every trip (`chars().filter(is_alphabetic)`: the count block ahead of
//! the header paid two taken branches a letter;
//! `docs/history/2026-12-21-chars-alpha-attrib.md`). `=2` moves the pad to
//! that block, the loop's first block in layout. The knob is read once per
//! process, so each setting compiles in a child test.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

/// The ASCII path of `s.chars().filter(|c| c.is_alphabetic()).count()`:
/// header end test, the case-folded letter test, the count block (which
/// jumps back to the header), and the `c >= 170` call path.
const LOOP: &str = r#"
function %count(i64, i64) -> i64 apple_aarch64 {
    sig0 = (i32) -> i8 uext apple_aarch64
    fn0 = colocated u0:18 sig0

block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    v3 = iconst.i64 0
    jump block1(v0, v3)

block1(v4: i64, v5: i64):
    v6 = icmp eq v4, v2
    brif v6, block9, block2

block2:
    v7 = uload8.i32 notrap v4
    v20 = iconst.i64 1
    v8 = iadd v4, v20
    v21 = iconst.i32 32
    v9 = bor v7, v21
    v22 = iconst.i32 97
    v10 = isub v9, v22
    v23 = iconst.i32 26
    v11 = icmp ult v10, v23
    brif v11, block3, block4

block3:
    v12 = iadd v5, v20
    jump block1(v8, v12)

block4:
    v24 = iconst.i32 170
    v13 = icmp ult v7, v24
    brif v13, block1(v8, v5), block5

block5:
    v14 = call fn0(v7)
    v15 = uextend.i64 v14
    v16 = iadd v5, v15
    jump block1(v8, v16)

block9:
    return v5
}
"#;

/// Prints the number of unconditional `b` and of `nop` instructions in the
/// compiled loop.
#[test]
#[ignore]
fn align_jmpft_child() {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(LOOP).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    let words: Vec<u32> =
        cc.code_buffer().chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
    let jumps = words.iter().filter(|&&w| w & 0xfc00_0000 == 0x1400_0000).count();
    let nops = words.iter().filter(|&&w| w == 0xd503_201f).count();
    println!("{}", cc.vcode.clone().unwrap_or_default());
    println!("JMPFT_JUMPS={jumps} JMPFT_NOPS={nops}");
}

fn child(mode: &str) -> Option<(usize, usize)> {
    let exe = std::env::current_exe().ok()?;
    if !exe.file_name()?.to_string_lossy().starts_with("align_jmpft") {
        return None;
    }
    let out = std::process::Command::new(&exe)
        .args(["--exact", "align_jmpft_child", "--ignored", "--nocapture", "--test-threads=1"])
        .env("PLIRON_ALIGN_JMPFT", mode)
        .env("PLIRON_ALIGNFT", "2")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let get = |k: &str| -> Option<usize> {
        let rest = &text[text.find(k)? + k.len()..];
        rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse().ok()
    };
    Some((get("JMPFT_JUMPS=")?, get("JMPFT_NOPS=")?))
}

#[test]
fn latch_falls_into_an_unpadded_head() {
    // A runner that is not the libtest binary cannot re-run one test in a
    // child process.
    let Some((jumps1, nops1)) = child("1") else { return };
    let (jumps0, nops0) = child("0").unwrap();
    let (jumps2, nops2) = child("2").unwrap();
    eprintln!("off: {jumps0} b, {nops0} nop; =1: {jumps1} b, {nops1} nop; =2: {jumps2} b, {nops2} nop");
    assert!(jumps1 < jumps0, "the count block still jumps to the head ({jumps1} b, {jumps0} without the knob)");
    // `=2` aligns the count block (the loop's first block) instead: the
    // same fallthrough, with its pad ahead of the loop.
    assert!(jumps2 < jumps0, "=2: the count block still jumps to the head ({jumps2} b, {jumps0} without the knob)");
}
