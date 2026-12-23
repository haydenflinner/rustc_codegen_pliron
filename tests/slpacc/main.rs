// Loop-carried lane accumulators (`PLIRON_SLP_ACC`): four (or two) scalar
// sums of adjacent loads times a shared weight, image's `horizontal_sample`
// and `filter_symmetric_row` shapes, plus integer and f64 pairs. Each kernel
// is checked against a model written without the lane structure.
use std::hint::black_box;

#[inline(never)]
fn hsample(img: &[f32], width: usize, ws: &[f32], left: usize, y: usize) -> [f32; 4] {
    let mut t = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (i, w) in ws.iter().enumerate() {
        let idx = (y * width + left + i) * 4;
        let p = &img[idx..idx + 4];
        t.0 += p[0] * w;
        t.1 += p[1] * w;
        t.2 += p[2] * w;
        t.3 += p[3] * w;
    }
    [t.0, t.1, t.2, t.3]
}

#[inline(never)]
fn hsample_model(img: &[f32], width: usize, ws: &[f32], left: usize, y: usize) -> [f32; 4] {
    let mut out = [0.0f32; 4];
    for c in 0..4 {
        let mut s = 0.0f32;
        for i in 0..ws.len() {
            s += black_box(img[(y * width + left + i) * 4 + c]) * ws[i];
        }
        out[c] = s;
    }
    out
}

#[inline(never)]
fn symrow(src: &[f32], kernel: &[f32]) -> [f32; 4] {
    let length = kernel.len();
    let half = length / 2;
    let hc = kernel[half];
    let chunk = &src[half * 4..half * 4 + 4];
    let mut k0 = chunk[0] * hc;
    let mut k1 = chunk[1] * hc;
    let mut k2 = chunk[2] * hc;
    let mut k3 = chunk[3] * hc;
    for (i, &c) in kernel.iter().take(half).enumerate() {
        let o = length - i - 1;
        let fw = &src[i * 4..i * 4 + 4];
        let bw = &src[o * 4..o * 4 + 4];
        k0 = (fw[0] + bw[0]).mul_add(c, k0);
        k1 = (fw[1] + bw[1]).mul_add(c, k1);
        k2 = (fw[2] + bw[2]).mul_add(c, k2);
        k3 = (fw[3] + bw[3]).mul_add(c, k3);
    }
    [k0, k1, k2, k3]
}

#[inline(never)]
fn symrow_model(src: &[f32], kernel: &[f32]) -> [f32; 4] {
    let length = kernel.len();
    let half = length / 2;
    let mut out = [0.0f32; 4];
    for c in 0..4 {
        let mut k = src[half * 4 + c] * kernel[half];
        for i in 0..half {
            let o = length - i - 1;
            k = (black_box(src[i * 4 + c]) + src[o * 4 + c]).mul_add(kernel[i], k);
        }
        out[c] = k;
    }
    out
}

#[inline(never)]
fn isum(px: &[u32], n: usize) -> [u32; 4] {
    let (mut a, mut b, mut c, mut d) = (1u32, 2u32, 3u32, 4u32);
    for i in 0..n {
        let p = &px[i * 4..i * 4 + 4];
        a = a.wrapping_add(p[0]);
        b = b.wrapping_add(p[1]);
        c = c.wrapping_add(p[2]);
        d = d.wrapping_add(p[3]);
        if a == 0x1234_5678 {
            break;
        }
    }
    [a, b, c, d]
}

#[inline(never)]
fn isum_model(px: &[u32], n: usize) -> [u32; 4] {
    let mut s = [1u32, 2, 3, 4];
    for i in 0..n {
        for c in 0..4 {
            s[c] = s[c].wrapping_add(black_box(px[i * 4 + c]));
        }
        if s[0] == 0x1234_5678 {
            break;
        }
    }
    s
}

#[inline(never)]
fn cdot(a: &[f64], b: &[f64]) -> (f64, f64) {
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (x, y) in a.chunks_exact(2).zip(b.chunks_exact(2)) {
        re += x[0] * y[0];
        im += x[1] * y[1];
    }
    (re, im)
}

#[inline(never)]
fn cdot_model(a: &[f64], b: &[f64]) -> (f64, f64) {
    let n = a.len().min(b.len()) / 2;
    let mut re = 0.0;
    let mut im = 0.0;
    for i in 0..n {
        re += black_box(a[2 * i]) * b[2 * i];
    }
    for i in 0..n {
        im += black_box(a[2 * i + 1]) * b[2 * i + 1];
    }
    (re, im)
}

// Sixteen accumulators in one loop, four groups of four (image's
// `filter_symmetric_column` over a 16-float row), with the sums stored past
// the loop: the second group takes params the first one re-created.
#[inline(never)]
fn col16(src: &[f32], stride: usize, ws: &[f32], out: &mut [f32; 16]) {
    let mut acc = [0.0f32; 16];
    let [mut a0, mut a1, mut a2, mut a3, mut a4, mut a5, mut a6, mut a7, mut a8, mut a9, mut a10, mut a11, mut a12, mut a13, mut a14, mut a15] =
        acc;
    for (r, &w) in ws.iter().enumerate() {
        let p = &src[r * stride..r * stride + 16];
        a0 += p[0] * w;
        a1 += p[1] * w;
        a2 += p[2] * w;
        a3 += p[3] * w;
        a4 += p[4] * w;
        a5 += p[5] * w;
        a6 += p[6] * w;
        a7 += p[7] * w;
        a8 += p[8] * w;
        a9 += p[9] * w;
        a10 += p[10] * w;
        a11 += p[11] * w;
        a12 += p[12] * w;
        a13 += p[13] * w;
        a14 += p[14] * w;
        a15 += p[15] * w;
    }
    acc = [a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, a10, a11, a12, a13, a14, a15];
    *out = acc;
}

#[inline(never)]
fn col16_model(src: &[f32], stride: usize, ws: &[f32], out: &mut [f32; 16]) {
    for c in 0..16 {
        let mut s = 0.0f32;
        for r in 0..ws.len() {
            s += black_box(src[r * stride + c]) * ws[r];
        }
        out[c] = s;
    }
}

fn main() {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut h = 0u64;
    let mut bad = 0;
    let mut mix = |x: u64| h = (h ^ x).wrapping_mul(0x100_0000_01b3);
    for round in 0..200 {
        let width = 1 + (rnd() % 40) as usize;
        let height = 1 + (rnd() % 5) as usize;
        let img: Vec<f32> = (0..width * height * 4).map(|_| (rnd() % 1000) as f32 / 7.0 - 50.0).collect();
        let left = (rnd() as usize) % width;
        let n = (rnd() as usize) % (width - left + 1);
        let ws: Vec<f32> = (0..n).map(|_| (rnd() % 100) as f32 / 13.0).collect();
        let y = (rnd() as usize) % height;
        let a = hsample(&img, width, &ws, left, y);
        let b = hsample_model(&img, width, &ws, left, y);
        if a.map(f32::to_bits) != b.map(f32::to_bits) {
            bad += 1;
        }
        a.iter().for_each(|v| mix(v.to_bits() as u64));

        let klen = 1 + 2 * ((rnd() % 7) as usize);
        let kernel: Vec<f32> = (0..klen).map(|_| (rnd() % 100) as f32 / 31.0).collect();
        let src: Vec<f32> = (0..klen * 4).map(|_| (rnd() % 1000) as f32 / 3.0).collect();
        let a = symrow(&src, &kernel);
        let b = symrow_model(&src, &kernel);
        if a.map(f32::to_bits) != b.map(f32::to_bits) {
            bad += 1;
        }
        a.iter().for_each(|v| mix(v.to_bits() as u64));

        let n = (rnd() % 30) as usize;
        let mut px: Vec<u32> = (0..n * 4).map(|_| rnd() as u32).collect();
        if round % 7 == 3 && n > 2 {
            // Steer the early exit: lane 0 hits the break value at trip 1.
            px[4] = 0x1234_5678u32.wrapping_sub(1).wrapping_sub(px[0]);
        }
        let a = isum(&px, n);
        let b = isum_model(&px, n);
        if a != b {
            bad += 1;
        }
        a.iter().for_each(|&v| mix(v as u64));

        let n = (rnd() % 20) as usize;
        let xa: Vec<f64> = (0..2 * n + (round & 1)).map(|_| (rnd() % 1000) as f64 / 9.0).collect();
        let xb: Vec<f64> = (0..2 * n).map(|_| (rnd() % 1000) as f64 / 11.0).collect();
        let a = cdot(&xa, &xb);
        let b = cdot_model(&xa, &xb);
        if (a.0.to_bits(), a.1.to_bits()) != (b.0.to_bits(), b.1.to_bits()) {
            bad += 1;
        }
        mix(a.0.to_bits());
        mix(a.1.to_bits());

        let rows = (rnd() % 9) as usize;
        let stride = 16 + (rnd() % 5) as usize;
        let src: Vec<f32> = (0..rows * stride + 16).map(|_| (rnd() % 1000) as f32 / 5.0 - 90.0).collect();
        let ws: Vec<f32> = (0..rows).map(|_| (rnd() % 100) as f32 / 17.0).collect();
        let (mut a, mut b) = ([0.0f32; 16], [0.0f32; 16]);
        col16(&src, stride, &ws, &mut a);
        col16_model(&src, stride, &ws, &mut b);
        if a.map(f32::to_bits) != b.map(f32::to_bits) {
            bad += 1;
        }
        a.iter().for_each(|v| mix(v.to_bits() as u64));
    }
    println!("checksum {h:016x}");
    println!("mismatches {bad}");
}
