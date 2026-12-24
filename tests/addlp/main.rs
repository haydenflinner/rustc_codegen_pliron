// PLIRON_NEON_ADDLP: `vpaddlq_*` / `vpadalq_*` (pairwise add long, plain
// and accumulating, unsigned and signed) inline instead of calls to their
// stubs (simd-adler32's NEON `update`). Every lane pattern from an LCG plus
// the extremes; the output must equal stock rustc's.
#[cfg(target_arch = "aarch64")]
fn run() -> u64 {
    use core::arch::aarch64::*;
    use std::hint::black_box;
    let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h: u64 = 0;
    let mut next = || {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        s
    };
    for it in 0..4000u32 {
        let mut b = [0u8; 16];
        let mut w = [0u16; 8];
        for (i, x) in b.iter_mut().enumerate() {
            *x = match it % 5 {
                0 => 255,
                1 => if i % 2 == 0 { 0x80 } else { 0x7f },
                _ => next() as u8,
            };
        }
        for x in w.iter_mut() {
            *x = if it % 7 == 0 { 0xffff } else { next() as u16 };
        }
        unsafe {
            let v8 = black_box(vld1q_u8(b.as_ptr()));
            let v16 = black_box(vld1q_u16(w.as_ptr()));
            let a16 = black_box(vld1q_u16(w.as_ptr()));
            let a32 = black_box(vreinterpretq_u32_u16(vld1q_u16(w.as_ptr())));
            let r = [
                vreinterpretq_u64_u16(vpaddlq_u8(v8)),
                vreinterpretq_u64_u32(vpaddlq_u16(v16)),
                vreinterpretq_u64_s16(vpaddlq_s8(vreinterpretq_s8_u8(v8))),
                vreinterpretq_u64_s32(vpaddlq_s16(vreinterpretq_s16_u16(v16))),
                vreinterpretq_u64_u16(vpadalq_u8(a16, v8)),
                vreinterpretq_u64_u32(vpadalq_u16(a32, v16)),
                vreinterpretq_u64_s16(vpadalq_s8(vreinterpretq_s16_u16(a16), vreinterpretq_s8_u8(v8))),
                vreinterpretq_u64_s32(vpadalq_s16(vreinterpretq_s32_u32(a32), vreinterpretq_s16_u16(v16))),
            ];
            for (k, x) in r.iter().enumerate() {
                let lo = vgetq_lane_u64(*x, 0);
                let hi = vgetq_lane_u64(*x, 1);
                h = (h ^ lo.rotate_left(k as u32)).wrapping_mul(0x100000001b3) ^ hi;
            }
        }
    }
    h
}

#[cfg(not(target_arch = "aarch64"))]
fn run() -> u64 {
    0
}

fn main() {
    println!("{:016x}", run());
}
