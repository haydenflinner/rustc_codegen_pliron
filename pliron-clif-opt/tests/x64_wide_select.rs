//! x86-64: `select` of a 256/512-bit vector on a *scalar* condition.
//!
//! The vendored wide-vector `select` rules (`lower.isle`, 256 bits under AVX
//! and AVX2, 512 bits) are mask blends: `(c Xmm c)`. They took any `select`
//! of that width, and a scalar `i8` condition (a GPR) panicked "cannot
//! construct Xmm from register vN with register class Int". clifpeep makes
//! the shape from `load (select c, p, q)` in matrixmultiply's AVX sgemm
//! kernel (nushell via polars, rapier). A scalar condition now goes to
//! `lower_select`'s cmove. The 256-bit legs run the code on the host
//! (AVX2 machine); the 512-bit one is compiled only.

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use core::sync::atomic::Ordering;
use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::x64::WIDE_VECTOR_BITS;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;

static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SEL256: &str = "
function %f(i64, i64, i64, i8) system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i8):
    v4 = load.f32x8 notrap v0
    v5 = load.f32x8 notrap v1
    v6 = select v3, v4, v5
    v7 = select v3, v5, v4
    v8 = fadd v6, v6
    v9 = fsub v8, v7
    store notrap v9, v2
    return
}";

const SEL512: &str = "
function %f(i64, i64, i64, i8) system_v {
block0(v0: i64, v1: i64, v2: i64, v3: i8):
    v4 = load.f32x16 notrap v0
    v5 = load.f32x16 notrap v1
    v6 = select v3, v4, v5
    v7 = fadd v6, v5
    store notrap v7, v2
    return
}";

fn compile(clif: &str, flags: &[&str], wide: u32) -> Vec<u8> {
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let mut ib = cranelift_codegen::isa::lookup_by_name("x86_64").unwrap();
    for f in flags {
        ib.enable(f).unwrap();
    }
    let isa = ib.finish(settings::Flags::new(b)).unwrap();
    let f: Function = cranelift_reader::parse_functions(clif).unwrap().remove(0);
    let mut ctx = Context::for_function(f);
    WIDE_VECTOR_BITS.store(wide, Ordering::Relaxed);
    let r = ctx.compile(&*isa, &mut ControlPlane::default()).map(|c| c.code_buffer().to_vec());
    WIDE_VECTOR_BITS.store(128, Ordering::Relaxed);
    r.unwrap_or_else(|e| panic!("compile failed: {e:?}"))
}

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

fn run256(code: &[u8], a: &[f32; 8], b: &[f32; 8], c: i8) -> [f32; 8] {
    const PROT_RWX: i32 = 1 | 2 | 4;
    const MAP_PRIVATE_ANON: i32 = 0x02 | 0x20;
    let len = code.len().next_multiple_of(4096);
    let mut out = [0f32; 8];
    unsafe {
        let p = mmap(std::ptr::null_mut(), len, PROT_RWX, MAP_PRIVATE_ANON, -1, 0);
        assert!(!p.is_null() && p as isize != -1, "mmap failed");
        std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
        let f: extern "sysv64" fn(*const f32, *const f32, *mut f32, i8) = std::mem::transmute(p);
        f(a.as_ptr(), b.as_ptr(), out.as_mut_ptr(), c);
        munmap(p, len);
    }
    out
}

#[test]
fn wide_select_on_a_scalar_condition_is_a_cmove() {
    let _g = LOCK.lock().unwrap();
    let a: [f32; 8] = core::array::from_fn(|i| i as f32 * 1.5 + 0.25);
    let b: [f32; 8] = core::array::from_fn(|i| 100.0 - i as f32 * 3.0);
    for flags in [&["has_avx", "has_fma"][..], &["has_avx", "has_avx2", "has_fma"][..]] {
        let code = compile(SEL256, flags, 256);
        if !std::arch::is_x86_feature_detected!("avx2") {
            continue;
        }
        for c in [0i8, 1, -1] {
            let (x, y) = if c != 0 { (a, b) } else { (b, a) };
            let want: [f32; 8] = core::array::from_fn(|i| (x[i] + x[i]) - y[i]);
            assert_eq!(run256(&code, &a, &b, c), want, "flags {flags:?}, c = {c}");
        }
    }
    compile(SEL512, &["has_avx", "has_avx2", "has_fma", "has_avx512f"], 512);
}
