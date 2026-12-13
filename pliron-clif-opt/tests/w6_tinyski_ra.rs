//! tiny-skia vector narrowing regressions.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn asm(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn vector_f32_to_u16_narrow_uses_float_clamp() {
    let a = asm("
function %f(i64, i64) system_v {
    const0 = 0xffff0000ffff0000ffff0000ffff0000
block0(v0: i64, v1: i64):
    v2 = load.f32x4 notrap v0
    v3 = load.f32x4 notrap v0+16
    v4 = fcvt_to_uint_sat.i32x4 v2
    v5 = fcvt_to_uint_sat.i32x4 v3
    v6 = vconst.i32x4 const0
    v7 = umin v4, v6
    v8 = umin v5, v6
    v9 = unarrow v7, v8
    store notrap v9, v1
    return
}");
    let cvtt = a.matches("cvttps2dq").count();
    assert_eq!(cvtt, 2, "expected one conversion per f32x4 half:\n{a}");
    assert!(a.contains("maxps") && a.contains("minps"), "missing packed float clamp:\n{a}");
    assert!(
        !a.contains("subps") && !a.contains("cmpleps") && !a.contains("cvtdq2ps"),
        "kept the general full-u32 conversion fixup:\n{a}"
    );
}
