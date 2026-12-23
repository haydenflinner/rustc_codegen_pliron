//! `PLIRON_TSTMASK`: `(x >> k) as u8 == 0` is `x & (0xff << k) == 0` when
//! the shift and the truncation are used only there (httparse's `offsetnz`
//! tests the bytes of a `u64` one by one: LLVM's `tst x, #0xff00`, ours
//! was `lsr; tst #0xff`). A shift with another use stays.

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

fn opt(clif: &str) -> (Function, Function) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f.clone());
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    (f, ctx.func)
}

#[test]
fn a_byte_test_of_a_shifted_word_is_a_mask_test() {
    // This test binary holds only this test: the knob is read once.
    unsafe { std::env::set_var("PLIRON_TSTMASK", "1") };
    // Byte 1 and byte 7 of a u64 (eq and ne), half-word 1 of a u32, and a
    // byte 2 whose shift is also returned.
    let (before, after) = opt("function %f(i64, i32) -> i64 {
block0(v0: i64, v1: i32):
    v2 = iconst.i64 8
    v3 = ushr v0, v2
    v4 = ireduce.i8 v3
    v5 = iconst.i8 0
    v6 = icmp eq v4, v5
    v7 = iconst.i64 56
    v8 = ushr v0, v7
    v9 = ireduce.i8 v8
    v10 = icmp ne v9, v5
    v11 = iconst.i32 16
    v12 = ushr v1, v11
    v13 = ireduce.i16 v12
    v14 = iconst.i16 0
    v15 = icmp eq v13, v14
    v16 = iconst.i64 16
    v17 = ushr v0, v16
    v18 = ireduce.i8 v17
    v19 = icmp eq v18, v5
    v20 = bor v6, v10
    v21 = bor v20, v15
    v22 = bor v21, v19
    v23 = uextend.i64 v22
    v24 = iadd v23, v17
    return v24
}");
    let t = after.display().to_string();
    assert!(t.contains("iconst.i64 0xff00"), "byte 1 is a mask test:\n{t}");
    assert!(t.contains("iconst.i64 -72057594037927936"), "byte 7 is a mask test (0xff << 56):\n{t}");
    assert!(t.contains("iconst.i32 -65536"), "the u32's upper half is a mask test (0xffff << 16):\n{t}");
    assert_eq!(t.lines().filter(|l| l.contains("= ushr")).count(), 1, "only the shared shift stays:\n{t}");
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &after, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{t}");
    }
}
