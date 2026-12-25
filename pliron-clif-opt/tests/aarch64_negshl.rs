//! aarch64 `PLIRON_A64_NEGSHL=1`: `x + (-y << k)` lowers to `sub x, x, y,
//! lsl k`. `p.wrapping_sub(b as usize)` on 16-byte elements reaches the
//! backend as `p + (-(uextend b) << 4)` (driftsort's `merge_down`):
//! `cset; neg; add lsl #4` where `cset; sub lsl #4` does. Both operand
//! orders, and the result checked on random inputs.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    unsafe { std::env::set_var("PLIRON_A64_NEGSHL", "1") };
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


struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn has_neg(asm: &str) -> bool {
    asm.lines().any(|l| {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("neg") => true,
            Some("sub") => l.contains("xzr,") && !l.to_lowercase().contains("lsl"),
            _ => false,
        }
    })
}

fn check(clif: &str) {
    let (code, asm) = compile(clif);
    assert!(!has_neg(&asm), "{asm}");
    assert!(asm.lines().any(|l| l.trim_start().starts_with("sub ") && l.to_lowercase().contains("lsl")), "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64, i64, i64) -> u64 = unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20000 {
        let (p, a, b) = (r.next(), (r.next() % 5) as i64 - 2, (r.next() % 5) as i64 - 2);
        let want = p.wrapping_sub(((a < b) as u64) << 4);
        assert_eq!(unsafe { f(p, a, b) }, want, "{asm}");
    }
}

#[test]
fn a_negated_shift_on_the_right_is_a_sub() {
    check("function %f(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp slt v1, v2
    v4 = uextend.i64 v3
    v5 = ineg v4
    v6 = iconst.i64 4
    v7 = ishl v5, v6
    v8 = iadd v0, v7
    return v8
}");
}

#[test]
fn a_negated_shift_on_the_left_is_a_sub() {
    check("function %f(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp slt v1, v2
    v4 = uextend.i64 v3
    v5 = ineg v4
    v6 = iconst.i64 4
    v7 = ishl v5, v6
    v8 = iadd v7, v0
    return v8
}");
}
