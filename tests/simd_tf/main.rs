// Per-function #[target_feature] ISA propagation, inline-guard safety, and
// native x86-64 / portable SIMD intrinsic lowering. Prints deterministic
// checksums that must match stock LLVM on every target.
#![feature(portable_simd)]
use std::hint::black_box;
use std::simd::num::{SimdFloat, SimdInt, SimdUint};
use std::simd::prelude::*;
use std::simd::StdFloat;

#[inline(never)]
fn portable_ops(
    a: f32x4,
    b: f32x4,
    c: f64x2,
    d: f64x2,
    u8a: u8x16,
    u8b: u8x16,
    i16a: i16x8,
    i16b: i16x8,
) -> u64 {
    let mut h = 0u64;
    for v in [
        a.abs(),
        a.abs().sqrt(),
        a.floor(),
        a.ceil(),
        a.trunc(),
        a.round_ties_even(),
        -b,
    ] {
        for x in v.to_array() {
            h = h.rotate_left(7) ^ x.to_bits() as u64;
        }
    }
    for v in [c.abs(), c.abs().sqrt(), c.floor(), c.ceil(), c.trunc(), -d] {
        for x in v.to_array() {
            h = h.rotate_left(11) ^ x.to_bits();
        }
    }
    for v in [
        u8a.saturating_add(u8b),
        u8a.saturating_sub(u8b),
        u8a.simd_min(u8b),
        u8a.simd_max(u8b),
    ] {
        for x in v.to_array() {
            h = h.rotate_left(5) ^ x as u64;
        }
    }
    for v in [
        i16a.saturating_add(i16b),
        i16a.saturating_sub(i16b),
        i16a.simd_min(i16b),
        i16a.simd_max(i16b),
        -i16a,
        i16a * i16b,
    ] {
        for x in v.to_array() {
            h = h.rotate_left(9) ^ (x as u16 as u64);
        }
    }
    h
}

#[cfg(target_arch = "x86_64")]
mod x64 {
    use std::arch::x86_64::*;

    #[target_feature(enable = "sse2")]
    pub unsafe fn sse2_ops(a: [f32; 4], b: [f32; 4], c: [i16; 8], d: [i16; 8]) -> u64 {
        let va = _mm_loadu_ps(a.as_ptr());
        let vb = _mm_loadu_ps(b.as_ptr());
        let vmin = _mm_min_ps(va, vb);
        let vmax = _mm_max_ps(va, vb);
        let vcmplt = _mm_cmplt_ps(va, vb);
        let vcmpneq = _mm_cmpneq_ps(va, vb);
        let vcmpunord = _mm_cmpunord_ps(va, vb);
        let vcmpord = _mm_cmpord_ps(va, vb);
        let vtrunc = _mm_cvttps_epi32(va);
        let vround = _mm_cvtps_epi32(va);

        let vc = _mm_loadu_si128(c.as_ptr() as *const __m128i);
        let vd = _mm_loadu_si128(d.as_ptr() as *const __m128i);
        let vsll = _mm_slli_epi16::<3>(vc);
        let vsrl = _mm_srli_epi16::<4>(vc);
        let vsra = _mm_srai_epi16::<5>(vc);
        let vpack_s = _mm_packs_epi16(vc, vd);
        let vpack_u = _mm_packus_epi16(vc, vd);
        let vmadd = _mm_madd_epi16(vc, vd);
        let vsad = _mm_sad_epu8(vpack_u, vpack_s);

        let mut out = [0u32; 4];
        let mut h = 0u64;
        for f in [vmin, vmax, vcmplt, vcmpneq, vcmpunord, vcmpord] {
            _mm_storeu_ps(out.as_mut_ptr() as *mut f32, f);
            for x in out {
                h = h.rotate_left(7) ^ x as u64;
            }
        }
        for iv in [vtrunc, vround, vsll, vsrl, vsra, vpack_s, vpack_u, vmadd, vsad] {
            _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, iv);
            for x in out {
                h = h.rotate_left(13) ^ x as u64;
            }
        }
        h
    }

    #[target_feature(enable = "ssse3")]
    pub unsafe fn ssse3_ops(a: [u8; 16], mask: [u8; 16]) -> u64 {
        let va = _mm_loadu_si128(a.as_ptr() as *const __m128i);
        let vm = _mm_loadu_si128(mask.as_ptr() as *const __m128i);
        let shuf = _mm_shuffle_epi8(va, vm);
        let maddubs = _mm_maddubs_epi16(va, vm);
        let mut out = [0u64; 2];
        _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, _mm_xor_si128(shuf, maddubs));
        out[0] ^ out[1].rotate_left(19)
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub unsafe fn avx2_ops(a: [u8; 32], mask: [u8; 32], x: u64) -> u64 {
        let va = _mm256_loadu_si256(a.as_ptr() as *const __m256i);
        let vm = _mm256_loadu_si256(mask.as_ptr() as *const __m256i);
        let shuf = _mm256_shuffle_epi8(va, vm);
        let mut out = [0u64; 4];
        _mm256_storeu_si256(out.as_mut_ptr() as *mut __m256i, shuf);
        let mask = _mm256_movemask_epi8(shuf) as u32 as u64;
        out[0] ^ out[1].rotate_left(7) ^ out[2].rotate_left(17) ^ out[3].rotate_left(29) ^ mask.rotate_left(31) ^ (x.count_ones() as u64)
    }

    #[inline(never)]
    pub fn spill_sink(x: u64) -> u64 {
        std::hint::black_box(x).rotate_left(13) ^ 0x9e37
    }

    // f32x8 arithmetic plus enough live vectors across calls to exercise
    // 32-byte spill/reload slots. The checksum is compared against LLVM.
    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2_float_spills(a: [f32; 8], b: [f32; 8]) -> u64 {
        let x = _mm256_loadu_ps(a.as_ptr());
        let y = _mm256_loadu_ps(b.as_ptr());
        let add = _mm256_add_ps(x, y);
        let sub = _mm256_sub_ps(x, y);
        let mul = _mm256_mul_ps(add, sub);
        let div = _mm256_div_ps(add, _mm256_add_ps(y, _mm256_set1_ps(3.0)));
        let min = _mm256_min_ps(mul, div);
        let max = _mm256_max_ps(mul, div);
        let sqrt = _mm256_sqrt_ps(_mm256_add_ps(min, max));
        let bitwise = _mm256_xor_ps(mul, div);
        let mut h = 0u64;
        // Calls with many live vector values force ymm spills/reloads.
        h ^= spill_sink(a[0].to_bits() as u64);
        h ^= spill_sink(b[7].to_bits() as u64);
        let mut out = [0f32; 8];
        for v in [add, sub, mul, div, min, max, sqrt, bitwise] {
            _mm256_storeu_ps(out.as_mut_ptr(), v);
            for z in out {
                h = h.rotate_left(9) ^ z.to_bits() as u64;
            }
        }
        h
    }

    // Cross-lane/128-bit-lane permutes: correctness coverage even when a
    // shape is not yet profitable enough to keep as one native ymm value.
    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2_permute_ops(q: [u64; 4], d: [u32; 8]) -> u64 {
        let vq = _mm256_loadu_si256(q.as_ptr() as *const __m256i);
        let pq = _mm256_permute4x64_epi64::<0b00_10_01_11>(vq);
        let vd = _mm256_loadu_si256(d.as_ptr() as *const __m256i);
        let pd = _mm256_permutevar8x32_epi32(vd, _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0));
        // Immediate cross-lane and per-128-bit-lane permutes. These were
        // fully scalarized before the native ymm shuffle lowering.
        let p2 = _mm256_permute2x128_si256::<0x21>(vq, vd);
        let al = _mm256_alignr_epi8::<3>(vq, vd);
        let sd = _mm256_shuffle_epi32::<0b00_10_01_11>(vd);
        let mut oq = [0u64; 4];
        let mut od = [0u32; 8];
        let mut ox = [0u64; 12];
        _mm256_storeu_si256(oq.as_mut_ptr() as *mut __m256i, pq);
        _mm256_storeu_si256(od.as_mut_ptr() as *mut __m256i, pd);
        _mm256_storeu_si256(ox.as_mut_ptr() as *mut __m256i, p2);
        _mm256_storeu_si256(ox.as_mut_ptr().add(4) as *mut __m256i, al);
        _mm256_storeu_si256(ox.as_mut_ptr().add(8) as *mut __m256i, sd);
        oq.iter().fold(0u64, |a, x| a.rotate_left(11) ^ x)
            ^ od.iter().fold(0u64, |a, x| a.rotate_left(7) ^ *x as u64)
            ^ ox.iter().fold(0u64, |a, x| a.rotate_left(5) ^ x)
    }

    // Signed packed int→float conversion. stdarch implements this as a
    // generic `simd_cast` after transmuting the integer wrapper to `i32x8`;
    // it must stay one packed conversion rather than scalar lane extracts.
    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2_convert_ops(d: [i32; 8]) -> u64 {
        let vi = _mm256_loadu_si256(d.as_ptr() as *const __m256i);
        let vf = _mm256_cvtepi32_ps(vi);
        let mut out = [0f32; 8];
        _mm256_storeu_ps(out.as_mut_ptr(), vf);
        out.iter()
            .fold(0u64, |h, x| h.rotate_left(9) ^ x.to_bits() as u64)
    }

    // AVX1+FMA packed f64 operations without AVX2 (matches rustfft's
    // avx64_butterflies.rs). Exercises vperm2f128, vblendpd, vshufpd,
    // vxorpd, and packed f64 FMA under PLIRON_VSHUF256_SPLIT/PLIRON_AVX1_YMM.
    #[target_feature(enable = "avx,fma")]
    pub unsafe fn avx1_fma_f64_ops(a: [f64; 4], b: [f64; 4], c: [f64; 4]) -> u64 {
        let va = _mm256_loadu_pd(a.as_ptr());
        let vb = _mm256_loadu_pd(b.as_ptr());
        let vc = _mm256_loadu_pd(c.as_ptr());
        let s = _mm256_add_pd(va, vb);
        let d = _mm256_sub_pd(va, vb);
        let m = _mm256_mul_pd(s, d);
        let fma = _mm256_fmadd_pd(m, vc, va);
        let fmas = _mm256_fmaddsub_pd(fma, vb, vc);
        let x = _mm256_xor_pd(fmas, va);
        let bl = _mm256_blend_pd::<0b0101>(x, vb);
        let pm = _mm256_permute_pd::<0b0101>(bl);
        let md = _mm256_movedup_pd(pm);
        let p2 = _mm256_permute2f128_pd::<0x21>(md, vc);
        let ul = _mm256_unpacklo_pd(p2, va);
        let uh = _mm256_unpackhi_pd(p2, vb);
        let mut out = [0f64; 4];
        let mut h = 0u64;
        for v in [s, d, m, fma, fmas, x, bl, pm, md, p2, ul, uh] {
            _mm256_storeu_pd(out.as_mut_ptr(), v);
            for z in out {
                h = h.rotate_left(11) ^ z.to_bits();
            }
        }
        h
    }

    // All 16 AVX2 gather intrinsics (rustfft raders shape): negative signed
    // offsets, masked-off lanes pointing to null, and upper-lane zeroing on
    // q.d / q.ps.
    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2_gather_ops() -> u64 {
        let mut h = 0u64;
        let data_i32 = [10i32, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        let data_i64 = [11i64, 22, 33, 44, 55, 66, 77, 88];
        let data_f32 = [1.5f32, -2.5, 3.25, -4.75, 5.5, -6.25, 7.75, -8.5];
        let data_f64 = [1.25f64, -2.5, 3.75, -5.0, 6.25, -7.5, 8.75, -10.0];
        let p_i32 = data_i32.as_ptr().add(4);
        let p_i64 = data_i64.as_ptr().add(3);
        let p_f32 = data_f32.as_ptr().add(3);
        let p_f64 = data_f64.as_ptr().add(3);
        let idx32_4 = _mm_setr_epi32(-2, 0, 3, 1);
        let idx32_8 = _mm256_setr_epi32(-3, 2, -1, 4, 0, 5, -2, 1);
        let idx64_2 = _mm_set_epi64x(2, -1);
        let idx64_4 = _mm256_setr_epi64x(-2, 0, 3, -1);

        let src_d4 = _mm_setr_epi32(1001, 1002, 1003, 1004);
        let src_d8 = _mm256_setr_epi32(1001, 1002, 1003, 1004, 1005, 1006, 1007, 1008);
        let src_q2 = _mm_set_epi64x(2002, 2001);
        let src_q4 = _mm256_setr_epi64x(2001, 2002, 2003, 2004);
        let src_ps4 = _mm_setr_ps(11.0, 12.0, 13.0, 14.0);
        let src_ps8 = _mm256_setr_ps(11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0);
        let src_pd2 = _mm_setr_pd(21.0, 22.0);
        let src_pd4 = _mm256_setr_pd(21.0, 22.0, 23.0, 24.0);

        let m_d4 = _mm_setr_epi32(-1, 0, -1, 0);
        let m_d8 = _mm256_setr_epi32(-1, 0, 0, -1, -1, 0, -1, 0);
        let m_q2 = _mm_set_epi64x(0, -1);
        let m_q4 = _mm256_setr_epi64x(0, -1, -1, 0);
        let m_ps4 = _mm_castsi128_ps(m_d4);
        let m_ps8 = _mm256_castsi256_ps(m_d8);
        let m_pd2 = _mm_castsi128_pd(m_q2);
        let m_pd4 = _mm256_castsi256_pd(m_q4);

        let mut o32_4 = [0u32; 4];
        let mut o32_8 = [0u32; 8];
        let mut o64_2 = [0u64; 2];
        let mut o64_4 = [0u64; 4];

        for v in [
            _mm_i32gather_epi32::<4>(p_i32, idx32_4),
            _mm_mask_i32gather_epi32::<4>(src_d4, p_i32, idx32_4, m_d4),
            _mm_mask_i32gather_epi32::<4>(src_d4, std::ptr::null(), idx32_4, _mm_setzero_si128()),
            _mm_i64gather_epi32::<4>(p_i32, idx64_2),
            _mm_mask_i64gather_epi32::<4>(src_d4, p_i32, idx64_2, m_d4),
            _mm256_i64gather_epi32::<4>(p_i32, idx64_4),
            _mm256_mask_i64gather_epi32::<4>(src_d4, p_i32, idx64_4, m_d4),
            _mm_castps_si128(_mm_i32gather_ps::<4>(p_f32, idx32_4)),
            _mm_castps_si128(_mm_mask_i32gather_ps::<4>(src_ps4, p_f32, idx32_4, m_ps4)),
            _mm_castps_si128(_mm_i64gather_ps::<4>(p_f32, idx64_2)),
            _mm_castps_si128(_mm_mask_i64gather_ps::<4>(src_ps4, p_f32, idx64_2, m_ps4)),
            _mm_castps_si128(_mm256_i64gather_ps::<4>(p_f32, idx64_4)),
            _mm_castps_si128(_mm256_mask_i64gather_ps::<4>(src_ps4, p_f32, idx64_4, m_ps4)),
        ] {
            _mm_storeu_si128(o32_4.as_mut_ptr() as *mut __m128i, v);
            for x in o32_4 {
                h = h.rotate_left(7) ^ x as u64;
            }
        }
        for v in [
            _mm256_i32gather_epi32::<4>(p_i32, idx32_8),
            _mm256_mask_i32gather_epi32::<4>(src_d8, p_i32, idx32_8, m_d8),
            _mm256_castps_si256(_mm256_i32gather_ps::<4>(p_f32, idx32_8)),
            _mm256_castps_si256(_mm256_mask_i32gather_ps::<4>(src_ps8, p_f32, idx32_8, m_ps8)),
        ] {
            _mm256_storeu_si256(o32_8.as_mut_ptr() as *mut __m256i, v);
            for x in o32_8 {
                h = h.rotate_left(9) ^ x as u64;
            }
        }
        for v in [
            _mm_i32gather_epi64::<8>(p_i64, idx32_4),
            _mm_mask_i32gather_epi64::<8>(src_q2, p_i64, idx32_4, m_q2),
            _mm_i64gather_epi64::<8>(p_i64, idx64_2),
            _mm_mask_i64gather_epi64::<8>(src_q2, p_i64, idx64_2, m_q2),
            _mm_castpd_si128(_mm_i32gather_pd::<8>(p_f64, idx32_4)),
            _mm_castpd_si128(_mm_mask_i32gather_pd::<8>(src_pd2, p_f64, idx32_4, m_pd2)),
            _mm_castpd_si128(_mm_i64gather_pd::<8>(p_f64, idx64_2)),
            _mm_castpd_si128(_mm_mask_i64gather_pd::<8>(src_pd2, p_f64, idx64_2, m_pd2)),
        ] {
            _mm_storeu_si128(o64_2.as_mut_ptr() as *mut __m128i, v);
            for x in o64_2 {
                h = h.rotate_left(11) ^ x;
            }
        }
        for v in [
            _mm256_i32gather_epi64::<8>(p_i64, idx32_4),
            _mm256_mask_i32gather_epi64::<8>(src_q4, p_i64, idx32_4, m_q4),
            _mm256_i64gather_epi64::<8>(p_i64, idx64_4),
            _mm256_mask_i64gather_epi64::<8>(src_q4, p_i64, idx64_4, m_q4),
            _mm256_castpd_si256(_mm256_i32gather_pd::<8>(p_f64, idx32_4)),
            _mm256_castpd_si256(_mm256_mask_i32gather_pd::<8>(src_pd4, p_f64, idx32_4, m_pd4)),
            _mm256_castpd_si256(_mm256_i64gather_pd::<8>(p_f64, idx64_4)),
            _mm256_castpd_si256(_mm256_mask_i64gather_pd::<8>(src_pd4, p_f64, idx64_4, m_pd4)),
        ] {
            _mm256_storeu_si256(o64_4.as_mut_ptr() as *mut __m256i, v);
            for x in o64_4 {
                h = h.rotate_left(13) ^ x;
            }
        }
        h
    }

    // Must never inline avx2_ops into baseline caller.
    #[inline(never)]
    pub fn baseline_dispatch(run_avx2: bool, a: [u8; 32], m: [u8; 32], x: u64) -> u64 {
        if run_avx2 && std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("popcnt") {
            unsafe { avx2_ops(a, m, x) }
        } else {
            x.wrapping_mul(0x9e3779b97f4a7c15)
        }
    }
}

fn main() {
    let a = black_box(f32x4::from_array([1.5, -2.5, 3.25, -0.5]));
    let b = black_box(f32x4::from_array([2.0, -2.5, 1.0, 0.5]));
    let c = black_box(f64x2::from_array([4.75, -9.25]));
    let d = black_box(f64x2::from_array([1.5, 2.5]));
    let u8a = black_box(u8x16::from_array([0, 1, 10, 200, 250, 255, 128, 127, 42, 99, 5, 6, 7, 8, 9, 10]));
    let u8b = black_box(u8x16::from_array([1, 255, 20, 100, 10, 1, 128, 129, 42, 100, 250, 6, 8, 7, 1, 200]));
    let i16a = black_box(i16x8::from_array([-32768, -100, -1, 0, 1, 100, 32767, 12345]));
    let i16b = black_box(i16x8::from_array([-10, 200, -32768, 5, 32767, -50, 10, -20000]));
    println!("{:016x}", portable_ops(a, b, c, d, u8a, u8b, i16a, i16b));

    #[cfg(target_arch = "x86_64")]
    {
        #[allow(deprecated)]
        unsafe {
            use std::arch::x86_64::{_MM_FLUSH_ZERO_ON, _mm_getcsr, _mm_setcsr};
            let orig = _mm_getcsr();
            let modv = orig | _MM_FLUSH_ZERO_ON | (1 << 6);
            _mm_setcsr(modv);
            assert_eq!(_mm_getcsr(), modv);
            _mm_setcsr(orig);
            assert_eq!(_mm_getcsr(), orig);
        }
        let fa = black_box([1.5f32, -2.5, 0.0, f32::NAN]);
        let fb = black_box([2.5f32, -2.5, -0.0, 1.0]);
        let ia = black_box([-300i16, 0, 127, 128, 255, 256, 32767, -32768]);
        let ib = black_box([10i16, -20, 30, -40, 50, -60, 70, -80]);
        println!("{:016x}", unsafe { x64::sse2_ops(fa, fb, ia, ib) });
        if std::arch::is_x86_feature_detected!("ssse3") {
            let sa = black_box([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
            let sm = black_box([15, 0x80, 13, 12, 0xff, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0]);
            println!("{:016x}", unsafe { x64::ssse3_ops(sa, sm) });
        }
        let a32 = black_box([1u8; 32]);
        let m32 = black_box([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 0x80,
                             15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0]);
        println!("{:016x}", x64::baseline_dispatch(black_box(false), a32, m32, black_box(0xdead_beef_cafe_babe)));
        println!("{:016x}", x64::baseline_dispatch(black_box(true), a32, m32, black_box(0xdead_beef_cafe_babe)));
        if std::arch::is_x86_feature_detected!("avx") && std::arch::is_x86_feature_detected!("fma") {
            let da = black_box([1.25f64, -2.5, 3.75, -0.5]);
            let db = black_box([2.0f64, -1.5, 0.75, 4.25]);
            let dc = black_box([-0.25f64, 5.5, -3.0, 1.5]);
            println!("{:016x}", unsafe { x64::avx1_fma_f64_ops(da, db, dc) });
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            let fa = black_box([1.5f32, -2.5, 3.25, -0.5, 8.0, -13.0, 21.0, 0.25]);
            let fb = black_box([2.0f32, -2.5, 1.0, 0.5, -4.0, 5.0, -7.0, 11.0]);
            let q = black_box([0x1111u64, 0x2222, 0x3333, 0x4444]);
            let d = black_box([10u32, 20, 30, 40, 50, 60, 70, 80]);
            println!("{:016x}", unsafe { x64::avx2_float_spills(fa, fb) });
            println!("{:016x}", unsafe { x64::avx2_permute_ops(q, d) });
            let di = black_box([
                0i32, 1, -1, 16_777_216, 16_777_217, -16_777_217, i32::MAX, i32::MIN,
            ]);
            println!("{:016x}", unsafe { x64::avx2_convert_ops(di) });
            println!("{:016x}", unsafe { x64::avx2_gather_ops() });
        }
    }
}
