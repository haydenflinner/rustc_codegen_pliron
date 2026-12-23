//! `PLIRON_VNOT`: a vector `x ^ all-ones` is `~x` and `~(a & b)` is
//! `~a | ~b`. httparse's NEON header-value predicate is `vmvnq(vbicq(r,
//! del))`; with both it extracts as `del | ~r` (aarch64 `orn`), five
//! vector ops for 16 bytes as LLVM's (was seven: an `eor` with an all-ones
//! register on each side of the `and`).

#![cfg(target_arch = "aarch64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use pliron_clif_opt::diffcheck::{Config, Facts, check};

#[test]
fn a_negated_bic_of_masks_is_an_orn() {
    // This test binary holds only this test: the knob is read once.
    unsafe { std::env::set_var("PLIRON_VNOT", "1") };
    let src = "function %f(i8x16) -> i8x16 {
    const0 = 0x7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f
    const1 = 0xffffffffffffffffffffffffffffffff
    const2 = 0x20202020202020202020202020202020
    const3 = 0x09090909090909090909090909090909
block0(v0: i8x16):
    v1 = vconst.i8x16 const0
    v2 = vconst.i8x16 const1
    v3 = vconst.i8x16 const2
    v4 = vconst.i8x16 const3
    v5 = icmp eq v0, v1
    v6 = bxor v5, v2
    v7 = icmp ule v3, v0
    v8 = icmp eq v0, v4
    v9 = bor v7, v8
    v10 = band v6, v9
    v11 = bxor v10, v2
    return v11
}";
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let before: Function = cranelift_reader::parse_functions(src).unwrap().remove(0);
    let mut ctx = Context::for_function(before.clone());
    ctx.optimize(&*isa, &mut ControlPlane::default()).unwrap();
    let t = ctx.func.display().to_string();
    assert!(!t.contains("bxor"), "no xor with all-ones is left:\n{t}");
    assert_eq!(t.lines().filter(|l| l.contains("= bnot")).count(), 1, "one `not`, under an `or`:\n{t}");
    assert!(!t.contains("band"), "{t}");
    let cfg = Config { trials: 3000, ..Config::default() };
    if let Err(m) = check(&before, &ctx.func, &Facts::default(), &cfg) {
        panic!("{m}\n---- after\n{t}");
    }
    ctx.set_disasm(true);
    let code = ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let asm = code.vcode.clone().unwrap_or_default();
    assert!(asm.contains("orn"), "the not folds into `orn`:\n{asm}");
    assert!(!asm.contains("eor"), "{asm}");
}
