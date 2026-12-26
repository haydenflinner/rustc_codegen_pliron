//! aarch64 `PLIRON_PREIDX=1`: pre-indexed writeback load/store fusion
//! (`load [base + wb]; base' = base + wb` -> `ldr rd, [rn, #wb]!`, and
//! `store val, [base + wb]; base' = base + wb` -> `str rt, [rn, #wb]!`),
//! JIT-executed on Apple Silicon to verify hardware encoding and semantics.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    if std::env::var_os("PLIRON_PREIDX").is_none() {
        unsafe { std::env::set_var("PLIRON_PREIDX", "1") };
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
fn backward_u32_sum_fuses_preindex_load() {
    // Backward scan: `sum += *--end` for `n` u32 elements.
    let (code, asm) = compile("
function %rev_sum(i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v0, v1, v2)
block1(v3: i64, v4: i64, v5: i64):
    v6 = load.i32 notrap v3-4
    v7 = iconst.i64 -4
    v8 = iadd v3, v7
    v9 = uextend.i64 v6
    v10 = iadd v5, v9
    v11 = iconst.i64 -1
    v12 = iadd v4, v11
    brif v12, block1(v8, v12, v10), block2(v10)
block2(v13: i64):
    return v13
}");
    assert!(
        asm.contains(", #-4]!"),
        "expected pre-indexed ldr [rn, #-4]!:\n{asm}"
    );
    let jit = Jit::new(&code);
    let f: extern "C" fn(*const u32, u64) -> u64 = unsafe { std::mem::transmute(jit.0) };
    let data: [u32; 6] = [10, 20, 30, 40, 50, 60];
    let end = unsafe { data.as_ptr().add(data.len()) };
    assert_eq!(f(end, data.len() as u64), 210);
}

#[test]
fn backward_u32_store_fuses_preindex_store_and_skips_self_store() {
    let (code, asm) = compile("
function %rev_fill(i64, i64, i32) apple_aarch64 {
block0(v0: i64, v1: i64, v2: i32):
    jump block1(v0, v1)
block1(v3: i64, v4: i64):
    store.i32 notrap v2, v3-4
    v5 = iconst.i64 -4
    v6 = iadd v3, v5
    v7 = iconst.i64 -1
    v8 = iadd v4, v7
    brif v8, block1(v6, v8), block2
block2:
    return
}");
    assert!(
        asm.contains(", #-4]!"),
        "expected pre-indexed str [rn, #-4]!:\n{asm}"
    );
    let jit = Jit::new(&code);
    let f: extern "C" fn(*mut u32, u64, u32) = unsafe { std::mem::transmute(jit.0) };
    let mut data = [0u32; 5];
    let end = unsafe { data.as_mut_ptr().add(data.len()) };
    f(end, data.len() as u64, 0x1234_5678);
    assert_eq!(data, [0x1234_5678; 5]);

    // Storing the base pointer itself (`str x, [x, #-8]!`) is CONSTRAINED
    // UNPREDICTABLE on ARMv8 and must NOT fuse.
    let (_c2, asm2) = compile("
function %self_store(i64) -> i64 apple_aarch64 {
block0(v0: i64):
    store.i64 notrap v0, v0-8
    v1 = iconst.i64 -8
    v2 = iadd v0, v1
    return v2
}");
    assert!(
        !asm2.contains("]!"),
        "self-store must not fuse into pre-index:\n{asm2}"
    );
}
