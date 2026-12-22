// `PLIRON_VEC_FMA` (default on) keeps `simd_fma` as one vector `llvm.fma`.
// The lowering split it per leaf only when every leaf was a 128-bit SIMD
// vector; a vector that flattens to scalar lanes (x86-64's `__m512` without
// wide leaves: rapier -> matrixmultiply's AVX-512 kernel; here
// `PLIRON_SIMD=0`) reached `get1` and panicked "expected a scalar".
// A non-power-of-two `Simd` is laid out in memory: its backend type is a
// struct around the lanes and its operands are not immediates, which
// `element_type(ret)` and the vector-fma and libm arms of `simd.rs` did
// not expect.
#![feature(portable_simd)]
use std::simd::{Simd, StdFloat, num::SimdFloat};

#[inline(never)]
fn f4(a: Simd<f32, 4>, b: Simd<f32, 4>, c: Simd<f32, 4>) -> Simd<f32, 4> {
    a.mul_add(b, c)
}

#[inline(never)]
fn d16(a: Simd<f64, 16>, b: Simd<f64, 16>) -> Simd<f64, 16> {
    a.mul_add(b, a)
}

#[inline(never)]
fn odd3(a: Simd<f32, 3>, b: Simd<f32, 3>) -> Simd<f32, 3> {
    a.mul_add(b, a.sqrt()) + a.sin() + b.floor().abs()
}

#[inline(never)]
fn odd5(a: Simd<f64, 5>) -> Simd<f64, 5> {
    a.mul_add(a, -a).exp() + a.round()
}

fn main() {
    let a = Simd::from_array([1.5f32, -2.0, 3.25, 0.1]);
    // 0.1 * 0.1 - 0.01 is not 0 under a fused multiply-add.
    let c = Simd::from_array([0.5f32, 0.5, 0.5, -0.01]);
    println!("{:?}", f4(std::hint::black_box(a), a, c).to_array());
    let x: Simd<f64, 16> = Simd::from_array(core::array::from_fn(|i| i as f64 * 0.75 - 3.0));
    println!("{:?}", d16(std::hint::black_box(x), Simd::splat(1.0 / 3.0)).to_array());
    let o3 = Simd::from_array([0.25f32, 2.0, 9.5]);
    println!("{:?}", odd3(std::hint::black_box(o3), Simd::from_array([-1.5, 0.5, 3.0])).to_array());
    let o5 = Simd::from_array([0.1f64, -0.7, 1.3, 2.5, -2.5]);
    println!("{:?}", odd5(std::hint::black_box(o5)).to_array());
}
