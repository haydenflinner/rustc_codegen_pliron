// PLIRON_A64_UABD: `max(a, b) - min(a, b)` on vector lanes (either `min`
// operand order, unsigned and signed, 8/16/32-bit lanes) and the select form
// loopvec gives `pa.max(pb) - pa.min(pb)` are one `uabd`/`sabd` (png's fpnge
// Paeth filter). Every lane pattern from an LCG plus the extremes; the output
// must equal stock rustc's.
use std::hint::black_box;

#[inline(always)]
fn fpnge(a: u8, b: u8, c: u8) -> u8 {
    let pa = b.max(c) - c.min(b);
    let pb = a.max(c) - c.min(a);
    let pc = if (a < c) == (c < b) { pa.max(pb) - pa.min(pb) } else { 255 };
    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
}

#[inline(never)]
fn paeth(out: &mut [u8], cur: &[u8], a: &[u8], b: &[u8], c: &[u8]) {
    for i in 0..out.len().min(cur.len()).min(a.len()).min(b.len()).min(c.len()) {
        out[i] = cur[i].wrapping_sub(fpnge(a[i], b[i], c[i]));
    }
}

#[inline(never)]
fn absd_u8(out: &mut [u8], a: &[u8], b: &[u8]) {
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = x.max(y) - y.min(x);
    }
}

#[inline(never)]
fn absd_u16(out: &mut [u16], a: &[u16], b: &[u16]) {
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = x.max(y) - x.min(y);
    }
}

#[inline(never)]
fn absd_i32(out: &mut [i32], a: &[i32], b: &[i32]) {
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = x.max(y).wrapping_sub(y.min(x));
    }
}

#[inline(never)]
fn absd_i8(out: &mut [i8], a: &[i8], b: &[i8]) {
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = x.max(y).wrapping_sub(x.min(y));
    }
}

fn main() {
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rnd = move || {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (s >> 24) as u32
    };
    let mut h: u64 = 0xcbf29ce484222325;
    let mut mix = |v: u64| h = (h ^ v).wrapping_mul(0x100000001b3);
    for &n in &[0usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 100, 257, 1000] {
        for round in 0..6 {
            let pick = |r: u32| -> u32 {
                match round {
                    0 => r,
                    1 => if r & 1 == 0 { 0 } else { u32::MAX },
                    2 => 0x80 | (r & 1),
                    _ => r,
                }
            };
            let v8 = |rnd: &mut dyn FnMut() -> u32| (0..n).map(|_| pick(rnd()) as u8).collect::<Vec<u8>>();
            let (a, b, c, cur) = (v8(&mut rnd), v8(&mut rnd), v8(&mut rnd), v8(&mut rnd));
            let mut o = vec![0u8; n];
            paeth(&mut o, black_box(&cur), &a, &b, &c);
            o.iter().for_each(|&x| mix(x as u64));
            absd_u8(&mut o, black_box(&a), &b);
            o.iter().for_each(|&x| mix(x as u64));
            let ai: Vec<i8> = a.iter().map(|&x| x as i8).collect();
            let bi: Vec<i8> = b.iter().map(|&x| x as i8).collect();
            let mut oi = vec![0i8; n];
            absd_i8(&mut oi, black_box(&ai), &bi);
            oi.iter().for_each(|&x| mix(x as u8 as u64));
            let a16: Vec<u16> = (0..n).map(|_| pick(rnd()) as u16).collect();
            let b16: Vec<u16> = (0..n).map(|_| pick(rnd()) as u16).collect();
            let mut o16 = vec![0u16; n];
            absd_u16(&mut o16, black_box(&a16), &b16);
            o16.iter().for_each(|&x| mix(x as u64));
            let a32: Vec<i32> = (0..n).map(|_| pick(rnd()) as i32).collect();
            let b32: Vec<i32> = (0..n).map(|_| pick(rnd()) as i32).collect();
            let mut o32 = vec![0i32; n];
            absd_i32(&mut o32, black_box(&a32), &b32);
            o32.iter().for_each(|&x| mix(x as u32 as u64));
        }
    }
    println!("{h:016x}");
}
