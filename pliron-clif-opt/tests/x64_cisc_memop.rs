//! x86-64 CISC memory-operand folds: narrow load+ALU+store RMWs and
//! `test [mem], imm` for a single-use masked load.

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
fn preferred_function_alignment_is_16() {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    assert_eq!(isa.function_alignment().preferred, 16);
}

fn count(asm: &str, mnem: &str) -> usize {
    asm.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

fn rmw_case(ty: &str, op: &str, imm: &str) -> String {
    format!(
        "function %f(i64) {{
block0(v0: i64):
    v1 = load.{ty} v0
    v2 = iconst.{ty} {imm}
    v3 = {op}.{ty} v1, v2
    store.{ty} v3, v0
    return
}}"
    )
}

#[test]
fn narrow_add_rmw_uses_memory_destination() {
    for (ty, want) in [("i8", "addb"), ("i16", "addw")] {
        let a = asm(&rmw_case(ty, "iadd", "3"));
        assert_eq!(count(&a, want), 1, "{ty}:\n{a}");
        assert!(
            !a.contains("movz") && !a.contains("movl") && !a.contains("movw"),
            "unfolded load/store remained in {ty}:\n{a}"
        );
    }
}

#[test]
fn narrow_logic_rmw_uses_memory_destination() {
    for (op, want8, want16) in [
        ("band", "andb", "andw"),
        ("bor", "orb", "orw"),
        ("bxor", "xorb", "xorw"),
    ] {
        for (ty, want) in [("i8", want8), ("i16", want16)] {
            let a = asm(&rmw_case(ty, op, "3"));
            assert_eq!(count(&a, want), 1, "{op}.{ty}:\n{a}");
            assert!(
                !a.contains("movz") && !a.contains("movl") && !a.contains("movw"),
                "unfolded load/store remained in {op}.{ty}:\n{a}"
            );
        }
    }
}

#[test]
fn masked_load_tests_memory_immediate() {
    let a = asm("
function %f(i64) -> i8 {
block0(v0: i64):
    v1 = load.i8 v0
    v2 = iconst.i8 4
    v3 = band v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}");
    assert_eq!(count(&a, "testb"), 1, "{a}");
    assert!(
        !a.contains("movzbl"),
        "masked byte load was materialized:\n{a}"
    );
}

#[test]
fn masked_load_tests_memory_immediate_i32() {
    let a = asm("
function %f(i64) -> i8 {
block0(v0: i64):
    v1 = load.i32 v0
    v2 = iconst.i32 4096
    v3 = band v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}");
    assert_eq!(count(&a, "testl"), 1, "{a}");
    assert!(
        !a.contains("movl (%rdi)") && !a.contains("movl 0(%rdi)"),
        "masked word load was materialized:\n{a}"
    );
}

fn uload_cmp_case(load_ty: &str, result_ty: &str, imm: &str) -> String {
    format!(
        "function %f(i64) -> i8 {{
block0(v0: i64):
    v1 = uload{load_ty}.{result_ty} v0
    v2 = iconst.{result_ty} {imm}
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}}"
    )
}

#[test]
fn zext_narrow_load_compares_memory_immediate() {
    for (load_ty, result_ty, want) in [
        ("8", "i32", "cmpb"),
        ("16", "i32", "cmpw"),
        ("32", "i64", "cmpl"),
    ] {
        let a = asm(&uload_cmp_case(load_ty, result_ty, "4"));
        assert_eq!(
            count(&a, want),
            1,
            "uload{load_ty}:
{a}"
        );
        assert!(
            !a.contains("movz"),
            "zero-extending load was materialized in uload{load_ty}:
{a}"
        );
    }
}

#[test]
fn zext_narrow_load_zero_compare_uses_memory() {
    let a = asm(&uload_cmp_case("8", "i32", "0"));
    assert_eq!(count(&a, "cmpb"), 1, "{a}");
    assert!(!a.contains("movzbl"), "{a}");
}

#[test]
fn zext_narrow_load_compares_memory_register_when_both_zero_extended() {
    let a = asm("
function %f(i64) -> i8 {
block0(v0: i64):
    v2 = uload16.i32 v0+2
    v1 = uload16.i32 v0
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}");
    assert_eq!(count(&a, "cmpw"), 1, "{a}");
    assert_eq!(
        count(&a, "movzwl"),
        1,
        "exactly one side should remain materialized:
{a}"
    );
}

#[test]
fn zext_narrow_load_compares_memory_high_unsigned_immediate() {
    for (load_ty, result_ty, imm, want) in [
        ("8", "i32", "255", "cmpb"),
        ("16", "i32", "65535", "cmpw"),
        ("32", "i64", "4294967295", "cmpl"),
    ] {
        let a = asm(&uload_cmp_case(load_ty, result_ty, imm));
        assert_eq!(
            count(&a, want),
            1,
            "uload{load_ty} imm {imm}:
{a}"
        );
        assert!(
            !a.contains("movz"),
            "zero-extending load was materialized in uload{load_ty} imm {imm}:
{a}"
        );
    }
}

fn zext_mask_case(load_ty: &str, result_ty: &str, imm: &str, reversed: bool) -> String {
    let (x, y) = if reversed { ("v2", "v1") } else { ("v1", "v2") };
    format!(
        "function %f(i64) -> i8 {{
block0(v0: i64):
    v1 = uload{load_ty}.{result_ty} v0
    v2 = iconst.{result_ty} {imm}
    v3 = band {x}, {y}
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}}"
    )
}

#[test]
fn zext_narrow_load_masked_test_uses_memory_immediate() {
    for (load_ty, result_ty, imm, want) in [
        ("8", "i32", "128", "testb"),
        ("16", "i32", "65535", "testw"),
        ("32", "i64", "4294967295", "testl"),
    ] {
        for reversed in [false, true] {
            let a = asm(&zext_mask_case(load_ty, result_ty, imm, reversed));
            assert_eq!(
                count(&a, want),
                1,
                "uload{load_ty} reversed={reversed}:
{a}"
            );
            assert!(
                !a.contains("movz"),
                "zero-extending load was materialized in uload{load_ty} reversed={reversed}:
{a}"
            );
        }
    }
}

fn exact_mask_case(ty: &str, imm: &str, reversed: bool) -> String {
    let (x, y) = if reversed { ("v2", "v1") } else { ("v1", "v2") };
    format!(
        "function %f(i64) -> i8 {{
block0(v0: i64):
    v1 = load.{ty} v0
    v2 = iconst.{ty} {imm}
    v3 = band {x}, {y}
    brif v3, block1, block2
block1:
    v4 = iconst.i8 1
    return v4
block2:
    v5 = iconst.i8 0
    return v5
}}"
    )
}

#[test]
fn exact_narrow_load_masked_test_uses_raw_memory_immediate() {
    for (ty, imm, want) in [("i8", "-128", "testb"), ("i16", "-32768", "testw")] {
        for reversed in [false, true] {
            let a = asm(&exact_mask_case(ty, imm, reversed));
            assert_eq!(
                count(&a, want),
                1,
                "{ty} reversed={reversed}:
{a}"
            );
            assert!(
                !a.contains("movz"),
                "exact narrow load was materialized in {ty} reversed={reversed}:
{a}"
            );
        }
    }
}

fn asm_avx2(clif: &str) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    isa_b.enable("has_sse41").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_avx2").unwrap();
    let isa = isa_b.finish(flags).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    cranelift_codegen::pliron_set_thread_vector_width(Some(256));
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    cranelift_codegen::pliron_set_thread_vector_width(None);
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

/// A wide-vector lane extracted straight to memory must first extract the
/// containing 128-bit chunk. The narrow store fusion must not pass the
/// original lane number to `pextr*`: x86 ignores its high bits, which used to
/// make lanes 16..31 repeat lanes 0..15 for `i8x32`.
#[test]
fn wide_extractlane_store_uses_high_128_chunk() {
    for (vec_ty, lane, extr) in [
        ("i8x32", 16, "vpextrb $0x0"),
        ("i16x16", 8, "vpextrw $0x0"),
        ("i32x8", 4, "vpextrd $0x0"),
        ("i64x4", 2, "vpextrq $0x0"),
    ] {
        let clif = format!(
            "function %f(i64, i64) {{
block0(v0: i64, v1: i64):
    v2 = load.i64x4 notrap v0
    v20 = bitcast.{vec_ty} little v2
    v3 = extractlane v20, {lane}
    store notrap v3, v1+{lane}
    return
}}"
        );
        let a = asm_avx2(&clif);
        assert!(
            a.contains("vextractf128 $0x1"),
            "{vec_ty} lane {lane}: missing high-half extraction\n{a}"
        );
        assert!(
            a.lines().any(|l| l.trim_start().starts_with(extr)),
            "{vec_ty} lane {lane}: chunk-local lane was not used\n{a}"
        );
        assert!(
            !a.contains(&format!("${lane:#x}")),
            "{vec_ty} lane {lane}: original out-of-range lane reached pextr\n{a}"
        );
    }
}

/// Low-half lanes in a wide vector are already in the low xmm half, so the
/// memory fusion remains a single `pextr*` there; only high-half lanes need
/// the explicit chunk extraction.
#[test]
fn wide_extractlane_store_keeps_low_half_fused() {
    let clif = "function %f(i64, i64) {
block0(v0: i64, v1: i64):
    v2 = load.i64x4 notrap v0
    v20 = bitcast.i8x32 little v2
    v3 = extractlane v20, 15
    store notrap v3, v1+15
    return
}";
    let a = asm_avx2(clif);
    assert!(
        a.lines().any(|l| l.trim_start().starts_with("vpextrb $0xf,")),
        "low-half lane was not kept fused
{a}"
    );
    assert!(!a.contains("vextractf128"), "low half was re-extracted
{a}");
}
