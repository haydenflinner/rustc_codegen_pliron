//! Final x64 parity regressions.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;

fn isa(enable_sse41: bool) -> std::sync::Arc<dyn TargetIsa> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    if enable_sse41 {
        isa_b.enable("has_sse41").unwrap();
    }
    isa_b.finish(flags).unwrap()
}

fn asm_with_sse41(enable_sse41: bool, clif: &str) -> String {
    let isa = isa(enable_sse41);
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

const FCVT_U16X8: &str = "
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
}";

#[test]
fn sse41_vector_f32_to_u16_narrow_packs_in_one_instruction() {
    let a = asm_with_sse41(true, FCVT_U16X8);
    assert_eq!(a.matches("packusdw").count(), 1, "missing packusdw:\n{a}");
    assert!(
        !a.contains("pshuflw") && !a.contains("pshufhw") && !a.contains("punpcklqdq"),
        "kept the multi-shuffle narrowing path:\n{a}"
    );
}

#[test]
fn sse2_vector_f32_to_u16_narrow_uses_biased_packssdw() {
    let a = asm_with_sse41(false, FCVT_U16X8);
    assert!(!a.contains("packusdw"), "baseline SSE2 cannot use packusdw:\n{a}");
    assert!(
        a.contains("psubd") && a.contains("packssdw") && a.contains("paddw"),
        "missing biased packssdw narrowing:\n{a}"
    );
    assert!(
        !a.contains("pshuflw") && !a.contains("pshufhw") && !a.contains("punpcklqdq"),
        "kept the longer exact shuffle fallback:\n{a}"
    );
}

#[test]
fn narrow_masked_value_zero_extends_with_one_wide_and() {
    let a = asm_with_sse41(false, "
function %f(i16) -> i64 {
block0(v0: i16):
    v1 = iconst.i16 0x7fff
    v2 = band v0, v1
    v3 = uextend.i64 v2
    return v3
}");
    assert!(a.contains("andl"), "missing single wide and:
{a}");
    assert!(
        !a.contains("andw") && !a.contains("movzwl"),
        "kept narrow-and plus movzx:
{a}"
    );
}


#[test]
fn multiuse_narrow_masked_value_zero_extends_without_movzx() {
    let a = asm_with_sse41(false, "
function %f(i16, i64) -> i64 {
block0(v0: i16, v1: i64):
    v2 = iconst.i16 0x7fff
    v3 = band v0, v2
    v4 = uextend.i64 v3
    v5 = iconst.i16 5
    v6 = ishl v3, v5
    store.i16 notrap v6, v1
    return v4
}");
    assert!(a.contains("andl"), "missing wide masked band:
{a}");
    assert!(
        !a.contains("andw") && !a.contains("movzwl"),
        "multi-use mask kept narrow-and or movzx:
{a}"
    );
}


#[test]
fn load_shift_store_same_address_uses_memory_rmw() {
    let a = asm_with_sse41(false, "
function %f(i64) {
block0(v0: i64):
    v1 = load.i8 notrap v0
    v2 = iconst.i8 1
    v3 = ushr v1, v2
    store.i8 notrap v3, v0
    return
}");
    assert!(a.contains("shrb"), "missing memory shift:
{a}");
    assert!(
        !a.contains("movzbl") && !a.contains("movb"),
        "kept load+shift+store instead of memory RMW:
{a}"
    );
}


const GUARDED_CTZ: &str = "
function %f(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2 = load.i64 notrap v0
    v3 = load.i64 notrap v1
    v4 = bxor.i64 v2, v3
    v5 = iconst.i64 0
    v6 = icmp eq v4, v5
    brif v6, block1, block2

block1:
    v7 = iconst.i64 0
    return v7

block2:
    v8 = ctz.i64 v4
    return v8
}";

#[test]
fn zero_guarded_ctz_uses_single_bsf() {
    let a = asm_with_sse41(false, GUARDED_CTZ);
    assert!(a.contains("bsf"), "missing bit scan:\n{a}");
    assert!(
        !a.contains("cmov"),
        "nonzero-guarded ctz kept the zero-input cmov fallback:\n{a}"
    );
}

#[test]
fn unguarded_ctz_keeps_zero_input_fallback() {
    let a = asm_with_sse41(false, "
function %f(i64, i64, i8) -> i64 system_v {
block0(v0: i64, v1: i64, v9: i8):
    v2 = load.i64 notrap v0
    v3 = load.i64 notrap v1
    v4 = bxor.i64 v2, v3
    brif v9, block1, block2

block1:
    jump block2

block2:
    v8 = ctz.i64 v4
    return v8
}");
    assert!(a.contains("bsf"), "missing bit scan:\n{a}");
    assert!(
        a.contains("cmov"),
        "unguarded ctz lost its zero-input fallback:\n{a}"
    );
}
