//! aarch64 `PLIRON_A64_NARROWADD=1`: an `i8`/`i16` `iadd`/`isub` of an
//! `ireduce` reads the wide register, not the `uxtb` the `ireduce` rule
//! makes (the add's own high bits are garbage either way). fdeflate's
//! literal decode chains three table lookups through `bits >> (nbits +
//! entry as u8)`: `ldr; uxtb; uxtb; add; lsr; and; ldr` per lookup, LLVM's
//! `ldr; add; lsr; and; ldr`. Run checks the shift amounts and a narrow
//! result read whole (`uextend` of the add, which must still be masked).

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    unsafe { std::env::set_var("PLIRON_A64_NARROWADD", "1") };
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

fn uxt_count(asm: &str) -> usize {
    asm.lines()
        .filter(|l| matches!(l.split_whitespace().next(), Some("uxtb" | "uxth")))
        .count()
}

/// Two lookups of fdeflate's literal chain: `e0 = t[(bits >> n) & 4095]`,
/// `n1 = e0 as u8 + n as u8`, `e1 = t[(bits >> n1) & 4095]`; returns
/// `e1 + (n1 as u32)` so the narrow sum is also read whole.
const CHAIN: &str = "function %f(i64, i64, i32) -> i32 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i32):
    v3 = ushr v0, v2
    v4 = iconst.i64 4095
    v5 = band v3, v4
    v20 = iconst.i64 2
    v6 = ishl v5, v20
    v7 = iadd v1, v6
    v8 = load.i32 notrap v7
    v9 = ireduce.i8 v8
    v10 = ireduce.i8 v2
    v11 = iadd v9, v10
    v12 = ushr v0, v11
    v13 = band v12, v4
    v14 = ishl v13, v20
    v15 = iadd v1, v14
    v16 = load.i32 notrap v15
    v17 = uextend.i32 v11
    v18 = iadd v16, v17
    return v18
}";

fn chain_model(bits: u64, t: &[u32], n: u32) -> u32 {
    let e0 = t[((bits >> (n & 63)) & 4095) as usize];
    let n1 = (e0 as u8).wrapping_add(n as u8);
    let e1 = t[((bits >> (n1 & 63)) & 4095) as usize];
    e1.wrapping_add(n1 as u32)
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

#[test]
fn chain_add_reads_the_wide_registers() {
    let (_, asm) = compile(CHAIN);
    // The `uextend` of the narrow sum folds into the last add (`UXTB`).
    assert_eq!(uxt_count(&asm), 0, "{asm}");
}

#[test]
fn chain_runs() {
    let (code, asm) = compile(CHAIN);
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64, *const u32, u32) -> u32 = unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    // Entries whose low byte wraps the 8-bit sum and whose high bits are junk.
    let t: Vec<u32> = (0..4096).map(|_| r.next() as u32).collect();
    for _ in 0..20000 {
        let bits = r.next();
        let n = r.next() as u32;
        assert_eq!(unsafe { f(bits, t.as_ptr(), n) }, chain_model(bits, &t, n), "{asm}");
    }
}

/// `isub.i16` of two `ireduce`s, read whole and as a shift amount.
#[test]
fn sub16_runs() {
    let (code, asm) = compile(
        "function %g(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = ireduce.i16 v1
    v4 = ireduce.i16 v2
    v5 = isub v3, v4
    v6 = ushr v0, v5
    v7 = uextend.i64 v5
    v8 = bxor v6, v7
    return v8
}",
    );
    // Only the `uextend` of the difference (it must stay masked).
    assert_eq!(uxt_count(&asm), 1, "{asm}");
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x1234_5678_9abc_def1);
    for _ in 0..20000 {
        let (x, a, b) = (r.next(), r.next(), r.next());
        let d = (a as u16).wrapping_sub(b as u16);
        let want = (x >> (d & 63)) ^ d as u64;
        assert_eq!(unsafe { f(x, a, b) }, want, "{asm}");
    }
}
