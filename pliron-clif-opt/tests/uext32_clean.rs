//! aarch64 `PLIRON_UEXT32_CLEAN=1`: `i32` values produced by W-register ops
//! (`load.i32`, `iconst.i32` fitting u32 or `-1`, `icmp`, and blockparams
//! whose incoming args are all clean) already have zero upper 32 bits, so
//! `uextend.i64` emits no `mov w, w`. `ireduce.i32` of a dirty `i64` is NOT
//! clean and must keep its zero-extension.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    // SAFETY: every test in this binary sets the same value before compiling.
    unsafe { std::env::set_var("PLIRON_UEXT32_CLEAN", "1") };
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
fn loop_param_from_load32_and_neg1_skips_mov_w() {
    let (code, asm) = compile("
function %f(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = load.i32 notrap v0
    v3 = iconst.i32 -1
    brif v1, block1(v2), block1(v3)
block1(v4: i32):
    v5 = uextend.i64 v4
    v6 = iconst.i64 10
    v7 = icmp ult v5, v6
    brif v7, block2, block3(v5)
block2:
    v8 = load.i32 notrap v0+4
    jump block1(v8)
block3(v9: i64):
    return v9
}");
    assert!(!has_mov_w(&asm), "unexpected mov w in:\n{asm}");

    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(*const u32, u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    let data = [10u32, 99u32];
    assert_eq!(unsafe { f(data.as_ptr(), 1) }, 10);
    assert_eq!(unsafe { f(data.as_ptr(), 0) }, u32::MAX as u64);
}

#[test]
fn multi_use_load32_uextend_skips_mov_w() {
    let (code, asm) = compile("
function %f(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = load.i32 notrap v0
    v2 = iconst.i32 5
    v3 = icmp eq v1, v2
    brif v3, block1, block2
block1:
    v4 = iconst.i64 0
    return v4
block2:
    v5 = uextend.i64 v1
    return v5
}");
    assert!(!has_mov_w(&asm), "unexpected mov w in:\n{asm}");

    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(*const u32) -> u64 = unsafe { std::mem::transmute(j.0) };
    for &x in &[0u32, 5, 0x8000_0000, u32::MAX] {
        let expected = if x == 5 { 0 } else { x as u64 };
        assert_eq!(unsafe { f(&x) }, expected, "x={x:#x}");
    }
}

#[test]
fn ireduce_i32_keeps_zero_extend() {
    let (code, asm) = compile("
function %f(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    v1 = ireduce.i32 v0
    v2 = uextend.i64 v1
    return v2
}");
    assert!(has_mov_w(&asm), "ireduce.i32 must still zero-extend:\n{asm}");

    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    assert_eq!(unsafe { f(0xffff_ffff_1234_5678) }, 0x1234_5678);
}
