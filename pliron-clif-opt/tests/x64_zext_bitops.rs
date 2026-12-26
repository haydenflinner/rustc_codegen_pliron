//! x86-64 `PLIRON_X64_ZEXT_BITOPS=1`: 32-bit `ctz`/`ctz_nonzero`/`clz`/
//! `popcnt`/`bswap` write a 32-bit GPR, zeroing the upper 32 bits, so a
//! following `uextend.i64` needs no `movl %r, %r`.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};

fn compile(clif: &str, bmi1: bool) -> String {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    if bmi1 {
        isa_b.enable("has_bmi1").unwrap();
        isa_b.enable("has_lzcnt").unwrap();
        isa_b.enable("has_popcnt").unwrap();
    }
    let isa = isa_b.finish(flags).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

fn has_movl_reg_reg(asm: &str) -> bool {
    asm.lines().any(|l| {
        let t = l.trim();
        let Some(rest) = t.strip_prefix("movl ") else {
            return false;
        };
        let mut parts = rest.split(',').map(str::trim);
        matches!((parts.next(), parts.next()), (Some(a), Some(b)) if a.starts_with('%') && b.starts_with('%'))
    })
}

#[test]
fn uextend_i64_of_i32_bitops_drops_movl() {
    let val = std::env::var("PLIRON_X64_ZEXT_BITOPS").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("uextend_i64_of_i32_bitops_drops_movl")
                .env("PLIRON_X64_ZEXT_BITOPS", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_X64_ZEXT_BITOPS={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let cases = [
        ("ctz", false),
        ("ctz", true),
        ("clz", false),
        ("clz", true),
        ("popcnt", false),
        ("popcnt", true),
        ("bswap", false),
    ];
    for (op, bmi1) in cases {
        let clif = format!(
            "
function %f(i32, i64) -> i64 system_v {{
block0(v0: i32, v1: i64):
    v2 = {op}.i32 v0
    v3 = uextend.i64 v2
    v4 = iadd v1, v3
    return v4
}}
"
        );
        let asm = compile(&clif, bmi1);
        if on {
            assert!(!has_movl_reg_reg(&asm), "{op} bmi1={bmi1}: unexpected movl reg, reg:\n{asm}");
        } else {
            assert!(has_movl_reg_reg(&asm), "{op} bmi1={bmi1}: expected movl reg, reg when off:\n{asm}");
        }
    }
}
