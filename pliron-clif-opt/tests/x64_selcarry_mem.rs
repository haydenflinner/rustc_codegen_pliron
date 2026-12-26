#![cfg(target_arch = "x86_64")]

//! x86-64 `PLIRON_X64_SELCARRY_MEM=1`: `adc_of_cmp`/`sbb_of_cmp` sink an
//! exact-width `load` directly into `cmp r/m, reg` or `cmp reg, r/m`,
//! avoiding a separate `mov (%p), %t` before `cmp` (e.g. `rayon::slice::sort`'s
//! `branchless_partition` loops).

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile(clif: &str) -> (Vec<u8>, String) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa = cranelift_codegen::isa::lookup(t)
        .unwrap()
        .finish(settings::Flags::new(b))
        .unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    (cc.code_buffer().to_vec(), cc.vcode.clone().unwrap())
}

const LHS_SBB_CLIF: &str = r#"
function %lhs_sbb(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = load.i32 notrap v0
    v4 = icmp uge v3, v2
    v5 = uextend.i64 v4
    v6 = iadd v1, v5
    return v6
}
"#;

const LHS_ADC_SELECT_CLIF: &str = r#"
function %lhs_adc_select(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = load.i32 notrap v0
    v4 = icmp ult v3, v2
    v5 = iconst.i64 1
    v6 = iadd v1, v5
    v7 = select v4, v6, v1
    return v7
}
"#;

const RHS_ADC_CLIF: &str = r#"
function %rhs_adc(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = load.i32 notrap v0
    v4 = icmp ult v2, v3
    v5 = uextend.i64 v4
    v6 = iadd v1, v5
    return v6
}
"#;

const RHS_ADC_I8_CLIF: &str = r#"
function %rhs_adc_i8(i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8):
    v3 = load.i8 notrap v0
    v4 = icmp ult v2, v3
    v5 = uextend.i64 v4
    v6 = iadd v1, v5
    return v6
}
"#;

const UEXT_LOAD_NEGATIVE_CLIF: &str = r#"
function %uext_neg(i64, i64, i32) -> i64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = uload8.i32 notrap v0
    v4 = icmp ult v3, v2
    v5 = uextend.i64 v4
    v6 = iadd v1, v5
    return v6
}
"#;

const I8_EXACT_CLIF: &str = r#"
function %i8_exact(i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8):
    v3 = load.i8 notrap v0
    v4 = icmp ult v3, v2
    v5 = uextend.i64 v4
    v6 = iadd v1, v5
    return v6
}
"#;

fn has_mem_op(vc: &str, mnem: &str) -> bool {
    vc.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with(mnem) && t.contains("(%r")
    })
}

fn check_mode(on: bool) {
    // LHS load into sbb (rayon forward partition shape).
    let (_, vc) = compile(LHS_SBB_CLIF);
    let has_mem_cmp = has_mem_op(&vc, "cmpl");
    let has_movl = has_mem_op(&vc, "movl");
    if on {
        assert!(has_mem_cmp, "expected memory cmpl with knob=1:\n{vc}");
        assert!(!has_movl, "expected no separate movl load with knob=1:\n{vc}");
        assert!(vc.contains("sbbq"), "expected sbbq in:\n{vc}");
    } else {
        assert!(!has_mem_cmp, "expected no memory cmpl with knob=0:\n{vc}");
        assert!(has_movl, "expected separate movl load with knob=0:\n{vc}");
    }

    // LHS load into adc via select (SELCARRY + SELCARRY_MEM).
    let (_, vc) = compile(LHS_ADC_SELECT_CLIF);
    if on {
        assert!(has_mem_op(&vc, "cmpl"), "expected memory cmpl:\n{vc}");
        assert!(vc.contains("adcq"), "expected adcq:\n{vc}");
    } else {
        assert!(!has_mem_op(&vc, "cmpl"), "unexpected memory cmpl:\n{vc}");
    }

    // RHS i32 load into adc already sinks via GprMemImm; verify it stays fused.
    let (_, vc) = compile(RHS_ADC_CLIF);
    assert!(has_mem_op(&vc, "cmpl"), "expected RHS memory cmpl:\n{vc}");
    assert!(vc.contains("adcq"), "expected adcq:\n{vc}");

    // RHS i8 load into adc: Min32 refuses i8 without SELCARRY_MEM.
    let (_, vc) = compile(RHS_ADC_I8_CLIF);
    if on {
        assert!(has_mem_op(&vc, "cmpb"), "expected RHS memory cmpb with knob=1:\n{vc}");
        assert!(vc.contains("adcq"), "expected adcq:\n{vc}");
    } else {
        assert!(!has_mem_op(&vc, "cmpb"), "unexpected RHS memory cmpb with knob=0:\n{vc}");
    }

    // Exact i8 load.
    let (_, vc) = compile(I8_EXACT_CLIF);
    if on {
        assert!(has_mem_op(&vc, "cmpb"), "expected memory cmpb:\n{vc}");
        assert!(vc.contains("adcq"), "expected adcq:\n{vc}");
    } else {
        assert!(!has_mem_op(&vc, "cmpb"), "unexpected memory cmpb:\n{vc}");
    }

    // Negative: uload8.i32 is NOT exact-width for i32 compare -> must NOT emit cmpl (%r).
    let (_, vc) = compile(UEXT_LOAD_NEGATIVE_CLIF);
    assert!(
        !has_mem_op(&vc, "cmpl"),
        "must not sink uload8.i32 into cmpl:\n{vc}"
    );
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod exec {
    use super::*;
    use std::ffi::c_void;

    unsafe extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    pub fn run_all() {
        let vals = [0u32, 1, 7, 0x7fff_ffff, 0x8000_0000, 0xffff_fffe, 0xffff_ffff];
        let exec = |clif: &str, f: fn(*const u8, usize, u32, u64) -> u64, expected: fn(u32, u32) -> u64| {
            let (code, _) = compile(clif);
            let len = code.len().next_multiple_of(4096);
            unsafe {
                let p = mmap(std::ptr::null_mut(), len, 1 | 2 | 4, 0x02 | 0x20, -1, 0);
                assert!(!p.is_null() && p != !0usize as *mut c_void);
                std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
                let func: extern "C" fn(*const u32, u64, u32) -> u64 = std::mem::transmute(p);
                for &mem in &vals {
                    for &reg in &vals {
                        for base in [0u64, 1, 42, u64::MAX - 1] {
                            let got = func(&mem, base, reg);
                            let exp = base.wrapping_add(expected(mem, reg));
                            assert_eq!(got, exp, "mem={mem:#x} reg={reg:#x} base={base:#x}");
                        }
                    }
                }
                munmap(p, len);
            }
            let _ = f;
        };
        let noop = |_: *const u8, _: usize, _: u32, _: u64| 0;
        exec(LHS_SBB_CLIF, noop, |m, r| (m >= r) as u64);
        exec(LHS_ADC_SELECT_CLIF, noop, |m, r| (m < r) as u64);
        exec(RHS_ADC_CLIF, noop, |m, r| (r < m) as u64);
    }
}

#[test]
fn selcarry_mem_bidirectional() {
    if let Ok(mode) = std::env::var("SELCARRY_MEM_CHILD") {
        let on = mode == "1";
        check_mode(on);
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        exec::run_all();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for mode in ["0", "1"] {
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("selcarry_mem_bidirectional")
            .env("SELCARRY_MEM_CHILD", mode)
            .env("PLIRON_X64_SELCARRY_MEM", mode)
            .env("PLIRON_X64_SELCARRY", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mode={mode} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
