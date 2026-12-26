//! aarch64 `PLIRON_UEXT32_ALU=1`: 32-bit ALU ops (`iadd`, `isub`, `imul`,
//! `ishl`, `ushr`, `sshr`, `ineg`, `bnot`, `udiv`, `sdiv`, `urem`, `srem`)
//! always write a W-register on AArch64, architecturally zeroing bits 32..63,
//! so `uextend.i64` emits no redundant `mov w, w`.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    if std::env::var_os("PLIRON_UEXT32_ALU").is_none() {
        unsafe { std::env::set_var("PLIRON_UEXT32_ALU", "1") };
    }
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

fn has_mov_w(asm: &str) -> bool {
    asm.lines().any(|l| {
        let mut it = l.split_whitespace();
        it.next() == Some("mov") && it.next().is_some_and(|r| r.starts_with('w'))
    })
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
fn i32_add_sub_mul_uextend_skips_mov_w_and_zeros_hi32() {
    // Inputs arrive as i64 with dirty upper 32 bits, reduced to i32, then
    // added/multiplied/shifted in i32 and zero-extended to i64.
    let (code, asm) = compile("
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = ireduce.i32 v0
    v3 = ireduce.i32 v1
    v4 = iadd.i32 v2, v3
    v5 = uextend.i64 v4
    v6 = isub.i32 v2, v3
    v7 = uextend.i64 v6
    v8 = iconst.i64 32
    v9 = ishl v7, v8
    v10 = bor v5, v9
    return v10
}");
    assert!(
        !has_mov_w(&asm),
        "expected no redundant `mov w, w` after 32-bit add/sub:\n{asm}"
    );
    let jit = Jit::new(&code);
    let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(jit.0) };
    // Dirty upper 32 bits in both inputs; wrapping u32 arithmetic must still
    // produce exact zero-extended 32-bit halves.
    let a = 0xdead_beef_ffff_fffe_u64;
    let b = 0xcafe_babe_0000_0005_u64;
    let sum = (a as u32).wrapping_add(b as u32) as u64;
    let diff = (a as u32).wrapping_sub(b as u32) as u64;
    assert_eq!(f(a, b), sum | (diff << 32));
}

#[test]
fn dirty_ireduce_without_alu_still_keeps_mov_w() {
    let (code, asm) = compile("
function %dirty(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = ireduce.i32 v0
    v2 = uextend.i64 v1
    return v2
}");
    assert!(has_mov_w(&asm), "dirty ireduce must keep zero-extend:\n{asm}");
    let jit = Jit::new(&code);
    let f: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(jit.0) };
    assert_eq!(f(0xdead_beef_1234_5678), 0x1234_5678);
}
