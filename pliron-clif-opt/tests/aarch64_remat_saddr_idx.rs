//! `PLIRON_REMAT_SADDR_IDX` (vendored elaborator): a frame address used as
//! the base of an indexed address (`slot + (i << 3)`) inside a loop that
//! calls stays where the pipeline hoisted it, so the access folds the
//! index (`ldr x, [base, idx, lsl #3]`). `PLIRON_REMAT_SADDR` would
//! otherwise rebuild the address in the loop (`add xA, sp, #off; add xB,
//! xA, idx, lsl #3; ldr [xB]`) on every trip: zstd's `compress_block`
//! histogram, `mov; add; add` per byte.
//!
//! The knob is read once per process (`OnceLock`), so the test sets it
//! before its first compile.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn asm(clif: &str) -> String {
    unsafe { std::env::set_var("PLIRON_REMAT_SADDR_IDX", "1") };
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

// A byte histogram filled from a call's result, one call per trip.
const HISTOGRAM: &str = "
function %f(i64) apple_aarch64 {
    ss0 = explicit_slot 16
    ss1 = explicit_slot 2048, align = 8
    sig0 = (i64) apple_aarch64
    fn0 = %g sig0
block0(v0: i64):
    v1 = stack_addr.i64 ss1
    v2 = iconst.i64 0
    jump block1(v2)
block1(v3: i64):
    v4 = stack_addr.i64 ss0
    call fn0(v4)
    v5 = uload8.i64 notrap v4
    v12 = iconst.i64 3
    v6 = ishl v5, v12
    v7 = iadd v1, v6
    v8 = load.i64 notrap v7
    v13 = iconst.i64 1
    v9 = iadd v8, v13
    store notrap v9, v7
    v10 = iadd v3, v13
    v11 = icmp ne v10, v0
    brif v11, block1(v10), block2
block2:
    return
}";

#[test]
fn indexed_frame_base_stays_hoisted_in_a_calling_loop() {
    let a = asm(HISTOGRAM);
    // The loop body: from `block1:` to the next block label.
    let body: Vec<&str> = a
        .lines()
        .map(str::trim)
        .skip_while(|l| !l.starts_with("block1:"))
        .skip(1)
        .take_while(|l| !l.starts_with("block"))
        .collect();
    assert!(!body.is_empty(), "{a}");
    // The histogram's base is not rebuilt there (the call's argument, the
    // slot at `sp`, may be: it is a plain `mov x0, sp`) ...
    let rebuilt = body.iter().filter(|l| l.starts_with("add ") && l.contains(", sp, #")).count();
    assert_eq!(rebuilt, 0, "{a}");
    // ... and the index is still added to a register base.
    assert!(body.iter().any(|l| l.contains("LSL 3") || l.contains("lsl #3")), "{a}");
}
