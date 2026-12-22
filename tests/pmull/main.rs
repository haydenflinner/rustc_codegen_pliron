// Polynomial (carry-less) multiplies on aarch64: `vmull_p64` (crc32fast's
// PMULL path since 1.5.6, behind `has_pmull()`) and `vmull_p8`. Each result
// is checked against a scalar model; the output must equal stock rustc's.
// Until 2026-12-22 both intrinsics' stubs were `brk #1`: the program trapped.
#[cfg(target_arch = "aarch64")]
mod t {
    use std::arch::aarch64::*;
    use std::hint::black_box;

    fn clmul64(a: u64, b: u64) -> u128 {
        let mut r = 0u128;
        for i in 0..64 {
            if (b >> i) & 1 == 1 {
                r ^= (a as u128) << i;
            }
        }
        r
    }

    fn clmul8(a: u8, b: u8) -> u16 {
        let mut r = 0u16;
        for i in 0..8 {
            if (b >> i) & 1 == 1 {
                r ^= (a as u16) << i;
            }
        }
        r
    }

    #[target_feature(enable = "neon,aes")]
    unsafe fn p64(a: u64, b: u64) -> u128 {
        vmull_p64(a, b)
    }

    #[target_feature(enable = "neon")]
    unsafe fn p8(a: [u8; 8], b: [u8; 8]) -> [u16; 8] {
        let r = vmull_p8(vld1_p8(a.as_ptr()), vld1_p8(b.as_ptr()));
        let mut o = [0u16; 8];
        vst1q_p16(o.as_mut_ptr(), r);
        o
    }

    pub fn main() {
        if !std::arch::is_aarch64_feature_detected!("aes") {
            println!("no pmull");
            return;
        }
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut bad, mut h) = (0u32, 0u128);
        for i in 0..20_000u64 {
            let (a, b) = match i {
                0 => (0, 0),
                1 => (u64::MAX, u64::MAX),
                2 => (1 << 63, 1 << 63),
                _ => (rnd(), rnd()),
            };
            let r = unsafe { p64(black_box(a), black_box(b)) };
            bad += (r != clmul64(a, b)) as u32;
            h = h.rotate_left(5) ^ r;
            let (a8, b8) = (rnd().to_le_bytes(), rnd().to_le_bytes());
            let r8 = unsafe { p8(black_box(a8), black_box(b8)) };
            for k in 0..8 {
                bad += (r8[k] != clmul8(a8[k], b8[k])) as u32;
                h ^= (r8[k] as u128) << (16 * k);
            }
        }
        println!("mismatches {bad} hash {h:032x}");
    }
}

fn main() {
    #[cfg(target_arch = "aarch64")]
    t::main();
}
