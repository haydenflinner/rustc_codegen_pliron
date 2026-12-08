// `f32::max`/`min` and `f64::max`/`min` bit-exactness against stock rustc.
// These lower to `maximum_number_nsz`/`minimum_number_nsz` intrinsics; the
// `nsz` license permits either input on a ±0 tie, but stock LLVM orders
// zeros deterministically (`max` prefers +0, `min` prefers -0, e.g. aarch64
// `fmaxnm`) and the parity goal is bit-identical output. A backend that
// compiles the intrinsics' fallback MIR body (`if x.is_nan() || y >= x { y }
// else { x }`) returns the *second* operand on ties instead. The checksum is
// pinned per host from stock rustc; NaN-vs-number cases are spec-determined
// (the number wins), normal-value cases are spec-determined, and the ±0 and
// both-NaN payload cases are the host-parity regression.
use std::hint::black_box;

#[inline(never)]
fn mix64(a: f64, b: f64) -> u64 {
    let ops = [
        black_box(a).max(black_box(b)),
        black_box(b).max(black_box(a)),
        black_box(a).min(black_box(b)),
        black_box(b).min(black_box(a)),
    ];
    let mut h = 0x9e37_79b9_7f4a_7c15u64;
    for x in ops {
        h = h.rotate_left(7) ^ x.to_bits();
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

#[inline(never)]
fn mix32(a: f32, b: f32) -> u64 {
    let ops = [
        black_box(a).max(black_box(b)),
        black_box(b).max(black_box(a)),
        black_box(a).min(black_box(b)),
        black_box(b).min(black_box(a)),
    ];
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for x in ops {
        h = h.rotate_left(5) ^ u64::from(x.to_bits());
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn main() {
    let vals64 = black_box([
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1e300,
        -1e-300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::MIN_POSITIVE,
    ]);
    let vals32 = black_box([
        0.0f32,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1e30,
        -1e-30,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::MIN_POSITIVE,
    ]);
    let mut h = 0u64;
    for &a in &vals64 {
        for &b in &vals64 {
            h = h.rotate_left(3) ^ mix64(a, b);
        }
    }
    for &a in &vals32 {
        for &b in &vals32 {
            h = h.rotate_left(3) ^ mix32(a, b);
        }
    }
    // Spec-pinned spot checks: NaN must yield the other operand, and the
    // numeric ordering cases are spec-determined.
    assert_eq!(black_box(1.0f64).max(black_box(f64::NAN)).to_bits(), 1.0f64.to_bits());
    assert_eq!(black_box(f64::NAN).max(black_box(2.0)).to_bits(), 2.0f64.to_bits());
    assert_eq!(black_box(1.0f32).min(black_box(f32::NAN)).to_bits(), 1.0f32.to_bits());
    assert_eq!(black_box(f32::NAN).min(black_box(2.0)).to_bits(), 2.0f32.to_bits());
    assert_eq!(black_box(1.5f64).max(black_box(2.5)), 2.5);
    assert_eq!(black_box(1.5f64).min(black_box(2.5)), 1.5);
    // The parity pins: aarch64 stock canonicalizes zero ties (+0 for max,
    // -0 for min); x86 stock's min/max instructions choose the second input.
    if cfg!(target_arch = "aarch64") {
        assert_eq!(black_box(0.0f64).max(black_box(-0.0)).to_bits(), 0.0f64.to_bits());
        assert_eq!(black_box(-0.0f64).max(black_box(0.0)).to_bits(), 0.0f64.to_bits());
        assert_eq!(black_box(0.0f64).min(black_box(-0.0)).to_bits(), (-0.0f64).to_bits());
        assert_eq!(black_box(-0.0f64).min(black_box(0.0)).to_bits(), (-0.0f64).to_bits());
        assert_eq!(black_box(0.0f32).max(black_box(-0.0f32)).to_bits(), 0.0f32.to_bits());
        assert_eq!(black_box(0.0f32).min(black_box(-0.0f32)).to_bits(), (-0.0f32).to_bits());
    } else if cfg!(target_arch = "x86_64") {
        assert_eq!(black_box(0.0f64).max(black_box(-0.0)).to_bits(), (-0.0f64).to_bits());
        assert_eq!(black_box(-0.0f64).max(black_box(0.0)).to_bits(), 0.0f64.to_bits());
        assert_eq!(black_box(0.0f64).min(black_box(-0.0)).to_bits(), (-0.0f64).to_bits());
        assert_eq!(black_box(-0.0f64).min(black_box(0.0)).to_bits(), 0.0f64.to_bits());
        assert_eq!(black_box(0.0f32).max(black_box(-0.0f32)).to_bits(), (-0.0f32).to_bits());
        assert_eq!(black_box(0.0f32).min(black_box(-0.0f32)).to_bits(), (-0.0f32).to_bits());
    }
    println!("{h}");
}
