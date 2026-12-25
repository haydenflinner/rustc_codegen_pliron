//! crc32fast's `calculate_pmull` (4, 8 and 16 streams of 16 bytes, dummy fold
//! constants), over lengths on both sides of each stream count's threshold
//! and every start offset mod 16. Stanza `pmulllane` compares the output
//! with stock rustc's under PLIRON_BITCAST_CHAIN, PLIRON_A64_PMULL_LANE and
//! the unroll knobs that take the 16-stream loop (PLIRON_UNROLL_SYMSEL,
//! PLIRON_UNROLL_GUARD, PLIRON_UNROLL_LOOPS).
use std::arch::aarch64 as arch;
const MIN_PMULL_BYTES: usize = 64; const FOLD_128: [u64;2]=[0x1234_5679,0x9abc_def1]; const FOLD_256: [u64;2]=[0x2234_5679,0xaabc_def1]; const FOLD_512: [u64;2]=[0x3234_5679,0xbabc_def1]; const FOLD_1024: [u64;2]=[0x4234_5679,0xcabc_def1]; const FOLD_2048: [u64;2]=[0x5234_5679,0xdabc_def1];
fn quad(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap())
}

/// Folds `data` with as many 128-bit streams as pay for their setup and collapse at its length:
/// each fold of a stream waits for the last, so more streams keep more `PMULL`s in flight. The
/// crossovers are an Apple M4's. `data` holds at least `MIN_PMULL_BYTES`.
#[target_feature(enable = "crc", enable = "aes")]
unsafe fn calculate_pmull(crc: u32, data: &[u8]) -> u32 {
    debug_assert!(data.len() >= MIN_PMULL_BYTES);
    match data.len() {
        0..=255 => fold_streams::<4>(crc, data, FOLD_512),
        256..=4095 => fold_streams::<8>(crc, data, FOLD_1024),
        _ => fold_streams::<16>(crc, data, FOLD_2048),
    }
}

/// `N` streams of 16 bytes each are folded forward by `16 * N` bytes (`k`) with carry-less
/// multiplies until fewer than that remain, then halved (each fold of a half into the other a
/// level of latency, not a fold of every stream in turn) down to one, absorbing what remains of
/// the input on the way. What is left is 16 bytes whose CRC (from a zero state), followed by the
/// last 0 to 15 bytes, is the CRC of the whole. `data` holds at least `16 * N` bytes, and `N` is
/// 4, 8 or 16.
#[target_feature(enable = "crc", enable = "aes")]
#[inline]
unsafe fn fold_streams<const N: usize>(crc: u32, mut data: &[u8], k: [u64; 2]) -> u32 {
    let mut v = [arch::vdupq_n_u64(0); N];
    for x in v.iter_mut() {
        *x = load(&mut data);
    }
    // The CRC state (inverted, the internal form) goes into the first 4 bytes.
    v[0] = arch::veorq_u64(
        v[0],
        arch::vsetq_lane_u64::<0>(!crc as u64, arch::vdupq_n_u64(0)),
    );

    let k = keys(k);
    while data.len() >= 16 * N {
        for x in v.iter_mut() {
            *x = fold(*x, load(&mut data), k);
        }
    }

    // Fewer than `16 * N` bytes remain. Halve `2h` streams to `h` by folding each of the first
    // half `h` blocks forward into its partner, then let the `h` take `16 * h` more bytes if
    // there are that many: fewer than `16 * h` remain after each level. The levels are written
    // out: as a loop, the streams no longer stay in registers.
    macro_rules! halve {
        ($h:expr, $keys:expr) => {
            if N >= 2 * $h {
                let k = keys($keys);
                for i in 0..$h {
                    v[i] = fold(v[i], v[i + $h], k);
                }
                if data.len() >= 16 * $h {
                    for x in v[..$h].iter_mut() {
                        *x = fold(*x, load(&mut data), k);
                    }
                }
            }
        };
    }
    halve!(8, FOLD_1024);
    halve!(4, FOLD_512);
    halve!(2, FOLD_256);
    halve!(1, FOLD_128);

    let c = arch::__crc32d(0, arch::vgetq_lane_u64::<0>(v[0]));
    let c = arch::__crc32d(c, arch::vgetq_lane_u64::<1>(v[0]));
    !crc_tail(c, data)
}

/// Advances the internal (inverted) state `c` over the last 0 to 15 bytes: at most one each of
/// `crc32x`, `crc32w`, `crc32h` and `crc32b`, rather than a `crc32b` for each.
#[target_feature(enable = "crc")]
#[inline]
unsafe fn crc_tail(mut c: u32, mut data: &[u8]) -> u32 {
    // Often there's none: without this, the 4-stream kernel runs 64 bytes 28% slower.
    if data.is_empty() {
        return c;
    }
    if data.len() >= 8 {
        c = arch::__crc32d(c, quad(data, 0));
        data = &data[8..];
    }
    if data.len() >= 4 {
        c = arch::__crc32w(c, u32::from_le_bytes(data[..4].try_into().unwrap()));
        data = &data[4..];
    }
    if data.len() >= 2 {
        c = arch::__crc32h(c, u16::from_le_bytes(data[..2].try_into().unwrap()));
        data = &data[2..];
    }
    if let Some(&b) = data.first() {
        c = arch::__crc32b(c, b);
    }
    c
}

/// The two fold constants as a vector, low lane first.
#[inline(always)]
unsafe fn keys(k: [u64; 2]) -> arch::uint64x2_t {
    arch::vld1q_u64(k.as_ptr())
}

/// Folds `a` forward by the distance `k` is for and adds it to `b`: `a.lo * k.lo + a.hi * k.hi +
/// b`, carry-less.
#[target_feature(enable = "aes")]
#[inline]
unsafe fn fold(a: arch::uint64x2_t, b: arch::uint64x2_t, k: arch::uint64x2_t) -> arch::uint64x2_t {
    let lo = arch::vmull_p64(arch::vgetq_lane_u64::<0>(a), arch::vgetq_lane_u64::<0>(k));
    let hi = arch::vmull_high_p64(
        arch::vreinterpretq_p64_u64(a),
        arch::vreinterpretq_p64_u64(k),
    );
    arch::veorq_u64(
        b,
        arch::veorq_u64(
            arch::vreinterpretq_u64_p128(lo),
            arch::vreinterpretq_u64_p128(hi),
        ),
    )
}

/// Loads the next 16 bytes of `a`, little-endian lanes, and advances `a` past them.
#[inline(always)]
unsafe fn load(a: &mut &[u8]) -> arch::uint64x2_t {
    // Indexing `a[..16]` first makes a miscounted length panic instead of reading out of bounds;
    // the callers' loop conditions imply it, so the check compiles away.
    let r = arch::vreinterpretq_u64_u8(arch::vld1q_u8(a[..16].as_ptr()));
    *a = &a[16..];
    r
}
fn main() {
    let data: Vec<u8> = (0..9000usize).map(|i| (i * 131 + (i >> 5)) as u8).collect();
    let mut h = 0u64;
    for n in [64usize, 79, 100, 255, 256, 271, 1000, 4095, 4096, 4111, 5000, 8191] {
        let mut c = 0u32;
        for off in 0..16 {
            c = unsafe { calculate_pmull(c, std::hint::black_box(&data[off..off + n])) };
        }
        println!("{n} {c:08x}");
        h = h.wrapping_mul(31).wrapping_add(c as u64);
    }
    println!("hash {h:016x}");
}
