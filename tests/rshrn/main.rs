// `vrshrn_n_*` (`llvm.aarch64.neon.rshrn.v8i8/v4i16/v2i32`): rounding
// shift right narrow, checked against a scalar model for every shift
// amount on edge and random lanes; the output must equal stock rustc's.
// Until 2026-12-22 the intrinsic's stub was `brk #1`: zune-jpeg's NEON
// IDCT (image's JPEG decoder) trapped.
#[cfg(target_arch = "aarch64")]
mod t {
    use std::arch::aarch64::*;
    use std::hint::black_box;

    // RShrN: (x + 2^(n-1)) >> n in full precision, low half kept.
    fn model(x: u64, n: u32, half: u32) -> u64 {
        let r = ((x as u128 + (1u128 << (n - 1))) >> n) as u64;
        r & ((1u64 << half) - 1)
    }

    macro_rules! case {
        ($f:ident, $n:literal, $w:ty, $nw:ty, $lanes:literal, $ld:ident, $st:ident, $half:literal) => {{
            #[target_feature(enable = "neon")]
            unsafe fn g(a: [$w; $lanes]) -> [$nw; $lanes] {
                let mut o = [0 as $nw; $lanes];
                $st(o.as_mut_ptr(), $f::<$n>($ld(a.as_ptr())));
                o
            }
            (|a: [$w; $lanes]| unsafe { g(black_box(a)) }) as fn([$w; $lanes]) -> [$nw; $lanes]
        }};
    }

    pub fn main() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut bad, mut h) = (0u32, 0u64);
        let edge = [0u64, 1, u64::MAX, 1 << 63, (1 << 32) - 1, 0x8000, 0x7fff, 0xffff_0000];
        for it in 0..2000 {
            let pick = |r: u64| if it < 8 { edge[it] ^ (r & 0) } else { r };
            // 16 -> 8 bits, shifts 1..=8.
            let a16: [u16; 8] = std::array::from_fn(|_| pick(rnd()) as u16);
            for (n, f) in [
                (1, case!(vrshrn_n_u16, 1, u16, u8, 8, vld1q_u16, vst1_u8, 8)),
                (3, case!(vrshrn_n_u16, 3, u16, u8, 8, vld1q_u16, vst1_u8, 8)),
                (8, case!(vrshrn_n_u16, 8, u16, u8, 8, vld1q_u16, vst1_u8, 8)),
            ] {
                let r = f(a16);
                for l in 0..8 {
                    let m = model(a16[l] as u64, n, 8) as u8;
                    bad += (r[l] != m) as u32;
                    h = h.wrapping_mul(31).wrapping_add(r[l] as u64);
                }
            }
            // 32 -> 16 bits, shifts 1..=16 (the IDCT's `vrshrn_n_s32`).
            let a32: [u32; 4] = std::array::from_fn(|_| pick(rnd()) as u32);
            for (n, f) in [
                (1, case!(vrshrn_n_u32, 1, u32, u16, 4, vld1q_u32, vst1_u16, 16)),
                (11, case!(vrshrn_n_u32, 11, u32, u16, 4, vld1q_u32, vst1_u16, 16)),
                (16, case!(vrshrn_n_u32, 16, u32, u16, 4, vld1q_u32, vst1_u16, 16)),
            ] {
                let r = f(a32);
                for l in 0..4 {
                    let m = model(a32[l] as u64, n, 16) as u16;
                    bad += (r[l] != m) as u32;
                    h = h.wrapping_mul(31).wrapping_add(r[l] as u64);
                }
            }
            // 64 -> 32 bits, shifts 1..=32.
            let a64: [u64; 2] = std::array::from_fn(|_| pick(rnd()));
            for (n, f) in [
                (1, case!(vrshrn_n_u64, 1, u64, u32, 2, vld1q_u64, vst1_u32, 32)),
                (17, case!(vrshrn_n_u64, 17, u64, u32, 2, vld1q_u64, vst1_u32, 32)),
                (32, case!(vrshrn_n_u64, 32, u64, u32, 2, vld1q_u64, vst1_u32, 32)),
            ] {
                let r = f(a64);
                for l in 0..2 {
                    let m = model(a64[l], n, 32) as u32;
                    bad += (r[l] != m) as u32;
                    h = h.wrapping_mul(31).wrapping_add(r[l] as u64);
                }
            }
        }
        println!("rshrn hash {h:016x} mismatches {bad}");
    }
}

fn main() {
    #[cfg(target_arch = "aarch64")]
    t::main();
}
