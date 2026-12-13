// x86 SHA-NI intrinsics must lower to the hardware sha256 instructions,
// not their multi-dozen-operation scalar expansion. The exact vectors are
// stdarch's `_mm_sha256*` tests.
#[cfg(target_arch = "x86_64")]
mod x64 {
    pub use std::arch::x86_64::*;

    #[target_feature(enable = "sha")]
    pub unsafe fn ops() -> (u128, u128, u128) {
        let a = _mm_set_epi64x(0xe9b5dba5b5c0fbcfu64 as i64, 0x71374491428a2f98u64 as i64);
        let b = _mm_set_epi64x(0xab1c5ed5923f82a4u64 as i64, 0x59f111f13956c25bu64 as i64);
        let k = _mm_set_epi64x(0, 0x12835b01d807aa98u64 as i64);
        (
            std::mem::transmute::<__m128i, u128>(_mm_sha256msg1_epu32(a, b)),
            std::mem::transmute::<__m128i, u128>(_mm_sha256msg2_epu32(a, b)),
            std::mem::transmute::<__m128i, u128>(_mm_sha256rnds2_epu32(a, b, k)),
        )
    }
}
#[cfg(target_arch = "x86_64")]
fn main() {
    let expect = |hi: u64, lo: u64| unsafe {
        std::mem::transmute::<x64::__m128i, u128>(x64::_mm_set_epi64x(hi as i64, lo as i64))
    };
    if std::arch::is_x86_feature_detected!("sha") {
        let (m1, m2, r2) = unsafe { x64::ops() };
        assert_eq!(m1, expect(0xeb84973fd5cda67d, 0x2857b88f406b09ee));
        assert_eq!(m2, expect(0xb58777ce887fd851, 0x15d1ec8b73ac8450));
        assert_eq!(r2, expect(0xd3063037effb15ea, 0x187ee3db0d6d1d19));
        println!("shani ok");
    } else {
        println!("shani: skipped (no sha)");
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    println!("shani: skipped (not x86_64)");
}
