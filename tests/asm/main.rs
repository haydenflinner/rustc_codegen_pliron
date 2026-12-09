#![cfg_attr(target_arch = "aarch64", feature(portable_simd))]

use std::arch::{asm, global_asm};

#[cfg(all(target_arch = "x86_64", unix))]
global_asm!(".globl pliron_ga_add\npliron_ga_add:\n    lea rax, [rdi + rsi]\n    ret");
#[cfg(all(target_arch = "x86_64", windows))]
global_asm!(".globl pliron_ga_add\npliron_ga_add:\n    lea rax, [rcx + rdx]\n    ret");
#[cfg(target_arch = "aarch64")]
global_asm!(".globl pliron_ga_add\npliron_ga_add:\n    add x0, x0, x1\n    ret");
unsafe extern "C" {
    fn pliron_ga_add(a: u64, b: u64) -> u64;
}

#[cfg(target_arch = "x86_64")]
// r[verify front.intrinsic.llvm]
// r[verify front.asm.wrapper]
fn main() {
    let mut x: u64 = 40;
    unsafe { asm!("add {0}, {1}", inout(reg) x, in(reg) 2u64) };
    let y: u32;
    unsafe { asm!("mov {0:e}, {1}", out(reg) y, const 7) };
    let src = *b"rep movsb ok";
    let mut dst = [0u8; 12];
    unsafe {
        asm!("rep movsb", inout("rcx") src.len() => _, inout("rsi") src.as_ptr() => _,
             inout("rdi") dst.as_mut_ptr() => _, options(nostack, preserves_flags));
    }
    let z = unsafe { pliron_ga_add(1, 2) };
    println!("{x} {y} {} {z}", std::str::from_utf8(&dst).unwrap());
    clmul();
    fcmp();
    minmax_prefetch();
    x86_crypto_simd();
}

#[cfg(target_arch = "x86_64")]
fn minmax_prefetch() {
    use std::arch::x86_64::*;
    let v = [3.0f32, -1.0, 7.5, 0.25];
    unsafe {
        _mm_prefetch::<_MM_HINT_T0>(v.as_ptr().cast());
        _mm_prefetch::<_MM_HINT_NTA>(v.as_ptr().cast());
        let (a, b) = (_mm_loadu_ps(v.as_ptr()), _mm_set_ps(1.0, 1.0, 1.0, 1.0));
        let (mut lo, mut hi) = ([0f32; 4], [0f32; 4]);
        _mm_storeu_ps(lo.as_mut_ptr(), _mm_min_ps(a, b));
        _mm_storeu_ps(hi.as_mut_ptr(), _mm_max_ps(a, b));
        assert_eq!((lo, hi), ([1.0, -1.0, 1.0, 0.25], [3.0, 1.0, 7.5, 1.0]));
        let mut d = [0f64; 2];
        _mm_storeu_pd(
            d.as_mut_ptr(),
            _mm_min_pd(_mm_set_pd(2.0, -4.0), _mm_set1_pd(0.5)),
        );
        assert_eq!(d, [-4.0, 0.5]);
    }
    println!("min/prefetch ok");
}

// At -O0 the predicate immediate reaches the backend as a runtime value.
#[cfg(target_arch = "x86_64")]
fn fcmp() {
    use std::arch::x86_64::*;
    if !is_x86_feature_detected!("avx") {
        return;
    }
    #[target_feature(enable = "avx")]
    fn f<const P: i32>(a: [f32; 4], b: [f32; 4]) -> [u32; 4] {
        unsafe {
            std::mem::transmute(_mm_cmp_ps::<P>(
                std::mem::transmute(a),
                std::mem::transmute(b),
            ))
        }
    }
    let (a, b) = ([1.0, 2.0, f32::NAN, 4.0], [2.0, 2.0, 1.0, 3.0]);
    unsafe {
        assert_eq!(f::<_CMP_LT_OQ>(a, b), [!0, 0, 0, 0]);
        assert_eq!(f::<_CMP_LE_OQ>(a, b), [!0, !0, 0, 0]);
        assert_eq!(f::<_CMP_UNORD_Q>(a, b), [0, 0, !0, 0]);
        assert_eq!(f::<_CMP_TRUE_UQ>(a, b), [!0; 4]);
    }
    if is_x86_feature_detected!("avx512f") {
        #[target_feature(enable = "avx512f")]
        fn g<const P: i32>(a: [f32; 16], b: [f32; 16]) -> u16 {
            unsafe { _mm512_cmp_ps_mask::<P>(std::mem::transmute(a), std::mem::transmute(b)) }
        }
        let a: [f32; 16] = std::array::from_fn(|i| i as f32);
        unsafe {
            assert_eq!(g::<_CMP_LT_OQ>(a, [8.0; 16]), 0x00ff);
            assert_eq!(g::<_CMP_GE_OQ>(a, [8.0; 16]), 0xff00);
        }
        println!("avx512 cmp ok");
    }
    println!("cmp ok");
}

#[cfg(target_arch = "x86_64")]
fn clmul_ref(a: u64, b: u64) -> u128 {
    (0..64)
        .filter(|i| b >> i & 1 == 1)
        .fold(0, |r, i| r ^ (a as u128) << i)
}

// crc32fast picks these paths at runtime; the intrinsics used to be `ud2` stubs.
#[cfg(target_arch = "x86_64")]
fn clmul() {
    use std::arch::x86_64::*;
    let (a, b) = (
        [0x8000_0000_0000_0001u64, 0x1234_5678_9abc_def0],
        [0xffff_ffff_0000_0001u64, 0x0f0f],
    );
    let want = |i: usize, j: usize| clmul_ref(a[i], b[j]);
    let lanes = |v: __m128i| unsafe { std::mem::transmute::<__m128i, u128>(v) };
    if is_x86_feature_detected!("pclmulqdq") {
        #[target_feature(enable = "pclmulqdq")]
        fn f<const I: i32>(a: __m128i, b: __m128i) -> __m128i {
            _mm_clmulepi64_si128::<I>(a, b)
        }
        let (va, vb) = unsafe {
            (
                std::mem::transmute::<[u64; 2], __m128i>(a),
                std::mem::transmute(b),
            )
        };
        unsafe {
            assert_eq!(lanes(f::<0x00>(va, vb)), want(0, 0));
            assert_eq!(lanes(f::<0x01>(va, vb)), want(1, 0));
            assert_eq!(lanes(f::<0x10>(va, vb)), want(0, 1));
            assert_eq!(lanes(f::<0x11>(va, vb)), want(1, 1));
        }
        println!("pclmulqdq ok");
    }
    if is_x86_feature_detected!("vpclmulqdq") && is_x86_feature_detected!("avx") {
        #[target_feature(enable = "vpclmulqdq,avx")]
        fn g(a: [u64; 4], b: [u64; 4]) -> [u128; 2] {
            unsafe {
                let r = _mm256_clmulepi64_epi128::<0x10>(
                    std::mem::transmute(a),
                    std::mem::transmute(b),
                );
                std::mem::transmute(r)
            }
        }
        let r = unsafe { g([a[0], a[1], a[1], a[0]], [b[0], b[1], b[1], b[0]]) };
        assert_eq!(r, [want(0, 1), clmul_ref(a[1], b[0])]);
        println!("vpclmulqdq ok");
    }
}

/// zlib-rs's ACLE path spells the CRC instructions in `asm!` (uiua's build
/// died: rsasm had no `crc32*`). Same checksums as the intrinsics.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32_asm() -> (u32, u32) {
    let b8 = u64::from_le_bytes(*b"12345678");
    let (mut c, mut cc) = (!0u32, !0u32);
    unsafe {
        std::arch::asm!("crc32x {c:w}, {c:w}, {d:x}", c = inout(reg) c, d = in(reg) b8);
        for &b in b"12345678" {
            std::arch::asm!("crc32cb {c:w}, {c:w}, {d:w}", c = inout(reg) cc, d = in(reg) b as u32);
        }
    }
    (c ^ !0, cc ^ !0)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32s() -> (u32, u32, u32, u32, u32, u32) {
    use std::arch::aarch64::*;
    let b8 = b"12345678";
    let (mut c, mut r) = (!0u32, [0u32; 6]);
    for &b in b8 {
        c = __crc32b(c, b);
    }
    r[0] = c ^ !0;
    let mut c = !0u32;
    for w in b8.chunks(2) {
        c = __crc32h(c, u16::from_le_bytes([w[0], w[1]]));
    }
    r[1] = c ^ !0;
    let mut c = !0u32;
    for w in b8.chunks(4) {
        c = __crc32w(c, u32::from_le_bytes(w.try_into().unwrap()));
    }
    r[2] = c ^ !0;
    let mut c = !0u32;
    c = __crc32d(c, u64::from_le_bytes(*b8));
    r[3] = c ^ !0;
    let mut c = !0u32;
    for &b in b"12345678" {
        c = __crc32cb(c, b);
    }
    r[4] = c ^ !0;
    let mut c = !0u32;
    c = __crc32cd(c, u64::from_le_bytes(*b8));
    r[5] = c ^ !0;
    (r[0], r[1], r[2], r[3], r[4], r[5])
}

#[cfg(target_arch = "aarch64")]
fn neon_stubs() {
    use std::arch::aarch64::*;
    unsafe {
        let v8 = |a: [u8; 16]| std::mem::transmute::<_, uint8x16_t>(a);
        let v16 = |a: [u16; 8]| std::mem::transmute::<_, uint16x8_t>(a);
        let v32 = |a: [u32; 4]| std::mem::transmute::<_, uint32x4_t>(a);
        let i16v = |a: [i16; 8]| std::mem::transmute::<_, int16x8_t>(a);
        let i32v = |a: [i32; 4]| std::mem::transmute::<_, int32x4_t>(a);
        let a16 = |v: int16x4_t| std::mem::transmute::<_, [i16; 4]>(v);
        let a8 = |v: uint8x8_t| std::mem::transmute::<_, [u8; 8]>(v);
        // pairwise add-long: uaddlp (ret type is the wide one)
        let lp: [u16; 8] = std::mem::transmute(vpaddlq_u8(v8([1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])));
        assert_eq!(lp, [3, 7, 11, 15, 19, 23, 27, 31]);
        let lp2: [u32; 4] = std::mem::transmute(vpaddlq_u16(v16([100u16, 200, 300, 400, 500, 600, 700, 800])));
        assert_eq!(lp2, [300, 700, 1100, 1500]);
        // saturating doubling multiply-high: sqdmulh
        let m = i16v([0x4000i16, -0x4000, 0x7fff, -0x8000, 1, -1, 0x1234, 0x4000]);
        let n = i16v([0x4000i16, 0x4000, 0x7fff, -0x8000, -1, -1, -0x4000, 0x2000]);
        let dm: [i16; 8] = std::mem::transmute(vqdmulhq_s16(m, n));
        assert_eq!(dm, [0x2000, -0x2000, 0x7ffe, 0x7fff, -1, 0, -0x91a, 0x1000]);
        let m32 = i32v([0x4000_0000i32, -0x4000_0000, 0x7fff_ffff, -0x8000_0000i32]);
        let dm32: [i32; 4] = std::mem::transmute(vqdmulhq_s32(m32, m32));
        assert_eq!(dm32, [0x2000_0000, 0x2000_0000, 0x7fff_fffe, 0x7fff_ffff]);
        // saturating narrow: sqxtn / uqxtn
        let w = i32v([0x1234i32, 0x8_0000, -1, -0x9_0000]);
        assert_eq!(a16(vqmovn_s32(w)), [0x1234, 0x7fff, -1, -0x8000]);
        let usat = vqmovn_u16(v16([1u16, 0x200, 0xffff, 300, 0, 255, 256, 0x8000]));
        assert_eq!(a8(usat), [1, 0xff, 0xff, 0xff, 0, 0xff, 0xff, 0xff]);
        // saturating shift-right unsigned narrow: sqshrun (shift arrives as an arg)
        let sh = i32v([0x1000i32, -1, 0x7fff_ffff, 0x4000_0000]);
        let shr: [u16; 4] = std::mem::transmute(vqshrun_n_s32::<4>(sh));
        assert_eq!(shr, [0x100, 0, 0xffff, 0xffff]);
        let shr_r: [u16; 4] = std::mem::transmute(vqrshrun_n_s32::<4>(i32v([0x1080i32, -1, 0x7fff_ffff, 0x4000_0000])));
        assert_eq!(shr_r, [0x108, 0, 0xffff, 0xffff]);
        // pairwise add-long and accumulate: uadalp (acc v0, narrow arg v1)
        let acc = i32v([100, 200, 300, 400]);
        let alp: [i32; 4] = std::mem::transmute(vpadalq_s16(acc, i16v([1, 2, 3, 4, 5, 6, 7, 8])));
        assert_eq!(alp, [103, 207, 311, 415]);
        // generic vector intrinsics: llvm.roundeven / llvm.fptoui.sat
        use std::simd::{f32x4, num::SimdFloat, StdFloat};
        let r = f32x4::from_array([1.6f32, -1.6, 0.5, -0.5]).round_ties_even();
        assert_eq!(r.to_array(), [2.0, -2.0, 0.0, -0.0]);
        let c = f32x4::from_array([1.9f32, -1.9, 4e9, f32::NAN]).cast::<i32>();
        assert_eq!(c.to_array(), [1, -1, 2147483647, 0]);
        let _ = v32([0; 4]);
    }
    println!("neon stubs ok");
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2,aes")]
unsafe fn crypto() -> (u32, [u32; 4], [u8; 16]) {
    use std::arch::aarch64::*;
    let h = vsha1h_u32(0x8000_0001);
    let w03 = vld1q_u32([1u32, 2, 3, 4].as_ptr());
    let w47 = vld1q_u32([0x8000_0000u32, 5, 6, 7].as_ptr());
    let mut su0 = [0u32; 4];
    vst1q_u32(su0.as_mut_ptr(), vsha256su0q_u32(w03, w47));
    let col = [0xdbu8, 0x13, 0x53, 0x45, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut mc = [0u8; 16];
    vst1q_u8(mc.as_mut_ptr(), vaesmcq_u8(vld1q_u8(col.as_ptr())));
    (h, su0, mc)
}

#[cfg(target_arch = "aarch64")]
// r[verify front.intrinsic.llvm]
// r[verify front.asm.wrapper]
fn main() {
    let mut x: u64 = 40;
    unsafe { asm!("add {0}, {0}, {1}", inout(reg) x, in(reg) 2u64) };
    let y: u32;
    unsafe { asm!("mov {0:w}, {1}", out(reg) y, const 7) };
    let src = *b"rep movsb ok";
    let mut dst = [0u8; 12];
    unsafe {
        asm!("1: ldrb w9, [{1}], #1\n     strb w9, [{2}], #1\n     subs {0}, {0}, #1\n     b.ne 1b",
             inout(reg) src.len() => _, inout(reg) src.as_ptr() => _,
             inout(reg) dst.as_mut_ptr() => _, out("x9") _,
             options(nostack, preserves_flags));
    }
    let z = unsafe { pliron_ga_add(1, 2) };
    println!("{x} {y} {} {z}", std::str::from_utf8(&dst).unwrap());
    if std::arch::is_aarch64_feature_detected!("sha2") && std::arch::is_aarch64_feature_detected!("aes") {
        // sha2's/aes's hardware paths (llvm.aarch64.crypto.*) trapped in
        // the stub before they had bodies (sha2 sha224_kat SIGTRAP).
        let (h, su0, mc) = unsafe { crypto() };
        assert_eq!(h, 0x8000_0001u32.rotate_left(30));
        let s0 = |x: u32| x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
        let w = [1u32, 2, 3, 4, 0x8000_0000];
        let want: Vec<u32> = (0..4).map(|i| w[i].wrapping_add(s0(w[i + 1]))).collect();
        assert_eq!(su0.to_vec(), want);
        assert_eq!(&mc[..4], &[0x8e, 0x4d, 0xa1, 0xbc]);
        println!("crypto ok");
    }
    if std::arch::is_aarch64_feature_detected!("crc") {
        let r = unsafe { crc32s() };
        assert_eq!([r.0, r.1, r.2, r.3], [0x9ae0daaf; 4]);
        assert_eq!([r.4, r.5], [0x6087809a; 2]);
        assert_eq!(unsafe { crc32_asm() }, (0x9ae0daaf, 0x6087809a));
        println!("crc32 ok");
    }
    neon_stubs();
}

#[cfg(target_arch = "x86_64")]
fn x86_crypto_simd() {
    use std::arch::x86_64::*;
    if is_x86_feature_detected!("sse3") {
        #[target_feature(enable = "sse3")]
        unsafe fn f() {
            let buf: [u8; 20] = core::array::from_fn(|i| (i as u8).wrapping_mul(5).wrapping_add(1));
            let v: [u8; 16] = core::mem::transmute(_mm_lddqu_si128(buf.as_ptr().add(3).cast()));
            assert_eq!(&v[..], &buf[3..19]);
            let a = _mm_setr_epi16(-32768, 32767, -1000, 12345, 0, -1, 20000, -20000);
            let b = _mm_setr_epi16(-32768, 32767, 2000, -23456, 55, -1, 30000, 30000);
            let hw: [i16; 8] = core::mem::transmute(_mm_mulhi_epi16(a, b));
            assert_eq!(hw, [16384, 16383, -31, -4419, 0, 0, 9155, -9156]);
            let huw: [u16; 8] = core::mem::transmute(_mm_mulhi_epu16(a, b));
            assert_eq!(huw, [16384, 16383, 1969, 7926, 0, 65534, 9155, 20844]);
            let swb: [i8; 16] = core::mem::transmute(_mm_packs_epi16(a, b));
            assert_eq!(swb, [-128, 127, -128, 127, 0, -1, 127, -128, -128, 127, 127, -128, 55, -1, 127, 127]);
            let sx: __m128i = core::mem::transmute([10u8, 20, 30, 40, 255, 0, 100, 200, 0, 1, 2, 3, 4, 5, 6, 7]);
            let sy: __m128i = core::mem::transmute([15u8, 10, 30, 50, 0, 255, 50, 150, 10, 10, 10, 10, 10, 10, 10, 10]);
            let sad: [u64; 2] = core::mem::transmute(_mm_sad_epu8(sx, sy));
            assert_eq!(sad, [635, 52]);
            let shv = _mm_setr_epi32(-16, 0x12345678, 100, i32::MIN);
            let cnt = _mm_setr_epi32(2, 0, 99, 99);
            let srl: [u32; 4] = core::mem::transmute(_mm_srl_epi32(shv, cnt));
            assert_eq!(srl, [0x3ffffffc, 0x048d159e, 25, 0x20000000]);
            let sra: [i32; 4] = core::mem::transmute(_mm_sra_epi32(shv, cnt));
            assert_eq!(sra, [-4, 0x048d159e, 25, -536870912]);
            let sll: [u32; 4] = core::mem::transmute(_mm_sll_epi32(shv, cnt));
            assert_eq!(sll, [0xffffffc0, 0x48d159e0, 400, 0]);
            let big = _mm_setr_epi32(32, 0, 0, 0);
            let srl0: [u32; 4] = core::mem::transmute(_mm_srl_epi32(shv, big));
            assert_eq!(srl0, [0, 0, 0, 0]);
            let fv = _mm_setr_ps(2.0, 4.0, -8.0, 0.5);
            let rcp: [f32; 4] = core::mem::transmute(_mm_rcp_ps(fv));
            for (got, want) in rcp.iter().zip([0.5f32, 0.25, -0.125, 2.0]) {
                assert!((got - want).abs() < 1e-3, "rcp: {got} vs {want}");
            }
            let rsq: [f32; 4] = core::mem::transmute(_mm_rsqrt_ps(_mm_setr_ps(1.0, 4.0, 16.0, 0.25)));
            for (got, want) in rsq.iter().zip([1.0f32, 0.5, 0.25, 2.0]) {
                assert!((got - want).abs() < 1e-3, "rsqrt: {got} vs {want}");
            }
            let cv = _mm_setr_ps(1.5, 2.5, -2.5, f32::NAN);
            let rne: [i32; 4] = core::mem::transmute(_mm_cvtps_epi32(cv));
            assert_eq!(rne, [2, 2, -2, i32::MIN]);
            let trn: [i32; 4] = core::mem::transmute(_mm_cvttps_epi32(_mm_setr_ps(1.9, -1.9, 3e9, -3e9)));
            assert_eq!(trn, [1, -1, i32::MIN, i32::MIN]);
        }
        unsafe { f(); }
    }
    if is_x86_feature_detected!("ssse3") {
        #[target_feature(enable = "ssse3")]
        unsafe fn f() {
            let u: __m128i = core::mem::transmute([255u8, 255, 255, 255, 10, 20, 200, 100, 0, 1, 2, 3, 4, 5, 6, 7]);
            let s: __m128i = core::mem::transmute([127i8, 127, -128, -128, 3, -2, 1, -3, 5, -5, 10, 20, -1, 2, 0, -1]);
            let m: [i16; 8] = core::mem::transmute(_mm_maddubs_epi16(u, s));
            assert_eq!(m, [32767, -32768, -10, -100, -5, 80, 6, -7]);
            let pa = _mm_setr_epi16(10, -20, 30, i16::MIN, 0, 5, -7, 100);
            let pb = _mm_setr_epi16(-1, -5, 0, -1, 3, 2, 0, 1);
            let ps: [i16; 8] = core::mem::transmute(_mm_sign_epi16(pa, pb));
            assert_eq!(ps, [-10, 20, 0, i16::MIN, 0, 5, 0, 100]);
            _mm_pause();
        }
        unsafe { f(); }
    }
    if is_x86_feature_detected!("avx2") {
        #[target_feature(enable = "avx2")]
        unsafe fn f() {
            let buf: [u8; 40] = core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(3));
            let v: [u8; 32] = core::mem::transmute(_mm256_lddqu_si256(buf.as_ptr().add(5).cast()));
            assert_eq!(&v[..], &buf[5..37]);
            let d0 = _mm256_setr_epi32(-100000, -32768, 0, 32767, 100000, -1, 65535, 70000);
            let d1 = _mm256_setr_epi32(5, -5, 40000, -40000, 123, -123, 32768, -32769);
            let sdw: [i16; 16] = core::mem::transmute(_mm256_packs_epi32(d0, d1));
            assert_eq!(sdw, [-32768, -32768, 0, 32767, 5, -5, 32767, -32768, 32767, -1, 32767, 32767, 123, -123, 32767, -32768]);
            let vals = _mm256_setr_epi32(10, 20, 30, 40, 50, 60, 70, 80);
            let idxs = _mm256_setr_epi32(7, 0, 5, 2, 11, 8, 3, 6);
            let perm: [i32; 8] = core::mem::transmute(_mm256_permutevar8x32_epi32(vals, idxs));
            assert_eq!(perm, [80, 10, 60, 30, 40, 10, 40, 70]);
            let sh = _mm256_setr_epi32(0, 1, 7, 31, 32, 100, 4, 16);
            let sll: [u32; 8] = core::mem::transmute(_mm256_sllv_epi32(vals, sh));
            assert_eq!(sll, [10, 40, 3840, 0, 0, 0, 1120, 5242880]);
            let srl: [u32; 8] = core::mem::transmute(_mm256_srlv_epi32(vals, sh));
            assert_eq!(srl, [10, 10, 0, 0, 0, 0, 4, 0]);
            let sx: __m256i = core::mem::transmute([
                10u8, 20, 30, 40, 255, 0, 100, 200, 0, 1, 2, 3, 4, 5, 6, 7,
                255, 255, 0, 0, 1, 2, 3, 4, 50, 50, 50, 50, 50, 50, 50, 50,
            ]);
            let sy: __m256i = core::mem::transmute([
                15u8, 10, 30, 50, 0, 255, 50, 150, 10, 10, 10, 10, 10, 10, 10, 10,
                0, 0, 255, 255, 1, 2, 3, 4, 49, 51, 48, 52, 47, 53, 46, 54,
            ]);
            let sad: [u64; 4] = core::mem::transmute(_mm256_sad_epu8(sx, sy));
            assert_eq!(sad, [635, 52, 1020, 20]);
            let u: __m256i = core::mem::transmute([
                255u8, 255, 255, 255, 10, 20, 200, 100, 0, 1, 2, 3, 4, 5, 6, 7,
                250, 250, 250, 250, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
            ]);
            let s: __m256i = core::mem::transmute([
                127i8, 127, -128, -128, 3, -2, 1, -3, 5, -5, 10, 20, -1, 2, 0, -1,
                127, 127, -128, -128, 2, 3, -1, 1, 4, -4, 5, -5, 1, 1, -2, 2,
            ]);
            let m: [i16; 16] = core::mem::transmute(_mm256_maddubs_epi16(u, s));
            assert_eq!(m, [32767, -32768, -10, -100, -5, 80, 6, -7, 32767, -32768, 28, 1, -4, -5, 27, 2]);
            _mm256_zeroupper();
        }
        unsafe { f(); }
    }
    if is_x86_feature_detected!("aes") {
        #[target_feature(enable = "aes")]
        unsafe fn f() {
            let st = _mm_setr_epi32(0x3243f6a8_u32 as i32, 0x885a308d_u32 as i32, 0x313198a2_u32 as i32, 0xe0370734_u32 as i32);
            let rk = _mm_setr_epi32(0x2b7e1516_u32 as i32, 0x28aed2a6_u32 as i32, 0xabf71588_u32 as i32, 0x09cf4f3c_u32 as i32);
            let kga: [u8; 16] = core::mem::transmute(_mm_aeskeygenassist_si128(rk, 0x01));
            assert_eq!(kga, [0x24, 0xb5, 0xe4, 0x34, 0xb4, 0xe4, 0x34, 0x24, 0xeb, 0x84, 0x8a, 0x01, 0x85, 0x8a, 0x01, 0xeb]);
            let enc = _mm_aesenc_si128(st, rk);
            let encl = _mm_aesenclast_si128(enc, rk);
            let imc = _mm_aesimc_si128(rk);
            let dec = _mm_aesdec_si128(encl, imc);
            let decl = _mm_aesdeclast_si128(dec, rk);
            assert_eq!(core::mem::transmute::<__m128i, [u8; 16]>(enc), [0xa3, 0x6c, 0x15, 0x6c, 0x6f, 0x95, 0xff, 0x55, 0x76, 0x54, 0x6b, 0xa9, 0xb3, 0xcd, 0xa0, 0x48]);
            assert_eq!(core::mem::transmute::<__m128i, [u8; 16]>(encl), [0x1c, 0x3f, 0x01, 0x79, 0x0e, 0xf2, 0x4e, 0x78, 0xb0, 0xa8, 0xae, 0x57, 0x51, 0x1f, 0xd9, 0xda]);
            assert_eq!(core::mem::transmute::<__m128i, [u8; 16]>(imc), [0x7b, 0xeb, 0xbf, 0x79, 0x4d, 0xcc, 0xba, 0xc9, 0xdd, 0x97, 0x3b, 0xb0, 0x51, 0x3d, 0xd3, 0x0a]);
            assert_eq!(core::mem::transmute::<__m128i, [u8; 16]>(dec), [0x8f, 0x3f, 0xd1, 0x47, 0x52, 0x5c, 0x16, 0x27, 0x8c, 0xd5, 0x92, 0x81, 0x1c, 0xe0, 0x54, 0x1b]);
            assert_eq!(core::mem::transmute::<__m128i, [u8; 16]>(decl), [0x65, 0xb5, 0x0a, 0x16, 0xee, 0xf7, 0x53, 0xb9, 0x78, 0xb2, 0xa6, 0xef, 0xf8, 0xfa, 0x30, 0x1f]);
        }
        unsafe { f(); }
    }
    let mut out = 0u64;
    let c = _addcarry_u64(1, u64::MAX, 0, &mut out);
    assert_eq!((c, out), (1, 0));
    let b = _subborrow_u64(0, 0, 1, &mut out);
    assert_eq!((b, out), (1, u64::MAX));
    println!("x86_crypto_simd ok");
}
