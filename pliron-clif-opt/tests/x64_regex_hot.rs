//! x64 shapes measured in regex's hot paths.
//!
//! `PikeVM::search_imp` packs small NFA state ids into the high halves of
//! explicit-stack entries, and `regex_syntax`'s Unicode tables are module-
//! local statics. These tests pin the x64 lowering/emission forms that keep
//! the former free of redundant constant-pool masks and the latter free of
//! a dependent GOT load under PIC.

#![cfg(all(target_arch = "x86_64", any(target_os = "macos", target_os = "linux")))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

const SHIFT_PACK: &str = "
function %f(i64) -> i64 system_v {
block0(v0: i64):
    v1 = iconst.i64 32
    v2 = ishl v0, v1
    v3 = iconst.i64 0xffffffff00000000
    v4 = band v2, v3
    return v4
}";

fn asm_shift(knob: &str) -> String {
    unsafe { std::env::set_var("PLIRON_X64_SHIFTAND", knob) };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(SHIFT_PACK).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn shift_high_half_mask_is_identity() {
    let on = asm_shift("1");
    assert!(
        !on.lines().any(|l| l.trim_start().starts_with("and")),
        "redundant high-half mask was not eliminated:\n{on}"
    );
    assert!(on.contains("shl"), "shift itself disappeared:\n{on}");

    let off = asm_shift("0");
    assert!(
        off.lines().any(|l| l.trim_start().starts_with("and")),
        "kill switch did not restore the mask:\n{off}"
    );
}


const LOAD_UEXTEND: &str = "
function %f(i64) -> i64 system_v {
block0(v0: i64):
    v1 = load.i32 notrap aligned v0
    store notrap aligned v1, v0+4
    v2 = uextend.i64 v1
    return v2
}";

fn asm_zextload(knob: &str) -> String {
    unsafe { std::env::set_var("PLIRON_X64_ZEXTLOAD", knob) };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(LOAD_UEXTEND)
        .unwrap()
        .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn load_i32_already_zero_extends_for_uextend() {
    let on = asm_zextload("1");
    let movl_count = on
        .lines()
        .filter(|l| l.trim_start().starts_with("movl"))
        .count();
    assert_eq!(
        movl_count, 2,
        "multiply-used i32 load plus uextend should need no extension movl:
{on}"
    );

    let off = asm_zextload("0");
    assert!(
        off.lines()
            .filter(|l| l.trim_start().starts_with("movl"))
            .count()
            > movl_count,
        "kill switch did not restore the explicit extension:
{off}"
    );
}

const COLOCATED_SYMBOL: &str = "
function %f() -> i64 system_v {
    gv0 = symbol colocated %tab
block0:
    v0 = symbol_value.i64 gv0
    return v0
}";

fn pic_symbol_bytes(nearsym: &str) -> Vec<u8> {
    unsafe { std::env::set_var("PLIRON_X64_NEARSYM", nearsym) };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    b.enable("is_pic").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("x86_64")
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(COLOCATED_SYMBOL)
        .unwrap()
        .remove(0);
    let mut ctx = Context::for_function(f);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().code_buffer().to_vec()
}

#[test]
fn colocated_pic_symbol_uses_direct_rip_relative_lea() {
    // Keep the on/off pair in one test because the knobs are process env.
    let on = pic_symbol_bytes("1");
    assert!(
        on.windows(3).any(|w| w == [0x48, 0x8d, 0x05]),
        "no lea sym(%rip),%rax in direct form: {on:02x?}"
    );
    assert!(
        !on.windows(3).any(|w| w == [0x48, 0x8b, 0x05]),
        "direct form still loads sym@GOTPCREL: {on:02x?}"
    );

    let off = pic_symbol_bytes("0");
    assert!(
        off.windows(3).any(|w| w == [0x48, 0x8b, 0x05]),
        "kill switch did not restore the GOT load: {off:02x?}"
    );
}
