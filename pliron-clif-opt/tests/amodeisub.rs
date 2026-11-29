//! aarch64 amode folding of an `isub` base (`PLIRON_AMODEISUB`, default on):
//! `load (isub base, K)+off` accesses `base + (off - K)` in the same wrapping
//! ring, so when the difference encodes in the access's addressing mode the
//! subtraction folds into the immediate — the negative-offset `ldur` LLVM
//! uses for field accesses behind a bumped pointer IV (brotli's
//! HistogramPair compaction loop: `sub x0, x6, #0x10; ldr w12, [x0, #4]`
//! per filtered field per iteration, where LLVM has `ldur w13, [x11, #-4]`).

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_AMODEISUB", "1") };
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

/// A scan loop body in the shape ivsr leaves behind: the scan pointer `v4`
/// steps by 16 through a wide load at offset 0 (`try_postindex` fuses the
/// step into the writeback), and the field accesses re-base onto the
/// post-bump value as `isub step, 16`.
const FIELDS: &str = "function %f(i64, i64) -> i32, f32 apple_aarch64 {
block0(v0: i64, v1: i64):
    v20 = iconst.i64 16
    v5 = load.i64 notrap v0
    v6 = load.i64 notrap v0+8
    v7 = load.i32 notrap v0
    v9 = isub v0, v20
    v10 = load.i32 notrap v9+4
    v11 = isub v0, v20
    v12 = load.f32 notrap v11+12
    jump block1

block1:
    v13 = iconst.i32 0
    v14 = iadd.i32 v10, v13
    return v14, v12
}";

#[test]
fn isub_base_folds_to_negative_offsets() {
    let a = asm(FIELDS);
    // idx2 at `off 4 - K 16 = -12`, cost at `12 - 16 = -4`.
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("ldur") && l.contains("#-12]")),
        "idx2 load not a negative-offset ldur:\n{a}"
    );
    assert!(
        a.lines().any(|l| l.trim().contains("#-4]")),
        "cost load not re-addressed to -4:\n{a}"
    );
    // The `isub`s are single-use: both fold away entirely.
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("sub x") && l.contains("#16")),
        "isub reconstruction materialized:\n{a}"
    );
}

/// Positive `off - K` in the unsigned-scaled range folds the same way.
const POSITIVE: &str = "function %f(i64) -> i32 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 8
    v2 = isub v0, v1
    v3 = load.i32 notrap v2+20
    return v3
}";

#[test]
fn positive_difference_folds() {
    let a = asm(POSITIVE);
    // `20 - 8 = 12` — scaled uimm12 for an i32 load.
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("ldr w") && l.contains("#12]")),
        "positive difference not folded:\n{a}"
    );
    assert!(
        !a.lines().any(|l| l.trim_start().starts_with("sub x") && l.contains("#8")),
        "isub materialized:\n{a}"
    );
}

/// `off - K` past the unscaled range (byte access, positive non-scaled) keeps
/// the subtraction: the fold must refuse what the amode cannot encode.
const TOOFAR: &str = "function %f(i64) -> i32 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 16
    v2 = isub v0, v1
    v3 = uload8.i32 notrap v2+300
    return v3
}";

#[test]
fn out_of_range_difference_refused() {
    let a = asm(TOOFAR);
    // `300 - 16 = 284` still encodes as a byte uimm12 (0..4095 unscaled) —
    // this shape must fold; it is here to pin the range behaviour down.
    // The genuinely-out-of-range case is a negative difference below -256:
    // covered by `way_out_of_range_refused` below.
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("ldr") && l.contains("#284]"))
            || a.lines().any(|l| l.trim_start().starts_with("ldur") && l.contains("#284]")),
        "in-range byte difference not folded:\n{a}"
    );
}

const WAYTOOFAR: &str = "function %f(i64) -> i32 apple_aarch64 {
block0(v0: i64):
    v1 = iconst.i64 300
    v2 = isub v0, v1
    v3 = uload8.i32 notrap v2+4
    return v3
}";

#[test]
fn way_out_of_range_refused() {
    let a = asm(WAYTOOFAR);
    // `4 - 300 = -296` is below simm9's -256: no `[xN, #-296]` may appear.
    assert!(
        !a.lines().any(|l| l.contains("#-296]")),
        "out-of-range negative offset emitted:\n{a}"
    );
}
