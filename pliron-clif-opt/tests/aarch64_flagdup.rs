//! aarch64 `PLIRON_A64_FLAGDUP=1`: FLAGDUP (the emit-time elision of a
//! compare whose flags are still live, `vcode.rs`) was x64-only. A `cset`
//! and a `csel` on one `icmp` are lowered with a `cmp` each; driftsort's
//! `bidirectional_merge` ran six compares a trip where LLVM runs two. The
//! merge step below must keep one `cmp`, and runs. The other cases put
//! what must stop the elision between two equal compares (a flag write, a
//! redefined operand register) and check the results.

#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

fn compile(clif: &str) -> (Vec<u8>, String) {
    unsafe { std::env::set_var("PLIRON_A64_FLAGDUP", "1") };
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

/// Flag-only compares in the emitted code (`subs xzr`/`cmp`).
fn cmp_count(asm: &str) -> usize {
    asm.lines()
        .filter(|l| {
            let mut w = l.split_whitespace();
            match w.next() {
                Some("cmp") => true,
                Some("subs") => w.next().is_some_and(|d| d.starts_with("xzr") || d.starts_with("wzr")),
                _ => false,
            }
        })
        .count()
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

#[repr(C)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Pair(u64, u64);

/// One step of `merge_up` on 16-byte elements keyed by the word at +8:
/// copy the smaller head to `dst`, advance that side's pointer.
const MERGE: &str = "function %m(i64, i64, i64) -> i64, i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i64 notrap v1+8
    v4 = load.i64 notrap v0+8
    v5 = icmp slt v3, v4
    v6 = select v5, v1, v0
    v7 = load.i8x16 notrap v6
    store notrap v7, v2
    v8 = uextend.i64 v5
    v20 = iconst.i64 4
    v9 = ishl v8, v20
    v10 = iadd v1, v9
    v11 = icmp sge v3, v4
    v12 = uextend.i64 v11
    v13 = ishl v12, v20
    v14 = iadd v0, v13
    return v14, v10
}";

#[test]
fn merge_step_compares_once() {
    let (_, asm) = compile(MERGE);
    assert_eq!(cmp_count(&asm), 1, "{asm}");
}

#[test]
fn merge_step_runs() {
    let (code, asm) = compile(MERGE);
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(*const u64, *const u64, *mut u64) -> Pair =
        unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20000 {
        let l = [r.next(), (r.next() % 7).wrapping_sub(3)];
        let rt = [r.next(), (r.next() % 7).wrapping_sub(3)];
        let mut d = [0u64; 2];
        let p = unsafe { f(l.as_ptr(), rt.as_ptr(), d.as_mut_ptr()) };
        let less = (rt[1] as i64) < (l[1] as i64);
        assert_eq!(d, if less { rt } else { l }, "{asm}");
        let (lp, rp) = (l.as_ptr() as u64, rt.as_ptr() as u64);
        assert_eq!(p, Pair(lp + if less { 0 } else { 16 }, rp + if less { 16 } else { 0 }), "{asm}");
    }
}

/// A flag write (`adds` of an overflow check) between two equal compares:
/// the second must be emitted.
#[test]
fn a_flag_write_between_keeps_the_compare() {
    let (code, asm) = compile(
        "function %g(i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp ult v0, v1
    v4 = select v3, v2, v1
    v5, v6 = uadd_overflow v2, v0
    v7 = select v6, v5, v4
    v8 = icmp ult v0, v1
    v9 = select v8, v7, v0
    return v9
}",
    );
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x1234_5678_9abc_def1);
    for i in 0..20000 {
        let (a, b, c) = (r.next() >> (i % 3), r.next() >> (i % 5), r.next());
        let v4 = if a < b { c } else { b };
        let (v5, o) = c.overflowing_add(a);
        let v7 = if o { v5 } else { v4 };
        let want = if a < b { v7 } else { a };
        assert_eq!(unsafe { f(a, b, c) }, want, "{asm}");
    }
}

/// Equal compare forms over a value whose register is reused: a dead
/// operand's register may hold the next value, and the second compare
/// then reads other contents under the same register names.
#[test]
fn a_redefined_operand_keeps_the_compare() {
    let (code, asm) = compile(
        "function %h(i64, i64, i64, i64) -> i64 apple_aarch64 {
block0(v0: i64, v1: i64, v2: i64, v3: i64):
    v4 = icmp slt v0, v1
    v5 = select v4, v2, v3
    v6 = iadd v0, v2
    v7 = icmp slt v6, v1
    v8 = select v7, v5, v1
    v9 = iadd v8, v6
    v10 = icmp slt v9, v1
    v11 = select v10, v9, v5
    return v11
}",
    );
    let j = Jit::new(&code);
    let f: unsafe extern "C" fn(i64, i64, i64, i64) -> i64 = unsafe { std::mem::transmute(j.0) };
    let mut r = Rng(0x0dd_ba11_cafe_f00d);
    for _ in 0..20000 {
        let (a, b, c, d) = (
            (r.next() % 9) as i64 - 4,
            (r.next() % 9) as i64 - 4,
            (r.next() % 9) as i64 - 4,
            (r.next() % 9) as i64 - 4,
        );
        let v5 = if a < b { c } else { d };
        let v6 = a.wrapping_add(c);
        let v8 = if v6 < b { v5 } else { b };
        let v9 = v8.wrapping_add(v6);
        let want = if v9 < b { v9 } else { v5 };
        assert_eq!(unsafe { f(a, b, c, d) }, want, "{asm}");
    }
}
