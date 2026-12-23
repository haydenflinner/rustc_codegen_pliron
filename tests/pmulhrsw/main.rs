//! `pmulhrsw` (`llvm.x86.ssse3.pmul.hr.sw.128`, `llvm.x86.avx2.pmul.hr.sw`)
//! against a scalar model. Both were `ud2` stubs until 2026-12-23
//! (zune-jpeg's AVX2 IDCT: image's tests died with SIGILL on x86-64).
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

fn model(a: i16, b: i16) -> i16 {
    ((((a as i32 * b as i32) >> 14) + 1) >> 1) as i16
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn ssse3(a: &[i16; 8], b: &[i16; 8]) -> [i16; 8] {
    let r = _mm_mulhrs_epi16(
        _mm_loadu_si128(a.as_ptr().cast()),
        _mm_loadu_si128(b.as_ptr().cast()),
    );
    let mut o = [0i16; 8];
    _mm_storeu_si128(o.as_mut_ptr().cast(), r);
    o
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2(a: &[i16; 16], b: &[i16; 16]) -> [i16; 16] {
    let r = _mm256_mulhrs_epi16(
        _mm256_loadu_si256(a.as_ptr().cast()),
        _mm256_loadu_si256(b.as_ptr().cast()),
    );
    let mut o = [0i16; 16];
    _mm256_storeu_si256(o.as_mut_ptr().cast(), r);
    o
}

fn main() {
    let edge = [i16::MIN, i16::MIN + 1, -16385, -16384, -1, 0, 1, 2, 16383, 16384, i16::MAX - 1, i16::MAX];
    let mut vals: Vec<i16> = edge.to_vec();
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..500 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        vals.push(s as i16);
    }
    let (mut bad, mut hash) = (0u32, 0xcbf2_9ce4_8422_2325u64);
    #[cfg(target_arch = "x86_64")]
    {
        let sse = std::is_x86_feature_detected!("ssse3");
        let avx = std::is_x86_feature_detected!("avx2");
        for (i, &x) in vals.iter().enumerate() {
            let mut a = [0i16; 16];
            let mut b = [0i16; 16];
            for k in 0..16 {
                a[k] = x;
                b[k] = vals[(i * 7 + k * 31) % vals.len()];
            }
            let mut got = [0i16; 16];
            if avx {
                got = unsafe { avx2(&a, &b) };
            } else if sse {
                let lo = unsafe { ssse3(a[..8].try_into().unwrap(), b[..8].try_into().unwrap()) };
                let hi = unsafe { ssse3(a[8..].try_into().unwrap(), b[8..].try_into().unwrap()) };
                got[..8].copy_from_slice(&lo);
                got[8..].copy_from_slice(&hi);
            } else {
                for k in 0..16 {
                    got[k] = model(a[k], b[k]);
                }
            }
            if sse {
                let lo = unsafe { ssse3(a[..8].try_into().unwrap(), b[..8].try_into().unwrap()) };
                for k in 0..8 {
                    bad += (lo[k] != model(a[k], b[k])) as u32;
                }
            }
            for k in 0..16 {
                bad += (got[k] != model(a[k], b[k])) as u32;
                hash = (hash ^ got[k] as u16 as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    println!("pmulhrsw hash {hash:016x} mismatches {bad}");
}
