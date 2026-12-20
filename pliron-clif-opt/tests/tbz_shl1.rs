//! aarch64 `PLIRON_TBZ_SHL1=1`: `brif ((x & (1 << b)) ==/!= 0)` tests bit 0 of
//! `lsr x, b` via `tbz`/`tbnz #0` instead of `lsl #1, b; and; cbz/cbnz`.
//! The knob is read once per process, so this binary sets it before compiling.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    // SAFETY: every test in this binary sets the same value before compiling.
    unsafe { std::env::set_var("PLIRON_TBZ_SHL1", "1") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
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

fn count(asm: &str, mnem: &str) -> usize {
    asm.lines()
        .filter(|l| l.split_whitespace().next() == Some(mnem))
        .count()
}

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn pthread_jit_write_protect_np(enabled: i32);
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}

struct Jit(*mut c_void, usize);
impl Jit {
    fn new(code: &[u8]) -> Jit {
        const PROT_RWX: i32 = 1 | 2 | 4;
        const MAP_PRIVATE_ANON_JIT: i32 = 0x0002 | 0x1000 | 0x0800;
        let len = code.len().next_multiple_of(16384);
        unsafe {
            let p = mmap(std::ptr::null_mut(), len, PROT_RWX, MAP_PRIVATE_ANON_JIT, -1, 0);
            assert!(!p.is_null() && p as isize != -1, "mmap MAP_JIT failed");
            pthread_jit_write_protect_np(0);
            std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
            pthread_jit_write_protect_np(1);
            sys_icache_invalidate(p, code.len());
            Jit(p, len)
        }
    }
}
impl Drop for Jit {
    fn drop(&mut self) {
        unsafe {
            munmap(self.0, self.1);
        }
    }
}

#[test]
fn i64_band_shl1_icmp_ne_emits_lsr_tbnz() {
    let (code, asm) = compile("
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = ishl v2, v1
    v4 = band v3, v0
    v5 = iconst.i64 0
    v6 = icmp ne v4, v5
    brif v6, block1, block2
block1:
    v7 = iconst.i64 11
    return v7
block2:
    v8 = iconst.i64 22
    return v8
}");
    assert_eq!(count(&asm, "lsl"), 0, "{asm}");
    assert_eq!(count(&asm, "and"), 0, "{asm}");
    assert_eq!(count(&asm, "lsr"), 1, "{asm}");
    assert_eq!(count(&asm, "tbnz"), 1, "{asm}");

    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64, u64) -> i64 = unsafe { std::mem::transmute(j.0) };
    let bits = [0u64, 1, 7, 31, 32, 62, 63, 64, 65, 127, u64::MAX];
    let vals = [0u64, 1, 0x8000_0000, 1 << 63, 0x0123_4567_89ab_cdef, u64::MAX];
    for &x in &vals {
        for &b in &bits {
            let expected = if (x & (1u64.wrapping_shl(b as u32))) != 0 { 11 } else { 22 };
            let got = unsafe { f(x, b) };
            assert_eq!(got, expected, "x={x:#x} b={b}");
        }
    }
}

#[test]
fn i32_band_shl1_icmp_eq_emits_lsr_tbz() {
    let (code, asm) = compile("
function %f(i32, i32) -> i32 apple_aarch64 {
block0(v0: i32, v1: i32):
    v2 = iconst.i32 1
    v3 = ishl v2, v1
    v4 = band v0, v3
    v5 = iconst.i32 0
    v6 = icmp eq v4, v5
    brif v6, block1, block2
block1:
    v7 = iconst.i32 1
    return v7
block2:
    v8 = iconst.i32 0
    return v8
}");
    assert_eq!(count(&asm, "lsl"), 0, "{asm}");
    assert_eq!(count(&asm, "and"), 0, "{asm}");
    assert_eq!(count(&asm, "lsr"), 1, "{asm}");
    assert_eq!(count(&asm, "tbz"), 1, "{asm}");

    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u32, u32) -> i32 = unsafe { std::mem::transmute(j.0) };
    let bits = [0u32, 1, 15, 31, 32, 33, 63, u32::MAX];
    let vals = [0u32, 1, 0x8000_0000, 0x1234_5678, u32::MAX];
    for &x in &vals {
        for &b in &bits {
            let expected = if (x & (1u32.wrapping_shl(b))) == 0 { 1 } else { 0 };
            let got = unsafe { f(x, b) };
            assert_eq!(got, expected, "x={x:#x} b={b}");
        }
    }
}

#[test]
fn multi_use_band_keeps_generic_path() {
    let (_, asm) = compile("
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 1
    v3 = ishl v2, v1
    v4 = band v3, v0
    v5 = iconst.i64 0
    v6 = icmp ne v4, v5
    brif v6, block1, block2
block1:
    return v4
block2:
    v8 = iconst.i64 0
    return v8
}");
    assert_eq!(count(&asm, "lsr"), 0, "{asm}");
    assert_eq!(count(&asm, "tbnz"), 0, "{asm}");
    assert_eq!(count(&asm, "lsl"), 1, "{asm}");
    assert_eq!(count(&asm, "and"), 1, "{asm}");
}
