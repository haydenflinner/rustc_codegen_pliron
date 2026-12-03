// r[verify lower.smallmem]
// PLIRON_SMALLMEM=256: constant-size memcpy/memmove/memset in the 129-256
// byte band expand inline instead of calling libc. memmove overlap
// semantics (the expansion loads everything before storing) must hold at
// every size; output is pinned so stock, default and the knob must agree.

use std::hint::black_box;

fn fill(buf: &mut [u8], seed: u8) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(37).wrapping_add(seed);
    }
}

fn checksum(buf: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in buf {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline(never)]
fn cpy(dst: *mut u8, src: *const u8, n: usize) {
    unsafe { core::ptr::copy_nonoverlapping(black_box(src), black_box(dst), n) };
}

#[inline(never)]
fn mv(dst: *mut u8, src: *const u8, n: usize) {
    unsafe { core::ptr::copy(black_box(src), black_box(dst), n) };
}

fn main() {
    let mut acc = 0u64;
    // Non-overlapping copies across the newly-inlined band.
    for n in [129usize, 136, 144, 152, 160, 176, 200, 224, 248, 256] {
        let mut a = vec![0u8; 512];
        let mut b = vec![0u8; 512];
        fill(&mut b, n as u8);
        cpy(a.as_mut_ptr(), b.as_ptr(), n);
        acc ^= checksum(&a[..n]);
    }
    // Overlapping memmove both directions: dst inside (src, src+n) is the
    // case that breaks unless every load precedes every store.
    for n in [129usize, 136, 152, 200, 256] {
        for shift in [1usize, 8, 15, 64] {
            let mut a = vec![0u8; 1024];
            fill(&mut a, (n + shift) as u8);
            let want: Vec<u8> = a[..n].to_vec();
            mv(unsafe { a.as_mut_ptr().add(shift) }, a.as_ptr(), n);
            acc ^= checksum(&a[shift..shift + n]) ^ checksum(&want);
            let mut c = vec![0u8; 1024];
            fill(&mut c, (n ^ shift) as u8);
            let want: Vec<u8> = c[shift..shift + n].to_vec();
            mv(c.as_mut_ptr(), unsafe { c.as_ptr().add(shift) }, n);
            acc ^= checksum(&c[..n]) ^ checksum(&want);
        }
    }
    // memset in the band.
    for n in [129usize, 160, 200, 256] {
        let mut a = vec![0u8; 512];
        unsafe { core::ptr::write_bytes(black_box(a.as_mut_ptr()), 0x5a, n) };
        acc ^= checksum(&a[..n + 1]);
    }
    println!("smallmem {acc}");
}

/// Shape probe for the stanza: a constant 136-byte copy in a leaf.
#[no_mangle]
pub unsafe extern "C" fn smallmem_cp136(d: *mut u8, s: *const u8) {
    core::ptr::copy_nonoverlapping(s, d, 136);
}

/// Above the cap: must stay a call even with the knob on.
#[no_mangle]
pub unsafe extern "C" fn smallmem_cp264(d: *mut u8, s: *const u8) {
    core::ptr::copy_nonoverlapping(s, d, 264);
}
