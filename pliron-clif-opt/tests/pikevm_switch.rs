//! x86-64 regression tests for hot PikeVM/tiny-skia code shapes.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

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
fn narrow_unsigned_saturating_float_conversions_are_branchless() {
    for (ty, maxbits) in [
        ("i8", ("0x437f0000", "1131413504")),
        ("i16", ("0x477fff00", "1199574784")),
    ] {
        let out = asm(&format!(
            "function %f(f32) -> {ty} {{\nblock0(v0: f32):\n    v1 = fcvt_to_uint_sat.{ty} v0\n    return v1\n}}\n"
        ));
        assert!(out.contains("maxss"), "{ty}: missing maxss\n{out}");
        assert!(out.contains("minss"), "{ty}: missing minss\n{out}");
        assert!(out.contains("cvttss2si"), "{ty}: missing cvttss2si\n{out}");
        assert!(
            !out.contains("ucomiss"),
            "{ty}: kept the general branchy conversion sequence\n{out}"
        );
        // The upper clamp is the exactly representable u8/u16 maximum.
        assert!(
            out.contains(maxbits.0) || out.contains(maxbits.1),
            "{ty}: no floating-point upper clamp materialized\n{out}"
        );
    }
}

#[test]
fn widened_unsigned_saturating_float_conversion_is_branchless() {
    // rustc's narrow `f32 as u16` reaches x64 as an i32 saturating
    // conversion followed by an unsigned integer clamp and truncation.
    let out = asm(
        "function %f(f32) -> i16 system_v {\nblock0(v0: f32):\n    v1 = fcvt_to_uint_sat.i32 v0\n    v2 = iconst.i32 0\n    v3 = umax v1, v2\n    v4 = iconst.i32 65535\n    v5 = umin v3, v4\n    v6 = ireduce.i16 v5\n    return v6\n}\n",
    );
    assert!(out.contains("maxss"), "missing maxss\n{out}");
    assert!(out.contains("minss"), "missing minss\n{out}");
    assert!(out.contains("cvttss2si"), "missing cvttss2si\n{out}");
    assert!(
        !out.contains("ucomiss"),
        "kept the branchy widened sequence\n{out}"
    );

    let out = asm(
        "function %f(f64) -> i16 system_v {\nblock0(v0: f64):\n    v1 = fcvt_to_uint_sat.i32 v0\n    v2 = iconst.i32 0\n    v3 = umax v1, v2\n    v4 = iconst.i32 65535\n    v5 = umin v3, v4\n    v6 = ireduce.i16 v5\n    return v6\n}\n",
    );
    assert!(out.contains("maxsd"), "missing maxsd\n{out}");
    assert!(out.contains("minsd"), "missing minsd\n{out}");
    assert!(out.contains("cvttsd2si"), "missing cvttsd2si\n{out}");
    assert!(
        !out.contains("ucomisd"),
        "kept the branchy widened sequence\n{out}"
    );
}

#[test]
fn narrow_unsigned_saturating_f64_conversion_is_branchless() {
    let out = asm(
        "function %f(f64) -> i16 {\nblock0(v0: f64):\n    v1 = fcvt_to_uint_sat.i16 v0\n    return v1\n}\n",
    );
    assert!(out.contains("maxsd"), "missing maxsd\n{out}");
    assert!(out.contains("minsd"), "missing minsd\n{out}");
    assert!(out.contains("cvttsd2si"), "missing cvttsd2si\n{out}");
    assert!(!out.contains("ucomisd"), "kept the branchy sequence\n{out}");
}

#[test]
fn register_only_indirect_tail_call_needs_no_frame_pointer() {
    let out = asm(
        "function %f(i64) system_v {\n    sig0 = (i64) system_v\nblock0(v0: i64):\n    return_call_indirect sig0, v0(v0)\n}\n",
    );
    // `ctx.compile` runs all the way through emission; before the x64
    // emitter relaxation, a frameless register-only `return_call` trapped in
    // an assertion there. In the VCode the pinned indirect target is %r10.
    assert!(
        out.contains("return_call_unknown %r10"),
        "tail call did not use the pinned indirect target:\n{out}"
    );
    assert!(
        !out.contains("push %rbp") && !out.contains("movq %rsp, %rbp"),
        "register-only tail call still forced a frame pointer:\n{out}"
    );
}
