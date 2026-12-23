// PLIRON_UNROLL_EXITS: a constant-trip loop with data-dependent exits is
// unrolled fully, keeping each exit; loop values read past the loop go
// through the exit edges (loop-closed form). Each shape is checked against
// a plain model on many inputs; the output must equal stock rustc's.
use std::hint::black_box;

// httparse's `offsetnz` clz: first non-zero byte of a u64.
#[inline(never)]
fn clz8(x: u64) -> u32 {
    for (i, b) in x.to_ne_bytes().iter().copied().enumerate() {
        if b != 0 {
            return i as u32;
        }
    }
    8
}

#[inline(never)]
fn offsetnz(low: u64, high: u64) -> u32 {
    if low != 0 { clz8(low) } else if high != 0 { 8 + clz8(high) } else { 16 }
}

// Index and a running sum read after the exit.
#[inline(never)]
fn find_sum(a: [u32; 6], k: u32) -> (usize, u32) {
    let mut s = 0u32;
    for i in 0..6 {
        s = s.wrapping_add(a[i]);
        if a[i] == k {
            return (i, s);
        }
    }
    (6, s)
}

// Two exits to different places, a value computed in the loop body read
// at one of them.
#[inline(never)]
fn two_exits(a: &[i16; 5]) -> i32 {
    let mut acc = 0i32;
    for &x in a.iter() {
        let y = x as i32 * 3;
        if y > 100 {
            return y - acc;
        }
        if x < -7 {
            return -1000 + acc;
        }
        acc += y;
    }
    acc
}

// `position` on a fixed array, the result used after a join.
#[inline(never)]
fn pos_join(a: [u8; 7], k: u8) -> u64 {
    let p = a.iter().position(|&b| b == k);
    match p {
        Some(i) => (i as u64) << 8 | u64::from(a[i]),
        None => 0xffff,
    }
}

// Exit from an inner fixed loop inside an outer runtime loop.
#[inline(never)]
fn rows(m: &[[u8; 4]], k: u8) -> usize {
    let mut n = 0;
    for r in m {
        let mut hit = 4;
        for j in 0..4 {
            if r[j] == k {
                hit = j;
                break;
            }
        }
        n = n * 5 + hit;
    }
    n
}

// httparse's shape through `Iterator::next`: the last byte read is
// carried around the loop and read on the exhausted path only.
#[inline(never)]
fn last_or_hit(x: u64) -> (u32, u8) {
    let b = x.to_ne_bytes();
    let mut it = b.iter().copied();
    let mut last = 0u8;
    let mut i = 0u32;
    while let Some(c) = it.next() {
        if c > 0xc0 {
            return (i, c);
        }
        last = c;
        i += 1;
    }
    (100, last)
}

// `PLIRON_UNROLL_EXITMERGE`: the found and the exhausted exits join
// before the carried value is read (httparse's `8 + clz(high)` in
// `offsetnz`, which passes the iterator's last byte on).
#[inline(never)]
fn merge_carried(x: u64) -> u64 {
    let b = x.to_ne_bytes();
    let mut it = b.iter().copied();
    let mut last = 0u8;
    let mut i = 0u32;
    let pos = loop {
        match it.next() {
            None => break 8,
            Some(c) => {
                if c > 0xc0 {
                    break i;
                }
                last = c ^ (i as u8);
                i += 1;
            }
        }
    };
    u64::from(pos) << 8 | u64::from(last)
}

fn m_merge_carried(x: u64) -> u64 {
    let b = x.to_ne_bytes();
    let pos = b.iter().position(|&c| c > 0xc0).unwrap_or(8);
    let last = if pos == 0 { 0 } else { b[pos - 1] ^ (pos as u8 - 1) };
    (pos as u64) << 8 | u64::from(last)
}

// The same through an outer loop, as httparse's
// `match_header_value_vectored` calls `offsetnz`: the found and the
// exhausted exits of `clz(high)` meet in `8 + clz(high)`, and the copied
// iterator's last byte rides on into the outer loop's parameters.
#[inline]
fn clz_s(x: u64) -> u32 {
    for (i, b) in x.to_ne_bytes().iter().copied().enumerate() {
        if b != 0 {
            return i as u32;
        }
    }
    8
}

#[inline]
fn stop16(p: &[u8]) -> usize {
    let mut w = [0u64; 2];
    for k in 0..2 {
        let mut x = 0u64;
        for j in 0..8 {
            let c = p[8 * k + j];
            let ok = c >= b' ' && c != 0x7f || c == b'\t';
            x |= u64::from(!ok as u8) << (8 * j);
        }
        w[k] = x;
    }
    let (low, high) = (w[0], w[1]);
    (if low != 0 { clz_s(low) } else if high != 0 { 8 + clz_s(high) } else { 16 }) as usize
}

#[inline(never)]
fn scan16(mut b: &[u8]) -> usize {
    let mut n = 0;
    while b.len() >= 16 {
        let a = stop16(b);
        n += a;
        b = &b[a..];
        if a != 16 {
            b = &b[1..];
        }
    }
    n
}

fn m_scan16(mut b: &[u8]) -> usize {
    let mut n = 0;
    while b.len() >= 16 {
        let a = b[..16].iter().position(|&c| !(c >= b' ' && c != 0x7f || c == b'\t')).unwrap_or(16);
        n += a;
        b = &b[a..];
        if a != 16 {
            b = &b[1..];
        }
    }
    n
}

fn m_clz8(x: u64) -> u32 {
    let b = x.to_ne_bytes();
    (0..8).find(|&i| b[i] != 0).map_or(8, |i| i as u32)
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

fn main() {
    let mut r = Rng(0x9e3779b97f4a7c15);
    let mut h = 0u64;
    let mut bad = 0u32;
    let mut mix = |v: u64| h = h.rotate_left(5) ^ v.wrapping_mul(0x100000001b3);
    for i in 0..4000u64 {
        // Sparse words: each byte zero with probability 3/4.
        let mut x = 0u64;
        for k in 0..8 {
            if r.next() % 4 == 0 {
                x |= (r.next() & 0xff | 1) << (8 * k);
            }
        }
        if i % 9 == 0 {
            x = 0;
        }
        let c = clz8(black_box(x));
        if c != m_clz8(x) {
            bad += 1;
        }
        mix(u64::from(c));
        let lh = last_or_hit(black_box(x ^ r.next() & 0x8080_8080_8080_8080));
        mix(u64::from(lh.0) << 8 | u64::from(lh.1));
        let xm = x ^ r.next() & 0x8080_8080_8080_8080;
        let mc = merge_carried(black_box(xm));
        if mc != m_merge_carried(xm) {
            bad += 1;
        }
        mix(mc);
        let len = (r.next() % 80) as usize;
        let sb: Vec<u8> = (0..len).map(|_| match r.next() % 24 { 0 => b'\n', 1 => 0x7f, 2 => b'\t', v => b'a' + v as u8 }).collect();
        let sc = scan16(black_box(&sb));
        if sc != m_scan16(&sb) {
            bad += 1;
        }
        mix(sc as u64);
        let y = r.next() & r.next();
        let o = offsetnz(black_box(x), black_box(y));
        let mo = if x != 0 { m_clz8(x) } else if y != 0 { 8 + m_clz8(y) } else { 16 };
        if o != mo {
            bad += 1;
        }
        mix(u64::from(o));
        let mut a = [0u32; 6];
        for v in a.iter_mut() {
            *v = (r.next() % 5) as u32;
        }
        let k = (r.next() % 6) as u32;
        let (fi, fs) = find_sum(black_box(a), black_box(k));
        let mi = a.iter().position(|&v| v == k).unwrap_or(6);
        let ms: u32 = a[..(mi + 1).min(6)].iter().sum();
        if (fi, fs) != (mi, ms) {
            bad += 1;
        }
        mix(fi as u64 ^ u64::from(fs) << 8);
        let mut b = [0i16; 5];
        for v in b.iter_mut() {
            *v = (r.next() % 60) as i16 - 12;
        }
        let t = two_exits(black_box(&b));
        let mut acc = 0i32;
        let mut mt = None;
        for &x in &b {
            let y = x as i32 * 3;
            if y > 100 { mt = Some(y - acc); break; }
            if x < -7 { mt = Some(-1000 + acc); break; }
            acc += y;
        }
        if t != mt.unwrap_or(acc) {
            bad += 1;
        }
        mix(t as u64);
        let mut c7 = [0u8; 7];
        for v in c7.iter_mut() {
            *v = (r.next() % 9) as u8;
        }
        let k = (r.next() % 9) as u8;
        let pj = pos_join(black_box(c7), black_box(k));
        let mp = match c7.iter().position(|&b| b == k) { Some(i) => (i as u64) << 8 | u64::from(c7[i]), None => 0xffff };
        if pj != mp {
            bad += 1;
        }
        mix(pj);
        let nrow = (r.next() % 5) as usize;
        let m: Vec<[u8; 4]> = (0..nrow).map(|_| [(r.next() % 6) as u8, (r.next() % 6) as u8, (r.next() % 6) as u8, (r.next() % 6) as u8]).collect();
        let k = (r.next() % 6) as u8;
        let rw = rows(black_box(&m), black_box(k));
        let mr = m.iter().fold(0, |n, r| n * 5 + r.iter().position(|&b| b == k).unwrap_or(4));
        if rw != mr {
            bad += 1;
        }
        mix(rw as u64);
    }
    println!("checksum {h:016x}");
    println!("mismatches {bad}");
}
