// r[verify lower.memcmpfast]
// Constant-length memcmp/bcmp calls up to 16 bytes lower to inline word
// compares. Every length, equal inputs, a difference at every byte position,
// both orderings, both the exact-sign and zero/nonzero forms, and bcmp's
// contract are pinned. Only the sign of memcmp's result is contractual.

use std::hint::black_box;

unsafe extern "C" {
    fn memcmp(a: *const core::ffi::c_void, b: *const core::ffi::c_void, n: usize) -> i32;
    #[cfg(not(windows))]
    fn bcmp(a: *const core::ffi::c_void, b: *const core::ffi::c_void, n: usize) -> i32;
}

#[cfg(windows)]
unsafe fn bcmp(a: *const core::ffi::c_void, b: *const core::ffi::c_void, n: usize) -> i32 {
    unsafe { memcmp(a, b, n) }
}

macro_rules! cases {
    ($($n:literal: $mf:ident, $bf:ident, $ef:ident;)*) => {$(
        #[inline(never)]
        fn $mf(a: *const u8, b: *const u8) -> i32 {
            unsafe { memcmp(black_box(a).cast(), black_box(b).cast(), $n) }
        }
        #[inline(never)]
        fn $bf(a: *const u8, b: *const u8) -> i32 {
            unsafe { bcmp(black_box(a).cast(), black_box(b).cast(), $n) }
        }
        #[inline(never)]
        fn $ef(a: *const u8, b: *const u8) -> bool {
            unsafe { memcmp(black_box(a).cast(), black_box(b).cast(), $n) == 0 }
        }
    )*};
}

cases! {
    0: mf0, bf0, ef0; 1: mf1, bf1, ef1; 2: mf2, bf2, ef2; 3: mf3, bf3, ef3;
    4: mf4, bf4, ef4; 5: mf5, bf5, ef5; 6: mf6, bf6, ef6; 7: mf7, bf7, ef7;
    8: mf8, bf8, ef8; 9: mf9, bf9, ef9; 10: mf10, bf10, ef10; 11: mf11, bf11, ef11;
    12: mf12, bf12, ef12; 13: mf13, bf13, ef13; 14: mf14, bf14, ef14; 15: mf15, bf15, ef15;
    16: mf16, bf16, ef16;
}

fn sign(x: i32) -> i32 {
    x.signum()
}

fn fill(n: usize, seed: u8) -> [u8; 16] {
    let mut a = [0u8; 16];
    for (i, b) in a.iter_mut().enumerate().take(n) {
        *b = (i as u8).wrapping_mul(37).wrapping_add(seed).rotate_left((i % 7) as u32);
    }
    a
}

fn main() {
    type F = unsafe fn(*const u8, *const u8) -> i32;
    type E = unsafe fn(*const u8, *const u8) -> bool;
    let mfs: [F; 17] = [mf0, mf1, mf2, mf3, mf4, mf5, mf6, mf7, mf8, mf9, mf10, mf11, mf12, mf13, mf14, mf15, mf16];
    let bfs: [F; 17] = [bf0, bf1, bf2, bf3, bf4, bf5, bf6, bf7, bf8, bf9, bf10, bf11, bf12, bf13, bf14, bf15, bf16];
    let efs: [E; 17] = [ef0, ef1, ef2, ef3, ef4, ef5, ef6, ef7, ef8, ef9, ef10, ef11, ef12, ef13, ef14, ef15, ef16];
    let mut acc = 0u64;
    for n in 0..=16usize {
        let a = fill(n, n as u8);
        let b = a;
        let pa = black_box(a.as_ptr());
        let pb = black_box(b.as_ptr());
        unsafe {
            assert_eq!(sign(mfs[n](pa, pb)), 0, "memcmp equal n={n}");
            assert_eq!(bfs[n](pa, pb), 0, "bcmp equal n={n}");
            assert!(efs[n](pa, pb), "memcmp eq form equal n={n}");
        }
        for pos in 0..n {
            for da in [1u8, 255] {
                let mut x = a;
                let y = b;
                x[pos] = x[pos].wrapping_add(da);
                let px = black_box(x.as_ptr());
                let py = black_box(y.as_ptr());
                let want = sign(x[..n].cmp(&y[..n]) as i32);
                unsafe {
                    let got = sign(mfs[n](px, py));
                    assert_eq!(got, want, "memcmp n={n} pos={pos}");
                    assert_eq!(sign(mfs[n](py, px)), -want, "memcmp reverse n={n} pos={pos}");
                    assert_ne!(bfs[n](px, py), 0, "bcmp n={n} pos={pos}");
                    assert!(!efs[n](px, py), "memcmp eq form n={n} pos={pos}");
                    acc = acc.wrapping_mul(131) ^ got as u64 ^ (bfs[n](px, py) != 0) as u64;
                }
            }
        }
    }
    println!("memfastcmp {acc}");
}

/// Shape probes for the stanza: n<=16 must not call libc memcmp.
#[no_mangle]
pub unsafe extern "C" fn memcmpfast16(a: *const u8, b: *const u8) -> i32 {
    unsafe { memcmp(black_box(a).cast(), black_box(b).cast(), 16) }
}

#[no_mangle]
pub unsafe extern "C" fn memcmpfast3(a: *const u8, b: *const u8) -> i32 {
    unsafe { memcmp(black_box(a).cast(), black_box(b).cast(), 3) }
}

/// Above the cap: must stay a call.
#[no_mangle]
pub unsafe extern "C" fn memcmpfast17(a: *const u8, b: *const u8) -> i32 {
    unsafe { memcmp(black_box(a).cast(), black_box(b).cast(), 17) }
}
