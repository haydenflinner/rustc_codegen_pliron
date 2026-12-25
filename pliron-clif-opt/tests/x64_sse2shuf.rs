//! x86-64 `PLIRON_X64_SSE2SHUF` (default on) on the baseline target (no SSSE3): a byte
//! reverse `shuffle` (loopvec's `slice::reverse`) lowers as LLVM's SSE2
//! unpack / `pshufd; pshuflw; pshufhw` / `packuswb` form instead of two
//! calls of the software `pshufb` helper (a 16-bit lane reverse is its
//! word step alone), and another one-source shuffle
//! makes one such call, not two and a `por`. Each reverse shape is compiled,
//! checked for no call, and run on bytes against the reversed input.

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::settings::{self, Configurable};
use std::ffi::c_void;
use std::str::FromStr;

fn compile(clif: &str) -> (Vec<u8>, String) {
    // SAFETY: every test in this binary sets the same value before compiling.
    unsafe { std::env::set_var("PLIRON_X64_SSE2SHUF", "1") };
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
    fn call(&self, a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
        let mut out = [0u8; 16];
        let f: extern "sysv64" fn(*const u8, *const u8, *mut u8) = unsafe { std::mem::transmute(self.0) };
        f(a.as_ptr(), b.as_ptr(), out.as_mut_ptr());
        out
    }
}
impl Drop for Jit {
    fn drop(&mut self) {
        unsafe { munmap(self.0, self.1) };
    }
}

/// `out = shuffle x, y, mask` with `x` and `y` loaded from the first two
/// pointers (`same`: both operands are `x`).
fn shape(mask: &[u8; 16], same: bool) -> String {
    let m: Vec<String> = mask.iter().map(|b| b.to_string()).collect();
    let y = if same { "v3" } else { "v4" };
    format!(
        "
function %f(i64, i64, i64) system_v {{
block0(v0: i64, v1: i64, v2: i64):
    v3 = load.i8x16 notrap v0
    v4 = load.i8x16 notrap v1
    v5 = shuffle v3, {y}, [{}]
    store notrap v5, v2
    return
}}",
        m.join(" ")
    )
}

fn calls(asm: &str) -> usize {
    asm.lines().filter(|l| l.split_whitespace().next().is_some_and(|op| op.starts_with("call"))).count()
}

#[test]
fn byte_reverse_is_sse2_unpack_shuffle_pack() {
    let lhs: [u8; 16] = std::array::from_fn(|i| 15 - i as u8);
    let rhs: [u8; 16] = std::array::from_fn(|i| 31 - i as u8);
    let mixed: [u8; 16] = std::array::from_fn(|i| if i % 3 == 0 { 31 - i as u8 } else { 15 - i as u8 });
    let a: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(200));
    let b: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(91) ^ 0x80);
    let rev = |v: &[u8; 16]| -> [u8; 16] { std::array::from_fn(|i| v[15 - i]) };
    for (name, mask, same, want) in [
        ("lhs", &lhs, false, rev(&a)),
        ("rhs", &rhs, false, rev(&b)),
        ("same-lhs", &lhs, true, rev(&a)),
        ("same-rhs", &rhs, true, rev(&a)),
        ("same-mixed", &mixed, true, rev(&a)),
    ] {
        let (code, asm) = compile(&shape(mask, same));
        assert_eq!(calls(&asm), 0, "{name}: a call is left:\n{asm}");
        assert!(asm.contains("packuswb"), "{name}: no packuswb:\n{asm}");
        let jit = Jit::new(&code);
        assert_eq!(jit.call(&a, &b), want, "{name}\n{asm}");
        // Every byte value goes through the word lanes unsaturated.
        let all: [u8; 16] = std::array::from_fn(|i| 255 - i as u8);
        assert_eq!(jit.call(&all, &all), rev(&all), "{name} (high bytes)\n{asm}");
    }
}

#[test]
fn word_reverse_is_sse2_word_shuffles() {
    let w = |i: usize| (14 - 2 * (i / 2) + i % 2) as u8;
    let lhs: [u8; 16] = std::array::from_fn(w);
    let rhs: [u8; 16] = std::array::from_fn(|i| w(i) + 16);
    let mixed: [u8; 16] = std::array::from_fn(|i| if i % 5 == 0 { w(i) + 16 } else { w(i) });
    let a: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(200));
    let b: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_mul(91) ^ 0x80);
    let rev = |v: &[u8; 16]| -> [u8; 16] { std::array::from_fn(|i| v[w(i) as usize]) };
    for (name, mask, same, want) in [
        ("lhs", &lhs, false, rev(&a)),
        ("rhs", &rhs, false, rev(&b)),
        ("same-mixed", &mixed, true, rev(&a)),
    ] {
        let (code, asm) = compile(&shape(mask, same));
        assert_eq!(calls(&asm), 0, "{name}: a call is left:\n{asm}");
        assert!(asm.contains("pshufhw") && !asm.contains("packuswb"), "{name}: not the word form:\n{asm}");
        let jit = Jit::new(&code);
        assert_eq!(jit.call(&a, &b), want, "{name}\n{asm}");
    }
}

#[test]
fn one_source_shuffle_is_one_software_pshufb() {
    // Not a reverse: the generic path, one helper call per one-source shuffle.
    let perm: [u8; 16] = [3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8, 9, 7, 9, 3];
    let (_, asm) = compile(&shape(&perm, false));
    assert_eq!(calls(&asm), 1, "lhs-only:\n{asm}");
    let (_, asm) = compile(&shape(&perm, true));
    assert_eq!(calls(&asm), 1, "same:\n{asm}");
    let perm2: [u8; 16] = std::array::from_fn(|i| perm[i] + 16);
    let (_, asm) = compile(&shape(&perm2, false));
    assert_eq!(calls(&asm), 1, "rhs-only:\n{asm}");
}
