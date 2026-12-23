// `PLIRON_A64_FRINTA=1`: `f32::round`/`f64::round` (ties away from zero) as
// aarch64 `frinta`. Checked against a model built from `trunc` (exact: the
// fraction `x - trunc(x)` has no rounding error) over a sweep of f32 bit
// patterns and f64 edge cases, and in an image-style loop that rounds and
// clamps to a byte (`clamp_rgb_luma`).
use std::hint::black_box;

#[inline(never)]
fn r32(x: f32) -> f32 {
    x.round()
}
#[inline(never)]
fn r64(x: f64) -> f64 {
    x.round()
}
fn m32(x: f32) -> f32 {
    let t = black_box(x).trunc();
    if (x - t).abs() >= 0.5 { t + 1.0f32.copysign(x) } else { t }
}
fn m64(x: f64) -> f64 {
    let t = black_box(x).trunc();
    if (x - t).abs() >= 0.5 { t + 1.0f64.copysign(x) } else { t }
}
#[inline(never)]
fn to_bytes(px: &[f32], out: &mut [u8]) {
    for (o, &p) in out.iter_mut().zip(px) {
        *o = (p * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

fn main() {
    let mut h = 0u64;
    let mut bad = 0u64;
    let mut mix = |x: u64| h = (h ^ x).wrapping_mul(0x100_0000_01b3);
    let same32 = |a: f32, b: f32| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
    let same64 = |a: f64, b: f64| a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan());
    let mut bits = 0u32;
    loop {
        let x = f32::from_bits(bits);
        let (a, b) = (r32(x), m32(x));
        if !same32(a, b) {
            bad += 1;
        }
        mix(if a.is_nan() { 1 } else { a.to_bits() as u64 });
        let (n, o) = bits.overflowing_add(65_521);
        if o {
            break;
        }
        bits = n;
    }
    let e32 = [0.5f32, -0.5, 1.5, -1.5, 2.5, 0.49999997, -0.49999997, 8388607.5, 8388608.0,
        16777215.0, -0.0, 0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::MIN_POSITIVE,
        f32::MAX, f32::MIN, 1e-45, 4194303.5, 4194304.5];
    for &x in &e32 {
        let (a, b) = (r32(x), m32(x));
        if !same32(a, b) {
            bad += 1;
        }
        mix(if a.is_nan() { 1 } else { a.to_bits() as u64 });
    }
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..200_000u64 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let x = match i % 4 {
            0 => f64::from_bits(s),
            1 => (s % 100_000) as f64 / 4.0 - 12_500.0,
            2 => (s % 1_000_000_007) as f64 * 0.5 - 2.5e8,
            _ => f64::from_bits((s & 0x800f_ffff_ffff_ffff) | (((1023 + (s >> 52) % 60) as u64) << 52)),
        };
        let (a, b) = (r64(x), m64(x));
        if !same64(a, b) {
            bad += 1;
        }
        mix(if a.is_nan() { 1 } else { a.to_bits() });
    }
    for &x in &[0.5f64, -0.5, 2.5, 0.49999999999999994, -0.49999999999999994,
        4503599627370495.5, 4503599627370496.0, -0.0, f64::INFINITY, f64::NAN, f64::MAX] {
        let (a, b) = (r64(x), m64(x));
        if !same64(a, b) {
            bad += 1;
        }
        mix(if a.is_nan() { 1 } else { a.to_bits() });
    }
    let px: Vec<f32> = (0..4096).map(|i| (i as f32 - 300.0) / 3000.0).collect();
    let mut out = vec![0u8; px.len()];
    to_bytes(&px, &mut out);
    for (i, (&o, &p)) in out.iter().zip(&px).enumerate() {
        if o != m32(p * 255.0).clamp(0.0, 255.0) as u8 {
            bad += 1;
        }
        mix((o as u64) << (i % 7));
    }
    println!("checksum {h:016x}");
    println!("mismatches {bad}");
}
