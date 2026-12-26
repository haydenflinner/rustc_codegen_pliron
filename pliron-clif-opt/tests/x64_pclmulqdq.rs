#![cfg(target_arch = "x86_64")]

//! x86-64 `x86_pclmulqdq`: inline `pclmulqdq` / AVX `vpclmulqdq` lowering and
//! interpreter bit-exactness across all four `imm8` selectors (`0x00`, `0x01`,
//! `0x10`, `0x11`).

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::str::FromStr;

fn compile(clif: &str, avx: bool) -> (Vec<u8>, String) {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let mut ib = cranelift_codegen::isa::lookup(t).unwrap();
    ib.enable("has_pclmulqdq").unwrap();
    if avx {
        ib.enable("has_avx").unwrap();
    }
    let isa = ib.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    ctx.set_disasm(true);
    ctx.compile(&*isa, &mut ControlPlane::default()).unwrap();
    let cc = ctx.compiled_code().unwrap();
    (cc.code_buffer().to_vec(), cc.vcode.clone().unwrap())
}

fn clmul_ref(a: u64, b: u64) -> u128 {
    let mut prod = 0u128;
    let b128 = b as u128;
    for i in 0..64 {
        if (a >> i) & 1 != 0 {
            prod ^= b128 << i;
        }
    }
    prod
}

#[test]
fn pclmulqdq_lowering_and_exec() {
    for imm in [0x00u8, 0x01, 0x10, 0x11] {
        let clif = format!(
            r#"
function %clmul_{imm:02x}(i64, i64, i64, i64, i64) {{
block0(v0: i64, v1: i64, v2: i64, v3: i64, v4: i64):
    v5 = splat.i64x2 v0
    v6 = insertlane v5, v1, 1
    v7 = splat.i64x2 v2
    v8 = insertlane v7, v3, 1
    v9 = x86_pclmulqdq v6, v8, {imm}
    store notrap v9, v4
    return
}}
"#
        );
        let (code, vc) = compile(&clif, false);
        assert!(vc.contains("pclmulqdq"), "expected pclmulqdq:\n{vc}");
        assert!(!vc.contains("call"), "unexpected call:\n{vc}");

        let (_, vc_avx) = compile(&clif, true);
        assert!(vc_avx.contains("vpclmulqdq"), "expected vpclmulqdq:\n{vc_avx}");

        #[cfg(target_os = "linux")]
        if std::arch::is_x86_feature_detected!("pclmulqdq") {
            unsafe extern "C" {
                fn mmap(
                    addr: *mut std::ffi::c_void,
                    len: usize,
                    prot: i32,
                    flags: i32,
                    fd: i32,
                    off: i64,
                ) -> *mut std::ffi::c_void;
                fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
            }
            let len = code.len().next_multiple_of(4096);
            unsafe {
                let p = mmap(std::ptr::null_mut(), len, 1 | 2 | 4, 0x02 | 0x20, -1, 0);
                assert!(!p.is_null() && p != !0usize as *mut std::ffi::c_void);
                std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
                let f: extern "C" fn(u64, u64, u64, u64, *mut u8) = std::mem::transmute(p);
                let cases = [
                    (0u64, 0u64, 0u64, 0u64),
                    (1, 2, 3, 4),
                    (0x1544_42bd, 0x1c6e_41596, 0xdead_beef_cafe_babe, 0x0123_4567_89ab_cdef),
                    (u64::MAX, 0x8000_0000_0000_0001, 0xfedc_ba98_7654_3210, u64::MAX),
                ];
                for &(a0, a1, b0, b1) in &cases {
                    let mut out = [0u8; 16];
                    f(a0, a1, b0, b1, out.as_mut_ptr());
                    let got = u128::from_le_bytes(out);
                    let a = if (imm & 0x01) != 0 { a1 } else { a0 };
                    let b = if (imm & 0x10) != 0 { b1 } else { b0 };
                    assert_eq!(got, clmul_ref(a, b), "imm={imm:#04x} a={a:#x} b={b:#x}");
                }
                munmap(p, len);
            }
        }
    }
}
