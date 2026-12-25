// `vmull_p64` on lanes of vectors (crc32fast's PMULL folds): with
// PLIRON_BITCAST_CHAIN and PLIRON_A64_PMULL_LANE the `p128` round trip and
// the lane extracts stay in vector registers (`pmull`, `pmull2`). Every
// shape against a carry-less multiply model.
#[cfg(target_arch = "aarch64")]
mod t {
    use std::arch::aarch64::*;

    fn clmul(a: u64, b: u64) -> u128 {
        let mut r = 0u128;
        for i in 0..64 {
            if (b >> i) & 1 == 1 {
                r ^= (a as u128) << i;
            }
        }
        r
    }

    fn lanes(v: uint64x2_t) -> [u64; 2] {
        unsafe { [vgetq_lane_u64::<0>(v), vgetq_lane_u64::<1>(v)] }
    }

    fn vec(lo: u64, hi: u64) -> uint64x2_t {
        unsafe { vcombine_u64(vcreate_u64(lo), vcreate_u64(hi)) }
    }

    fn u128v(x: u128) -> [u64; 2] {
        [x as u64, (x >> 64) as u64]
    }

    /// crc32fast's `fold`: `a.lo * k.lo + a.hi * k.hi + b` (`pmull`, `pmull2`).
    #[target_feature(enable = "aes")]
    #[inline(never)]
    pub unsafe fn fold(a: uint64x2_t, b: uint64x2_t, k: uint64x2_t) -> uint64x2_t {
        let lo = vmull_p64(vgetq_lane_u64::<0>(a), vgetq_lane_u64::<0>(k));
        let hi = vmull_high_p64(vreinterpretq_p64_u64(a), vreinterpretq_p64_u64(k));
        veorq_u64(b, veorq_u64(vreinterpretq_u64_p128(lo), vreinterpretq_u64_p128(hi)))
    }

    /// Mixed lanes: `a.lo * k.hi` is neither `pmull` nor `pmull2` of `a, k`.
    #[target_feature(enable = "aes")]
    #[inline(never)]
    pub unsafe fn mixed(a: uint64x2_t, k: uint64x2_t) -> uint64x2_t {
        let x = vmull_p64(vgetq_lane_u64::<0>(a), vgetq_lane_u64::<1>(k));
        let y = vmull_p64(vgetq_lane_u64::<1>(a), vgetq_lane_u64::<0>(k));
        veorq_u64(vreinterpretq_u64_p128(x), vshlq_n_u64::<1>(vreinterpretq_u64_p128(y)))
    }

    /// One lane operand, one scalar.
    #[target_feature(enable = "aes")]
    #[inline(never)]
    pub unsafe fn half(a: uint64x2_t, s: u64) -> uint64x2_t {
        let x = vmull_p64(vgetq_lane_u64::<0>(a), s);
        let y = vmull_p64(s ^ 0x5a5a, vgetq_lane_u64::<0>(a));
        veorq_u64(vreinterpretq_u64_p128(x), vreinterpretq_u64_p128(y))
    }

    pub fn run() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut bad, mut h) = (0u32, 0u64);
        let mut acc = vec(1, 2);
        for _ in 0..4000 {
            let (a0, a1, b0, b1, k0, k1, sc) = (next(), next(), next(), next(), next(), next(), next());
            let (a, b, k) = (vec(a0, a1), vec(b0, b1), vec(k0, k1));
            let f = lanes(unsafe { fold(a, b, k) });
            let w = clmul(a0, k0) ^ clmul(a1, k1) ^ (b0 as u128 | (b1 as u128) << 64);
            bad += (f != u128v(w)) as u32;
            let m = lanes(unsafe { mixed(a, k) });
            let y = u128v(clmul(a1, k0));
            let wm = u128v(clmul(a0, k1));
            bad += (m != [wm[0] ^ (y[0] << 1), wm[1] ^ (y[1] << 1)]) as u32;
            let hv = lanes(unsafe { half(a, sc) });
            bad += (hv != u128v(clmul(a0, sc) ^ clmul(sc ^ 0x5a5a, a0))) as u32;
            // A folding chain, as crc32fast runs it.
            acc = unsafe { fold(acc, a, k) };
            for x in f.iter().chain(m.iter()).chain(hv.iter()) {
                h = (h ^ x).wrapping_mul(0x100_0000_01b3);
            }
        }
        let l = lanes(acc);
        println!("hash {h:016x} acc {:016x} {:016x}", l[0], l[1]);
        println!("mismatches {bad}");
    }
}

fn main() {
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("aes") {
        t::run();
    }
}
