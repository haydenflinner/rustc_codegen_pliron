//! PLIRON: reference semantics of the aarch64 cryptographic extension ops
//! (`a64_*` CLIF ops), after the ARM ARM pseudocode. Checked against
//! hardware (Apple M-series, 100k random inputs per op) when written.
#![allow(missing_docs)]


// lanes little-endian: [0] is bits 31:0 (or 63:0).
pub type V4 = [u32; 4];
pub type V2 = [u64; 2];
pub type B16 = [u8; 16];

fn ch(x: u32, y: u32, z: u32) -> u32 { ((y ^ z) & x) ^ z }
fn maj(x: u32, y: u32, z: u32) -> u32 { (x & y) | ((x | y) & z) }
fn par(x: u32, y: u32, z: u32) -> u32 { x ^ y ^ z }

fn sha256hash(mut x: V4, mut y: V4, w: V4, part1: bool) -> V4 {
    for e in 0..4 {
        let chs = ch(y[0], y[1], y[2]);
        let mj = maj(x[0], x[1], x[2]);
        let s1 = y[0].rotate_right(6) ^ y[0].rotate_right(11) ^ y[0].rotate_right(25);
        let s0 = x[0].rotate_right(2) ^ x[0].rotate_right(13) ^ x[0].rotate_right(22);
        let t = y[3].wrapping_add(s1).wrapping_add(chs).wrapping_add(w[e]);
        x[3] = t.wrapping_add(x[3]);
        y[3] = t.wrapping_add(s0).wrapping_add(mj);
        let (nx, ny) = ([y[3], x[0], x[1], x[2]], [x[3], y[0], y[1], y[2]]);
        x = nx;
        y = ny;
    }
    if part1 { x } else { y }
}
pub fn sha256h(d: V4, n: V4, m: V4) -> V4 { sha256hash(d, n, m, true) }
pub fn sha256h2(d: V4, n: V4, m: V4) -> V4 { sha256hash(n, d, m, false) }
pub fn sha256su0(d: V4, n: V4) -> V4 {
    let t = [d[1], d[2], d[3], n[0]];
    let mut r = [0; 4];
    for e in 0..4 {
        let x = t[e];
        r[e] = (x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3)).wrapping_add(d[e]);
    }
    r
}
pub fn sha256su1(d: V4, n: V4, m: V4) -> V4 {
    let t0 = [n[1], n[2], n[3], m[0]];
    let s1 = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
    let mut r = [0; 4];
    r[0] = s1(m[2]).wrapping_add(d[0]).wrapping_add(t0[0]);
    r[1] = s1(m[3]).wrapping_add(d[1]).wrapping_add(t0[1]);
    r[2] = s1(r[0]).wrapping_add(d[2]).wrapping_add(t0[2]);
    r[3] = s1(r[1]).wrapping_add(d[3]).wrapping_add(t0[3]);
    r
}
fn sha1hash(mut x: V4, mut y: u32, w: V4, f: fn(u32, u32, u32) -> u32) -> V4 {
    for e in 0..4 {
        let t = f(x[1], x[2], x[3]);
        y = y.wrapping_add(x[0].rotate_left(5)).wrapping_add(t).wrapping_add(w[e]);
        x[1] = x[1].rotate_left(30);
        let nx = [y, x[0], x[1], x[2]];
        y = x[3];
        x = nx;
    }
    x
}
pub fn sha1c(d: V4, e: u32, m: V4) -> V4 { sha1hash(d, e, m, ch) }
pub fn sha1p(d: V4, e: u32, m: V4) -> V4 { sha1hash(d, e, m, par) }
pub fn sha1m(d: V4, e: u32, m: V4) -> V4 { sha1hash(d, e, m, maj) }
pub fn sha1h(e: u32) -> u32 { e.rotate_left(30) }
pub fn sha1su0(d: V4, n: V4, m: V4) -> V4 {
    let t = [d[2], d[3], n[0], n[1]];
    [t[0] ^ d[0] ^ m[0], t[1] ^ d[1] ^ m[1], t[2] ^ d[2] ^ m[2], t[3] ^ d[3] ^ m[3]]
}
pub fn sha1su1(d: V4, n: V4) -> V4 {
    let t = [d[0] ^ n[1], d[1] ^ n[2], d[2] ^ n[3], d[3]];
    [t[0].rotate_left(1), t[1].rotate_left(1), t[2].rotate_left(1), t[3].rotate_left(1) ^ t[0].rotate_left(2)]
}
pub fn sha512h(w: V2, x: V2, y: V2) -> V2 {
    let s1 = |v: u64| v.rotate_right(14) ^ v.rotate_right(18) ^ v.rotate_right(41);
    let mut hi = (y[1] & x[0]) ^ (!y[1] & x[1]);
    hi = hi.wrapping_add(s1(y[1])).wrapping_add(w[1]);
    let tmp = hi.wrapping_add(y[0]);
    let mut lo = (tmp & y[1]) ^ (!tmp & x[0]);
    lo = lo.wrapping_add(s1(tmp)).wrapping_add(w[0]);
    [lo, hi]
}
pub fn sha512h2(w: V2, x: V2, y: V2) -> V2 {
    let s0 = |v: u64| v.rotate_right(28) ^ v.rotate_right(34) ^ v.rotate_right(39);
    let mut hi = (x[0] & y[1]) ^ (x[0] & y[0]) ^ (y[1] & y[0]);
    hi = hi.wrapping_add(s0(y[0])).wrapping_add(w[1]);
    let mut lo = (hi & y[0]) ^ (hi & y[1]) ^ (y[1] & y[0]);
    lo = lo.wrapping_add(s0(hi)).wrapping_add(w[0]);
    [lo, hi]
}
pub fn sha512su0(w: V2, x: V2) -> V2 {
    let s0 = |v: u64| v.rotate_right(1) ^ v.rotate_right(8) ^ (v >> 7);
    [w[0].wrapping_add(s0(w[1])), w[1].wrapping_add(s0(x[0]))]
}
pub fn sha512su1(w: V2, x: V2, y: V2) -> V2 {
    let s1 = |v: u64| v.rotate_right(19) ^ v.rotate_right(61) ^ (v >> 6);
    [w[0].wrapping_add(s1(x[0])).wrapping_add(y[0]), w[1].wrapping_add(s1(x[1])).wrapping_add(y[1])]
}
// AES
fn sbox() -> ([u8; 256], [u8; 256]) {
    let mut s = [0u8; 256];
    let mut inv = [0u8; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        // p * 3
        p = p ^ (p << 1) ^ if p & 0x80 != 0 { 0x1b } else { 0 };
        // q / 3
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 { q ^= 0x09; }
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        s[p as usize] = x;
        if p == 1 { break; }
    }
    s[0] = 0x63;
    for i in 0..256 { inv[s[i] as usize] = i as u8; }
    (s, inv)
}
fn xt(b: u8) -> u8 { (b << 1) ^ if b & 0x80 != 0 { 0x1b } else { 0 } }
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 { if b & 1 != 0 { r ^= a; } a = xt(a); b >>= 1; }
    r
}
// State byte i is column i/4, row i%4. ShiftRows: out[c*4+r] = in[((c+r)%4)*4+r].
pub fn aese(d: B16, k: B16) -> B16 {
    let (s, _) = sbox();
    let x: [u8; 16] = core::array::from_fn(|i| d[i] ^ k[i]);
    let mut o = [0u8; 16];
    for c in 0..4 { for r in 0..4 { o[c * 4 + r] = s[x[((c + r) % 4) * 4 + r] as usize]; } }
    o
}
pub fn aesd(d: B16, k: B16) -> B16 {
    let (_, inv) = sbox();
    let x: [u8; 16] = core::array::from_fn(|i| d[i] ^ k[i]);
    let mut o = [0u8; 16];
    for c in 0..4 { for r in 0..4 { o[((c + r) % 4) * 4 + r] = inv[x[c * 4 + r] as usize]; } }
    o
}
fn mix(d: B16, m: [u8; 4]) -> B16 {
    let mut o = [0u8; 16];
    for c in 0..4 {
        for r in 0..4 {
            let mut v = 0;
            for k in 0..4 { v ^= gmul(m[(k + 4 - r) % 4], d[c * 4 + k]); }
            o[c * 4 + r] = v;
        }
    }
    o
}
pub fn aesmc(d: B16) -> B16 { mix(d, [2, 3, 1, 1]) }
pub fn aesimc(d: B16) -> B16 { mix(d, [14, 11, 13, 9]) }
pub fn pmull64(a: u64, b: u64) -> u128 {
    let mut r = 0u128;
    for i in 0..64 { if (b >> i) & 1 == 1 { r ^= (a as u128) << i; } }
    r
}

pub fn v4(b: &[u8; 16]) -> V4 {
    core::array::from_fn(|i| u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap()))
}
pub fn v2(b: &[u8; 16]) -> V2 {
    core::array::from_fn(|i| u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap()))
}
pub fn from4(v: V4) -> [u8; 16] {
    let mut o = [0u8; 16];
    for i in 0..4 {
        o[4 * i..4 * i + 4].copy_from_slice(&v[i].to_le_bytes());
    }
    o
}
pub fn from2(v: V2) -> [u8; 16] {
    let mut o = [0u8; 16];
    for i in 0..2 {
        o[8 * i..8 * i + 8].copy_from_slice(&v[i].to_le_bytes());
    }
    o
}
