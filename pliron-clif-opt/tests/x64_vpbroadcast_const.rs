//! x86-64 `PLIRON_X64_VPBROADCAST_CONST=1`: broadcast constant bytes directly
//! from the constant pool (`vpbroadcastb ymm/xmm, byte ptr [rip+..]`) instead
//! of `mov r, imm; vmovq xmm, r; vpbroadcastb`.

#![cfg(target_arch = "x86_64")]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
use cranelift_codegen::settings::{self, Configurable};
use std::sync::atomic::Ordering;

fn compile(clif: &str, wide_bits: u32) -> String {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
        }
    }
    let _reset = Reset;
    WIDE_VECTOR_BITS.store(wide_bits, Ordering::Relaxed);

    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let flags = settings::Flags::new(b);
    let mut isa_b = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
    isa_b.enable("has_avx").unwrap();
    isa_b.enable("has_avx2").unwrap();
    let isa = isa_b.finish(flags).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    ctx.compiled_code().unwrap().vcode.clone().unwrap()
}

#[test]
fn vpbroadcastb_uses_const_pool_mem() {
    let val = std::env::var("PLIRON_X64_VPBROADCAST_CONST").ok();
    if val.is_none() {
        for mode in ["0", "1"] {
            let st = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("vpbroadcastb_uses_const_pool_mem")
                .env("PLIRON_X64_VPBROADCAST_CONST", mode)
                .status()
                .unwrap();
            assert!(st.success(), "PLIRON_X64_VPBROADCAST_CONST={mode} failed");
        }
        return;
    }
    let on = val.as_deref() == Some("1");

    let asm = compile(
        "
function %f() -> i8x32 system_v {
block0:
    v1 = iconst.i8 0x7f
    v2 = splat.i8x32 v1
    return v2
}
",
        256,
    );
    eprintln!("=== on={on} ===\n{asm}");
    if on {
        assert!(!asm.contains("vmovq"), "unexpected vmovq:\n{asm}");
        assert!(
            asm.contains("vpbroadcastb") && asm.contains("(%rip)"),
            "expected mem vpbroadcastb:\n{asm}"
        );
    } else {
        assert!(asm.contains("vmovq"), "expected vmovq when off:\n{asm}");
    }
}
