// PLIRON_VEC_LAST: a loop value read past the loop (the last element a map
// loop wrote, the last product, a value carried only to the exit) no longer
// keeps loopvec from converting the loop; the vector loop carries the last
// lane of each group and the scalar epilogue resumes from it. Every length
// 0..=70 plus some long ones, unaligned starts; the output must equal stock
// rustc's.
use std::hint::black_box;

#[inline(never)]
fn map_last(a: &[u32], out: &mut [u32]) -> u32 {
    let mut last = 7;
    for (o, &x) in out.iter_mut().zip(a) {
        let v = x.wrapping_mul(3) ^ 0x55;
        *o = v;
        last = v;
    }
    last
}

#[inline(never)]
fn last_input(a: &[f32], out: &mut [f32], k: f32) -> f32 {
    let mut last = -1.0;
    for i in 0..a.len().min(out.len()) {
        out[i] = a[i] * k + 1.0;
        last = a[i];
    }
    last
}

#[inline(never)]
fn last_u8(a: &[u8], out: &mut [u8]) -> (u8, usize) {
    let mut last = 0u8;
    let n = a.len().min(out.len());
    for i in 0..n {
        let v = a[i].wrapping_add(17) >> 1;
        out[i] = v;
        last = v;
    }
    (last, n)
}

#[inline(never)]
fn sum_and_last(a: &[i32]) -> (i32, i32) {
    let mut s = 0i32;
    let mut last = i32::MIN;
    for &x in a {
        s = s.wrapping_add(x);
        last = x.wrapping_sub(1);
    }
    (s, last)
}

fn main() {
    let mut seed: u64 = 0x1234_5678_9abc_def1;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut h: u64 = 0xcbf29ce484222325;
    let mut mix = |v: u64| h = (h ^ v).wrapping_mul(0x100000001b3);
    let lens: Vec<usize> = (0..=70).chain([127, 128, 129, 255, 256, 257, 1000]).collect();
    for &n in &lens {
        for skew in 0..2 {
            let a32: Vec<u32> = (0..n + skew).map(|_| rnd() as u32).collect();
            let mut o32 = vec![0u32; n + skew];
            mix(map_last(black_box(&a32[skew..]), &mut o32[skew..]) as u64);
            for &x in &o32 {
                mix(x as u64);
            }
            let af: Vec<f32> = (0..n + skew).map(|_| (rnd() % 2000) as f32 / 7.0 - 100.0).collect();
            let mut of = vec![0f32; n + skew];
            mix(last_input(black_box(&af[skew..]), &mut of[skew..], 0.75).to_bits() as u64);
            for &x in &of {
                mix(x.to_bits() as u64);
            }
            let a8: Vec<u8> = (0..n + skew).map(|_| rnd() as u8).collect();
            let mut o8 = vec![0u8; n + skew];
            let (l, m) = last_u8(black_box(&a8[skew..]), &mut o8[skew..]);
            mix(l as u64 ^ (m as u64) << 8);
            for &x in &o8 {
                mix(x as u64);
            }
            let ai: Vec<i32> = (0..n + skew).map(|_| rnd() as i32).collect();
            let (s, l) = sum_and_last(black_box(&ai[skew..]));
            mix(s as u32 as u64 ^ (l as u32 as u64) << 32);
        }
    }
    println!("{h:016x}");
}
