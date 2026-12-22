//! x86-64 `PLIRON_X64_SELCARRY=1`: `select (icmp uCC a, b), x, x + 1` and
//! `select c, x + 1, x` lower as `cmp; sbb`/`adc` on `x` (`BinaryHeap`'s
//! sift-down `child += (l <= r) as usize`, LLVM's `cmp; sbb $-1`). Every
//! shape is compiled, checked for the carry form, and run on a grid of
//! inputs against the select it replaces.

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;
use std::str::FromStr;

fn compile(clif: &str) -> (Vec<u8>, String) {
    // SAFETY: every test in this binary sets the same value before compiling.
    unsafe { std::env::set_var("PLIRON_X64_SELCARRY", "1") };
    let mut b = settings::builder();
    b.set("opt_level", "speed").unwrap();
    let t = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
    let isa = cranelift_codegen::isa::lookup(t).unwrap().finish(settings::Flags::new(b)).unwrap();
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
}

struct Jit(*mut c_void, usize);
impl Jit {
    fn new(code: &[u8]) -> Jit {
        const PROT_RWX: i32 = 1 | 2 | 4;
        const MAP_PRIVATE_ANON: i32 = 0x02 | 0x20;
        let len = code.len().next_multiple_of(4096);
        unsafe {
            let p = mmap(std::ptr::null_mut(), len, PROT_RWX, MAP_PRIVATE_ANON, -1, 0);
            assert!(!p.is_null() && p as isize != -1, "mmap failed");
            std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
            Jit(p, len)
        }
    }
    fn call(&self, a: u32, b: u32, x: i64) -> i64 {
        let f: extern "sysv64" fn(u32, u32, i64) -> i64 = unsafe { std::mem::transmute(self.0) };
        f(a, b, x)
    }
}
impl Drop for Jit {
    fn drop(&mut self) {
        unsafe { munmap(self.0, self.1) };
    }
}

fn holds(cc: &str, a: u32, b: u32) -> bool {
    match cc {
        "ult" => a < b,
        "ugt" => a > b,
        "ule" => a <= b,
        "uge" => a >= b,
        _ => unreachable!(),
    }
}

/// `succ_first`: the select's true arm is the successor. `based`: the arms
/// are `x + 7` and `x + 8` (a heap's `2i + 1` / `2i + 2`), not `x` and
/// `x + 1`.
fn shape(cc: &str, succ_first: bool, based: bool) -> String {
    let (lo, hi) = if based { ("v6", "v7") } else { ("v2", "v5") };
    let arms = if succ_first { format!("{hi}, {lo}") } else { format!("{lo}, {hi}") };
    format!(
        "
function %f(i32, i32, i64) -> i64 system_v {{
block0(v0: i32, v1: i32, v2: i64):
    v3 = icmp {cc} v0, v1
    v4 = iconst.i64 1
    v5 = iadd v2, v4
    v8 = iconst.i64 7
    v6 = iadd v2, v8
    v9 = iconst.i64 8
    v7 = iadd v2, v9
    v10 = select v3, {arms}
    return v10
}}"
    )
}

#[test]
fn select_of_successor_is_a_carry_add() {
    let vals: [u32; 7] = [0, 1, 2, 0x7fff_ffff, 0x8000_0000, 0xffff_fffe, 0xffff_ffff];
    let xs: [i64; 5] = [0, 1, -1, i64::MAX, i64::MIN];
    for cc in ["ult", "ugt", "ule", "uge"] {
        for succ_first in [false, true] {
            for based in [false, true] {
                let (code, asm) = compile(&shape(cc, succ_first, based));
                let carry = asm.lines().any(|l| {
                    let op = l.split_whitespace().next().unwrap_or("");
                    op.starts_with("adc") || op.starts_with("sbb")
                });
                assert!(carry, "{cc} succ_first={succ_first} based={based}: no adc/sbb:\n{asm}");
                assert!(!asm.contains("cmov"), "{cc} succ_first={succ_first} based={based}: cmov left:\n{asm}");
                let jit = Jit::new(&code);
                for &a in &vals {
                    for &b in &vals {
                        for &x in &xs {
                            let base = if based { x.wrapping_add(7) } else { x };
                            let c = holds(cc, a, b);
                            let want = if c == succ_first { base.wrapping_add(1) } else { base };
                            assert_eq!(
                                jit.call(a, b, x),
                                want,
                                "{cc} succ_first={succ_first} based={based} a={a:#x} b={b:#x} x={x:#x}\n{asm}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn select_of_unrelated_arms_keeps_cmov() {
    // `x + 2` is not a successor: the plain select lowering stays.
    let clif = "
function %f(i32, i32, i64) -> i64 system_v {
block0(v0: i32, v1: i32, v2: i64):
    v3 = icmp ult v0, v1
    v4 = iconst.i64 2
    v5 = iadd v2, v4
    v6 = select v3, v2, v5
    return v6
}";
    let (code, asm) = compile(clif);
    assert!(asm.contains("cmov"), "{asm}");
    let jit = Jit::new(&code);
    assert_eq!(jit.call(1, 2, 10), 10);
    assert_eq!(jit.call(2, 1, 10), 12);
}
