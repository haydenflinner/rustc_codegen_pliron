//! aarch64 `PLIRON_A64_SHIFTREG=1` (HD §2-4, §2-5, §2-8, §3-2): fold constant
//! `ushr`/`sshr` into scalar `orr`/`sub` (`i32`/`i64` only). Checks both
//! operand orders for `orr`, multi-use `asr` in `abs_hack`, narrow `i8`/`i16`
//! exclusion, `extr` preservation for rotates, and exact results on edge cases.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    unsafe { std::env::set_var("PLIRON_A64_SHIFTREG", "1") };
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

fn has_line(asm: &str, op: &str, shift: &str) -> bool {
    let shift_l = shift.to_lowercase();
    asm.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with(op) && t.to_lowercase().contains(&shift_l)
    })
}

fn has_standalone(asm: &str, op: &str) -> bool {
    asm.lines().any(|l| l.split_whitespace().next() == Some(op))
}

#[test]
fn orr_lsr_both_orders_and_sub_lsr_i64() {
    let clif = "
function %flp2(i64) -> i64 {
block0(v0: i64):
    v10 = iconst.i64 1
    v11 = iconst.i64 2
    v1 = ushr v0, v10
    v2 = bor v1, v0
    v3 = ushr v2, v11
    v4 = bor v2, v3
    v5 = ushr v4, v10
    v6 = isub v4, v5
    return v6
}";
    let (code, asm) = compile(clif);
    assert!(!has_standalone(&asm, "lsr"), "{asm}");
    assert!(has_line(&asm, "orr ", "lsr"), "{asm}");
    assert!(has_line(&asm, "sub ", "lsr"), "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    for &x in &[0u64, 1, 2, 3, 7, 8, 9, 15, 16, i64::MAX as u64, u64::MAX] {
        let mut v = x | (x >> 1);
        v |= v >> 2;
        let want = v.wrapping_sub(v >> 1);
        assert_eq!(unsafe { f(x) }, want, "x={x:#x}\n{asm}");
    }
}

#[test]
fn abs_hack_folds_multi_use_asr_into_sub() {
    let clif = "
function %abs_hack(i64) -> i64 {
block0(v0: i64):
    v10 = iconst.i64 63
    v1 = sshr v0, v10
    v2 = bxor v0, v1
    v3 = isub v2, v1
    return v3
}";
    let (code, asm) = compile(clif);
    assert!(!has_standalone(&asm, "asr"), "{asm}");
    assert!(has_line(&asm, "eor ", "asr"), "{asm}");
    assert!(has_line(&asm, "sub ", "asr"), "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(i64) -> i64 = unsafe { std::mem::transmute(j.0) };
    for &x in &[0i64, 1, -1, 42, -42, i64::MIN, i64::MAX] {
        assert_eq!(unsafe { f(x) }, x.wrapping_abs(), "x={x}\n{asm}");
    }
}

#[test]
fn orr_asr_i32_and_sub_lsr_i32() {
    let clif = "
function %orr_sub_i32(i32, i32) -> i32 {
block0(v0: i32, v1: i32):
    v10 = iconst.i32 31
    v11 = iconst.i32 3
    v2 = sshr v0, v10
    v3 = bor v2, v1
    v4 = ushr v1, v11
    v5 = isub v3, v4
    return v5
}";
    let (code, asm) = compile(clif);
    assert!(!has_standalone(&asm, "asr"), "{asm}");
    assert!(!has_standalone(&asm, "lsr"), "{asm}");
    assert!(has_line(&asm, "orr ", "asr"), "{asm}");
    assert!(has_line(&asm, "sub ", "lsr"), "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(i32, i32) -> i32 = unsafe { std::mem::transmute(j.0) };
    for &a in &[0i32, 1, -1, i32::MIN, i32::MAX] {
        for &b in &[0i32, 1, 8, -1, i32::MIN, i32::MAX] {
            let want = ((a >> 31) | b).wrapping_sub(((b as u32) >> 3) as i32);
            assert_eq!(unsafe { f(a, b) }, want, "a={a} b={b}\n{asm}");
        }
    }
}

#[test]
fn extr_still_wins_over_bor_lsr() {
    let clif = "
function %rotl13(i64) -> i64 {
block0(v0: i64):
    v10 = iconst.i64 13
    v11 = iconst.i64 51
    v1 = ishl v0, v10
    v2 = ushr v0, v11
    v3 = bor v1, v2
    return v3
}";
    let (code, asm) = compile(clif);
    assert!(has_standalone(&asm, "extr"), "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    for &x in &[0u64, 1, 0x0123_4567_89ab_cdef, u64::MAX] {
        assert_eq!(unsafe { f(x) }, x.rotate_left(13), "{asm}");
    }
}

#[test]
fn narrow_i8_sub_lsr_does_not_leak_upper_bits() {
    let clif = "
function %narrow_sub(i8, i8) -> i8 {
block0(v0: i8, v1: i8):
    v10 = iconst.i8 1
    v2 = ushr v1, v10
    v3 = isub v0, v2
    return v3
}";
    let (code, asm) = compile(clif);
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u32, u32) -> u8 = unsafe { std::mem::transmute(j.0) };
    // Dirty upper bits in v1 must not leak into v2.
    assert_eq!(unsafe { f(10, 0x0000_0100) }, 10, "{asm}");
    assert_eq!(unsafe { f(10, 0xFFFF_FF04) }, 8, "{asm}");
}
