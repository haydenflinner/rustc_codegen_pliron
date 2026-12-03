//! aarch64 post-index negative-offset re-addressing
//! (`PLIRON_POSTIDXNEG=1`, opt-in): a single-use reconstruction
//! `sub tmp, base, #K` whose only consumer is a plain load/store at
//! `tmp+off` is the same memory location as `base+(off-K)` in the
//! wrapping address ring. When that offset encodes post-allocation, the
//! access is rebased and the subtraction deleted — the form the
//! post-index sweep leaves behind for uses outside its scan window.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    // Both knobs are read through `OnceLock`; every compile in this test
    // binary wants this configuration. Keep the lowering-level mirror off
    // so the machine-level sweep is what the assertions exercise.
    unsafe {
        std::env::set_var("PLIRON_AMODEISUB", "0");
        std::env::set_var("PLIRON_POSTIDXNEG", "1");
    }
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.set("is_pic", "true").unwrap();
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

const NEG: &str = "function %f(i64) -> i32 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 16
    v2 = isub v0, v1
    v3 = load.i32 notrap v2+4
    return v3
}";

#[test]
fn single_use_sub_base_folds_to_negative_offset() {
    let a = asm(NEG);
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("ldur") && l.contains("#-12]")),
        "load not rebased to [base, #-12]:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("sub x") && l.contains("#16")),
        "single-use subtraction survived:\n{a}"
    );
}

/// The actual post-index shape: the scan load takes the pointer bump as
/// its writeback, and the equality arm then re-addresses one slot behind
/// the post-bump pointer without rebuilding it.
const SCAN: &str = "function %scan(i64, i64, i32) apple_aarch64 {
block0(v0: i64, v1: i64, v2: i32):
    v20 = iconst.i64 4
    jump block1(v0)

block1(v4: i64):
    v5 = load.i32 notrap v4
    v6 = iadd v4, v20
    v7 = icmp eq v5, v2
    brif v7, block2(v6), block3(v6)

block2(v8: i64):
    v9 = isub v8, v20
    v12 = iconst.i32 91
    store notrap v12, v9
    jump block3(v8)

block3(v10: i64):
    v11 = icmp ult v10, v1
    brif v11, block1(v10), block4

block4:
    return
}";

#[test]
fn postindexed_scan_use_readdresses_without_sub() {
    let a = asm(SCAN);
    assert!(
        a.lines().any(|l| l.contains("], #4") || l.contains("], #0x4")),
        "scan load not post-indexed:\n{a}"
    );
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("stur") && l.contains("#-4]")),
        "equality-arm store not rebased to [postbase, #-4]:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("sub x") && l.contains("#4")),
        "post-bump base reconstruction survived:\n{a}"
    );
}

/// Below simm9's -256 there is no negative-offset form: the subtraction
/// must stay rather than inventing an unencodable addressing mode.
const TOOFAR: &str = "function %f(i64) -> i32 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 300
    v2 = isub v0, v1
    v3 = uload8.i32 notrap v2+4
    return v3
}";

#[test]
fn out_of_range_negative_offset_refused() {
    let a = asm(TOOFAR);
    assert!(
        !a.lines().any(|l| l.contains("#-296]")),
        "unencodable negative offset emitted:\n{a}"
    );
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("sub x")),
        "out-of-range reconstruction should remain:\n{a}"
    );
}

/// A second consumer of the subtraction keeps it live: rewriting the one
/// memory use would be legal but useless here, and deleting the `sub`
/// certainly is not. Pin the conservative refusal.
const MULTIUSE: &str = "function %f(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 16
    v2 = isub v0, v1
    v3 = load.i64 notrap v2+4
    v4 = iadd v3, v2
    return v4
}";

#[test]
fn multiuse_reconstruction_is_not_deleted() {
    let a = asm(MULTIUSE);
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("sub x") && l.contains("#16")),
        "multi-use subtraction incorrectly deleted:\n{a}"
    );
}
