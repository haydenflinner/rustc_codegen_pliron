//! x86-64 compact checked signed multiplication.
//!
//! For i16/i32/i64 `smul_overflow`, two-operand `imul r, r/m` and
//! three-operand `imul r, r/m, imm` have the same signed-overflow OF/CF
//! semantics as the widening one-operand `imul`, but do not pin RAX/RDX.
//! i8 has no compact form and must keep the one-operand `imulb`.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

mod jtcommon;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile_x64(clif: &str) -> (Vec<u8>, String) {
    unsafe { std::env::set_var("PLIRON_X64_SMUL_IMM", "1") };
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
    let code = ctx.compiled_code().unwrap();
    (code.code_buffer().to_vec(), code.vcode.clone().unwrap_or_default())
}

fn pair_src(ty: &str, c: &str) -> String {
    format!(
        "function %f({ty}) -> {ty}, i8 system_v {{
block0(v0: {ty}):
    v1 = iconst.{ty} {c}
    v2, v3 = smul_overflow.{ty} v0, v1
    return v2, v3
}}"
    )
}

fn reg_pair_src(ty: &str) -> String {
    format!(
        "function %f({ty}, {ty}) -> {ty}, i8 system_v {{
block0(v0: {ty}, v1: {ty}):
    v2, v3 = smul_overflow.{ty} v0, v1
    return v2, v3
}}"
    )
}

fn imul_lines<'a>(asm: &'a str, mnemonic: &str) -> Vec<&'a str> {
    asm.lines()
        .map(str::trim_start)
        .filter(|l| l.starts_with(mnemonic))
        .collect()
}

fn commas(line: &str) -> usize {
    line.split([';', '#']).next().unwrap().matches(',').count()
}

#[test]
fn materialized_bool_small_constant_uses_three_operand_imul() {
    for (ty, mnemonic) in [("i16", "imulw"), ("i32", "imull"), ("i64", "imulq")] {
        let (_, asm) = compile_x64(&pair_src(ty, "10"));
        let lines = imul_lines(&asm, mnemonic);
        assert_eq!(lines.len(), 1, "expected one {mnemonic} for {ty}:\n{asm}");
        assert!((lines[0].contains("$10") || lines[0].contains("$0xa")), "missing immediate form for {ty}:\n{asm}");
        assert_eq!(commas(lines[0]), 2, "not a three-operand immediate form for {ty}:\n{asm}");
        assert!(asm.contains("seto"), "materialized bool lost seto for {ty}:\n{asm}");
    }
}

#[test]
fn immediate_widths_select_imm8_and_wider_encodings() {
    let (imm8, asm8) = compile_x64(&pair_src("i64", "10"));
    assert!(imm8.contains(&0x6b), "imm8 imul opcode 0x6b absent: {imm8:02x?}\n{asm8}");

    let (imm32, asm32) = compile_x64(&pair_src("i64", "1000"));
    assert!(imm32.contains(&0x69), "imm32 imul opcode 0x69 absent: {imm32:02x?}\n{asm32}");
    assert!((asm32.contains("$1000") || asm32.contains("$0x3e8")), "missing imm32 immediate:\n{asm32}");

    let (imm16, asm16) = compile_x64(&pair_src("i16", "1000"));
    assert!(imm16.contains(&0x69), "imm16 imul opcode 0x69 absent: {imm16:02x?}\n{asm16}");
    assert!((asm16.contains("$1000") || asm16.contains("$0x3e8")), "missing imm16 immediate:\n{asm16}");
}

#[test]
fn register_multiply_uses_two_operand_imul_not_fixed_widening_form() {
    for (ty, mnemonic) in [("i16", "imulw"), ("i32", "imull"), ("i64", "imulq")] {
        let (bytes, asm) = compile_x64(&reg_pair_src(ty));
        let lines = imul_lines(&asm, mnemonic);
        assert_eq!(lines.len(), 1, "expected one {mnemonic} for {ty}:\n{asm}");
        assert_eq!(commas(lines[0]), 1, "not a two-operand form for {ty}:\n{asm}");
        assert!(!lines[0].contains('$'), "unexpected immediate for {ty}:\n{asm}");
        assert!(bytes.windows(2).any(|w| w == [0x0f, 0xaf]), "0f af two-operand opcode absent for {ty}: {bytes:02x?}\n{asm}");
    }
}

#[test]
fn non_simm32_i64_constant_avoids_fixed_widening_form() {
    let (_, asm) = compile_x64(&pair_src("i64", "0x100000000"));
    let lines = imul_lines(&asm, "imulq");
    assert_eq!(lines.len(), 1, "expected one imulq:\n{asm}");
    assert_eq!(commas(lines[0]), 1, "non-simm32 constant did not use two-operand form:\n{asm}");
    assert!(!lines[0].contains('$'), "non-simm32 constant was incorrectly encoded as immediate:\n{asm}");
}

#[test]
fn sinkable_load_is_the_memory_multiplicand() {
    let clif = "function %f(i64) -> i64, i8 system_v {
block0(v0: i64):
    v1 = load.i64 notrap v0
    v2 = iconst.i64 10
    v3, v4 = smul_overflow.i64 v1, v2
    return v3, v4
}";
    let (_, asm) = compile_x64(clif);
    let lines = imul_lines(&asm, "imulq");
    assert_eq!(lines.len(), 1, "expected one imulq:\n{asm}");
    assert!((lines[0].contains("$10") || lines[0].contains("$0xa")), "missing immediate:\n{asm}");
    assert!(lines[0].contains("(%rdi)"), "load did not sink into the imul memory operand:\n{asm}");
}

#[test]
fn i8_checked_multiply_keeps_one_operand_imulb() {
    let (_, asm) = compile_x64(&pair_src("i8", "10"));
    let lines = imul_lines(&asm, "imulb");
    assert_eq!(lines.len(), 1, "expected one imulb:\n{asm}");
    assert_eq!(commas(lines[0]), 0, "i8 must keep the fixed one-operand form:\n{asm}");
    assert!(!lines[0].contains('$'), "x86 has no immediate i8 imul:\n{asm}");
}

fn branch_src(c: &str) -> String {
    format!(
        "function %f(i64) -> i64 system_v {{
block0(v0: i64):
    v1 = iconst.i64 {c}
    v2, v3 = smul_overflow.i64 v0, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i64 -1
    jump block3(v4)
block2:
    jump block3(v2)
block3(v5: i64):
    return v5
}}"
    )
}

#[test]
fn folded_branch_is_single_imul_and_overflow_jump() {
    let (_, asm) = compile_x64(&branch_src("10"));
    let lines = imul_lines(&asm, "imulq");
    assert_eq!(lines.len(), 1, "folded branch duplicated the multiply:\n{asm}");
    assert!((lines[0].contains("$10") || lines[0].contains("$0xa")), "folded branch lost the immediate:\n{asm}");
    assert!(!asm.contains("seto"), "folded branch materialized seto:\n{asm}");
    assert!(!asm.lines().any(|l| l.trim_start().starts_with("test")), "folded branch added a test:\n{asm}");
    assert!(
        asm.lines().any(|l| l.trim_start().starts_with("jo") || l.trim_start().starts_with("jno")),
        "folded branch does not branch on OF directly:\n{asm}"
    );
}

fn flag_src(ty: &str, c: i64) -> String {
    format!(
        "function %f({ty}) -> i64 system_v {{
block0(v0: {ty}):
    v1 = iconst.{ty} {c}
    v2, v3 = smul_overflow.{ty} v0, v1
    v4 = uextend.i64 v3
    return v4
}}"
    )
}

#[test]
fn immediate_checked_multiply_boundary_flags_execute_correctly() {
    let code16 = jtcommon::compile(&flag_src("i16", 10));
    let f16: extern "C" fn(i16) -> i64 = unsafe { std::mem::transmute(code16.entry()) };
    for x in [
        0i16,
        1,
        -1,
        i16::MAX / 10,
        i16::MAX / 10 + 1,
        i16::MIN / 10,
        i16::MIN / 10 - 1,
        i16::MIN,
        i16::MAX,
    ] {
        assert_eq!(f16(x), x.checked_mul(10).is_none() as i64, "i16: {x} * 10");
    }

    let code32 = jtcommon::compile(&flag_src("i32", 10));
    let f32: extern "C" fn(i32) -> i64 = unsafe { std::mem::transmute(code32.entry()) };
    for x in [
        0i32,
        1,
        -1,
        i32::MAX / 10,
        i32::MAX / 10 + 1,
        i32::MIN / 10,
        i32::MIN / 10 - 1,
        i32::MIN,
        i32::MAX,
    ] {
        assert_eq!(f32(x), x.checked_mul(10).is_none() as i64, "i32: {x} * 10");
    }

    let vals64 = [
        0i64,
        1,
        -1,
        i64::MAX / 10,
        i64::MAX / 10 + 1,
        i64::MIN / 10,
        i64::MIN / 10 - 1,
        i64::MAX,
        i64::MIN,
    ];
    let code = jtcommon::compile(&flag_src("i64", 10));
    let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(code.entry()) };
    for x in vals64 {
        assert_eq!(f(x), x.checked_mul(10).is_none() as i64, "i64: {x} * 10");
    }
}

#[test]
fn special_constant_boundary_flags_execute_correctly() {
    for (c, xs) in [
        (-1i64, vec![i64::MIN, i64::MAX, -1, 0, 1]),
        (0, vec![i64::MIN, i64::MAX, 0]),
        (1, vec![i64::MIN, i64::MAX, 0]),
        (i32::MIN as i64, vec![-1, 0, 1, 2]),
        (i32::MAX as i64, vec![-2, -1, 0, 1, 2, i64::MAX / (i32::MAX as i64), i64::MAX / (i32::MAX as i64) + 1]),
        (i64::MAX, vec![-1, 0, 1, 2]),
    ] {
        let code = jtcommon::compile(&flag_src("i64", c));
        let f: extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(code.entry()) };
        for x in xs {
            assert_eq!(f(x), x.checked_mul(c).is_none() as i64, "i64: {x} * {c}");
        }
    }
}

#[test]
fn register_checked_multiply_branch_executes_boundary_cases() {
    let src = "function %f(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    v2, v3 = smul_overflow.i64 v0, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i64 -1
    jump block3(v4)
block2:
    jump block3(v2)
block3(v5: i64):
    return v5
}";
    let code = jtcommon::compile(src);
    let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(code.entry()) };
    for (x, y) in [
        (0i64, i64::MIN),
        (1, i64::MIN),
        (-1, i64::MIN),
        (i64::MAX, 1),
        (i64::MAX, 2),
        (i64::MIN / 2, 2),
        (i64::MIN / 2 - 1, 2),
        (i32::MAX as i64, i32::MAX as i64),
        (i32::MIN as i64, i32::MIN as i64),
    ] {
        let want = x.checked_mul(y).unwrap_or(-1);
        assert_eq!(f(x, y), want, "{x} * {y}");
    }
}

#[test]
fn destructive_lea_increment_uses_imm8_add_encoding() {
    // Decimal-scan loops carry their cursor in one register. When the
    // nondestructive `lea 1(cursor), cursor` is emitted destructively it
    // becomes `add cursor, 1`; that add must use the imm8 encoding (0x83),
    // not the four-byte imm32 form (0x81).
    let clif = "function %f(i64, i64) -> i64 system_v {
block0(v0: i64, v1: i64):
    jump block1(v0)
block1(v2: i64):
    v4 = load.i64 notrap v2
    v5 = iconst.i64 1
    v6 = iadd v2, v5
    v7 = icmp ult v6, v1
    brif v7, block1(v6), block2
block2:
    return v4
}";
    let (bytes, asm) = compile_x64(clif);
    assert!(bytes.windows(2).any(|w| w == [0x48, 0x83]), "missing imm8 add encoding: {bytes:02x?}\n{asm}");
    assert!(!bytes.windows(2).any(|w| w == [0x48, 0x81]), "imm32 add encoding remained: {bytes:02x?}\n{asm}");
}
