//! Canonical Hacker's Delight (Warren, 2nd ed.) coverage battery.
//!
//! 40 small functions written the way real user code writes them (branches,
//! loops, bit-twiddling expressions), plus intrinsic and known-covered
//! control shapes (`divconst`, `lowbit`). Every shape uses `#[no_mangle]`
//! and `#[inline(never)]` so `harness/hd_audit.py` can measure exact static
//! instruction counts from `llvm-objdump -d` for straight-line shapes and
//! exact dynamic instruction counts (via `/usr/bin/time -l` or `perf stat`)
//! for loop shapes.
//!
//! Modes:
//!   check              run every shape on edge-case inputs and print FNV-1a hashes
//!   list               print `<name>\t<category>\t<kind>\t<hd_ref>` per shape
//!   bench <name> <n>   run `<name>` `<n>` times on deterministic inputs (black_box)

use std::env;
use std::hint::black_box;

// ============================================================================
// Group A: Branchless abs / min / max / sign (HD ch. 2, §2-4, §2-8, §2-12)
// ============================================================================

/// HD §2-4: absolute value via branch (user code).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_abs_branch(x: i64) -> i64 {
    if x < 0 { x.wrapping_neg() } else { x }
}

/// HD §2-4: branchless absolute value: `(x ^ (x >> 63)) - (x >> 63)`.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_abs_hack(x: i64) -> i64 {
    let y = x >> 63;
    (x ^ y).wrapping_sub(y)
}

/// Control (HD §2-4): `i64::wrapping_abs` intrinsic/library form.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_abs_intrinsic(x: i64) -> i64 {
    x.wrapping_abs()
}

/// HD §2-8: sign function via branches (user code).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_sign_branch(x: i64) -> i64 {
    if x < 0 {
        -1
    } else if x > 0 {
        1
    } else {
        0
    }
}

/// HD §2-8: branchless sign function: `(x >> 63) | (((-x) as u64) >> 63)`.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_sign_hack(x: i64) -> i64 {
    (x >> 63) | (((x.wrapping_neg() as u64) >> 63) as i64)
}

/// HD §2-12: signed min via branch (user code).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_min_branch(x: i64, y: i64) -> i64 {
    if x < y { x } else { y }
}

/// HD §2-12: branchless signed min: `y ^ ((x ^ y) & -((x < y) as i64))`.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_min_hack(x: i64, y: i64) -> i64 {
    y ^ ((x ^ y) & 0i64.wrapping_sub((x < y) as i64))
}

/// HD §2-12: branchless unsigned max: `x ^ ((x ^ y) & -((x < y) as u64))`.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_max_hack_u64(x: u64, y: u64) -> u64 {
    x ^ ((x ^ y) & 0u64.wrapping_sub((x < y) as u64))
}

// ============================================================================
// Group B: Average, sign-extension, conditional neg, predicates (HD ch. 2)
// ============================================================================

/// HD §2-5: overflow-free floor average of two unsigned integers.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_avg_floor_u64(x: u64, y: u64) -> u64 {
    (x & y).wrapping_add((x ^ y) >> 1)
}

/// HD §2-5: overflow-free ceiling average of two unsigned integers.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_avg_ceil_u64(x: u64, y: u64) -> u64 {
    (x | y).wrapping_sub((x ^ y) >> 1)
}

/// HD §2-6: sign extension from 8 bits to 64 bits via shift pair.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_sext_8to64_shift(x: u64) -> i64 {
    ((x << 56) as i64) >> 56
}

/// HD §2-6: sign extension from 12 bits via mask/xor/sub.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_sext_12to64_xor(x: u64) -> i64 {
    let m = 1u64 << 11;
    (((x & 0xfff) ^ m).wrapping_sub(m)) as i64
}

/// HD §2-12: branchless conditional negation based on bit 0 of `flag`.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_cond_neg_hack(x: i64, flag: u64) -> i64 {
    let m = (flag & 1).wrapping_neg() as i64;
    (x ^ m).wrapping_sub(m)
}

/// HD §2-12: comparison predicate `x == 0` as 0/1 without compare/branch.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_pred_eq_zero_hack(x: u64) -> u64 {
    ((x | x.wrapping_neg()) >> 63) ^ 1
}

/// HD §2-12: comparison predicate `x < y` (unsigned) via carry/borrow formula.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_pred_ult_hack(x: u64, y: u64) -> u64 {
    ((!x & y) | ((!x | y) & x.wrapping_sub(y))) >> 63
}

// ============================================================================
// Group C: Rightmost-bit isolation / manipulation (HD ch. 2, §2-1)
// ============================================================================

/// HD §2-1: turn off the rightmost 1-bit (`x & (x - 1)`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_clear_lowbit(x: u64) -> u64 {
    x & x.wrapping_sub(1)
}

/// HD §2-1: test whether `x` is a power of two (nonzero).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_is_pow2_nz(x: u64) -> bool {
    x != 0 && (x & x.wrapping_sub(1)) == 0
}

/// HD §2-1: isolate the rightmost 1-bit (`x & -x`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_isolate_lowbit(x: u64) -> u64 {
    x & x.wrapping_neg()
}

/// HD §2-1: create a word with 1s at trailing-zero positions (`!x & (x - 1)`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_mask_trail_zeros(x: u64) -> u64 {
    !x & x.wrapping_sub(1)
}

/// HD §2-1: turn on the rightmost 0-bit (`x | (x + 1)`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_set_lowzero(x: u64) -> u64 {
    x | x.wrapping_add(1)
}

// ============================================================================
// Group D: Power-of-2 rounding, alignment, next/prev pow2 (HD ch. 3, §3-1..§3-2)
// ============================================================================

/// HD §3-1: round up to next multiple of 64.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_round_up_pow2(x: u64) -> u64 {
    x.wrapping_add(63) & !63u64
}

/// HD §3-2 (`clp2`): round up to next power of 2 by bit smearing.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_next_pow2_smear(x: u64) -> u64 {
    let mut v = x.wrapping_sub(1);
    v |= v >> 1;
    v |= v >> 2;
    v |= v >> 4;
    v |= v >> 8;
    v |= v >> 16;
    v |= v >> 32;
    v.wrapping_add(1)
}

/// Control (HD §3-2): next power of 2 via `checked_next_power_of_two` (uses `clz`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_next_pow2_intrinsic(x: u64) -> u64 {
    if x == 0 {
        0
    } else {
        x.checked_next_power_of_two().unwrap_or(0)
    }
}

/// HD §3-2 (`flp2`): round down to previous power of 2 by bit smearing.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_prev_pow2_smear(mut x: u64) -> u64 {
    x |= x >> 1;
    x |= x >> 2;
    x |= x >> 4;
    x |= x >> 8;
    x |= x >> 16;
    x |= x >> 32;
    x.wrapping_sub(x >> 1)
}

// ============================================================================
// Group E: Rotate idioms (HD ch. 2, shift-or patterns)
// ============================================================================

/// HD §2-11: rotate left by constant 13 using shift/or.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_rotl_const(x: u64) -> u64 {
    (x << 13) | (x >> 51)
}

/// HD §2-11: safe variable rotate left using masked shift/or.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_rotl_var(x: u64, k: u32) -> u64 {
    let s = k & 63;
    (x << s) | (x >> (64u32.wrapping_sub(s) & 63))
}

/// Control (HD §2-11): `u64::rotate_left` intrinsic.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_rotl_intrinsic(x: u64, k: u32) -> u64 {
    x.rotate_left(k)
}

// ============================================================================
// Group F: Bit-count, parity, ctz, clz, lowbit loops (HD ch. 5, §5-1..§5-4)
// ============================================================================

/// HD §5-1: Kernighan's population count loop (`x &= x - 1`).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_popcnt_kernighan(mut x: u64) -> u32 {
    let mut c = 0u32;
    while x != 0 {
        x &= x.wrapping_sub(1);
        c += 1;
    }
    c
}

/// HD §5-1 (Fig. 5-2): parallel SWAR population count.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_popcnt_swar(mut x: u64) -> u32 {
    x = x.wrapping_sub((x >> 1) & 0x5555_5555_5555_5555);
    x = (x & 0x3333_3333_3333_3333).wrapping_add((x >> 2) & 0x3333_3333_3333_3333);
    x = x.wrapping_add(x >> 4) & 0x0f0f_0f0f_0f0f_0f0f;
    (x.wrapping_mul(0x0101_0101_0101_0101) >> 56) as u32
}

/// Control (HD §5-1): `u64::count_ones` intrinsic.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_popcnt_intrinsic(x: u64) -> u32 {
    x.count_ones()
}

/// HD §5-2: parity via bit-clearing loop.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_parity_loop(mut x: u64) -> u32 {
    let mut p = 0u32;
    while x != 0 {
        p ^= 1;
        x &= x.wrapping_sub(1);
    }
    p
}

/// HD §5-2: parallel XOR-fold parity.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_parity_xorfold(mut x: u64) -> u32 {
    x ^= x >> 32;
    x ^= x >> 16;
    x ^= x >> 8;
    x ^= x >> 4;
    x ^= x >> 2;
    x ^= x >> 1;
    (x & 1) as u32
}

/// HD §5-4: count trailing zeros loop.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_ctz_loop(mut x: u64) -> u32 {
    if x == 0 {
        return 64;
    }
    let mut n = 0u32;
    while (x & 1) == 0 {
        n += 1;
        x >>= 1;
    }
    n
}

/// Control (HD §5-4): `u64::trailing_zeros` intrinsic.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_ctz_intrinsic(x: u64) -> u32 {
    x.trailing_zeros()
}

/// HD §5-3: count leading zeros loop.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_clz_loop(mut x: u64) -> u32 {
    if x == 0 {
        return 64;
    }
    let mut n = 0u32;
    while (x & (1u64 << 63)) == 0 {
        n += 1;
        x <<= 1;
    }
    n
}

/// Control (HD §5-3): `u64::leading_zeros` intrinsic.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_clz_intrinsic(x: u64) -> u32 {
    x.leading_zeros()
}

/// Control (`lowbit.rs`, HD §2-1 / OOPSLA'26): isolate lowest set bit via `while n % (lb*2) == 0`.
/// Defined for `n != 0 && n != (1 << 63)` (other inputs wrap divisor to 0 and trap).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_lowbit_loop(n: u64) -> u64 {
    let mut lb = 1u64;
    while n % lb.wrapping_mul(2) == 0 {
        lb = lb.wrapping_mul(2);
    }
    lb
}

// ============================================================================
// Group G: Division / remainder by small constants (control — `divconst.rs`)
// ============================================================================

/// Control (`divconst.rs`, HD §10-8): unsigned division by 3.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_udiv_c3(x: u64) -> u64 {
    x / 3
}

/// Control (`divconst.rs`, HD §10-8): unsigned remainder by 7 (`is_add` magic case).
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_urem_c7(x: u64) -> u64 {
    x % 7
}

/// Control (`divconst.rs`, HD §10-3): signed division by 10.
#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_sdiv_c10(x: i64) -> i64 {
    x / 10
}

// ============================================================================
// Metadata, correctness checker, and dynamic loop benchmark driver
// ============================================================================

struct ShapeMeta {
    name: &'static str,
    category: &'static str,
    kind: &'static str, // "straight" or "loop"
    hd_ref: &'static str,
}

const SHAPES: &[ShapeMeta] = &[
    ShapeMeta { name: "hd_abs_branch",          category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-4" },
    ShapeMeta { name: "hd_abs_hack",            category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-4" },
    ShapeMeta { name: "hd_abs_intrinsic",       category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-4 (ctrl)" },
    ShapeMeta { name: "hd_sign_branch",         category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-8" },
    ShapeMeta { name: "hd_sign_hack",           category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-8" },
    ShapeMeta { name: "hd_min_branch",          category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_min_hack",            category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_max_hack_u64",        category: "abs/min/max/sign", kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_avg_floor_u64",       category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-5" },
    ShapeMeta { name: "hd_avg_ceil_u64",        category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-5" },
    ShapeMeta { name: "hd_sext_8to64_shift",    category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-6" },
    ShapeMeta { name: "hd_sext_12to64_xor",     category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-6" },
    ShapeMeta { name: "hd_cond_neg_hack",       category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_pred_eq_zero_hack",   category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_pred_ult_hack",       category: "avg/sext/pred",    kind: "straight", hd_ref: "HD §2-12" },
    ShapeMeta { name: "hd_clear_lowbit",        category: "rightmost-bit",    kind: "straight", hd_ref: "HD §2-1" },
    ShapeMeta { name: "hd_is_pow2_nz",          category: "rightmost-bit",    kind: "straight", hd_ref: "HD §2-1" },
    ShapeMeta { name: "hd_isolate_lowbit",      category: "rightmost-bit",    kind: "straight", hd_ref: "HD §2-1" },
    ShapeMeta { name: "hd_mask_trail_zeros",    category: "rightmost-bit",    kind: "straight", hd_ref: "HD §2-1" },
    ShapeMeta { name: "hd_set_lowzero",         category: "rightmost-bit",    kind: "straight", hd_ref: "HD §2-1" },
    ShapeMeta { name: "hd_round_up_pow2",       category: "pow2/align",       kind: "straight", hd_ref: "HD §3-1" },
    ShapeMeta { name: "hd_next_pow2_smear",     category: "pow2/align",       kind: "straight", hd_ref: "HD §3-2" },
    ShapeMeta { name: "hd_next_pow2_intrinsic", category: "pow2/align",       kind: "straight", hd_ref: "HD §3-2 (ctrl)" },
    ShapeMeta { name: "hd_prev_pow2_smear",     category: "pow2/align",       kind: "straight", hd_ref: "HD §3-2" },
    ShapeMeta { name: "hd_rotl_const",          category: "rotate",           kind: "straight", hd_ref: "HD §2-11" },
    ShapeMeta { name: "hd_rotl_var",            category: "rotate",           kind: "straight", hd_ref: "HD §2-11" },
    ShapeMeta { name: "hd_rotl_intrinsic",      category: "rotate",           kind: "straight", hd_ref: "HD §2-11 (ctrl)" },
    ShapeMeta { name: "hd_popcnt_kernighan",    category: "popcnt/parity",    kind: "loop",     hd_ref: "HD §5-1" },
    ShapeMeta { name: "hd_popcnt_swar",         category: "popcnt/parity",    kind: "straight", hd_ref: "HD §5-1 Fig 5-2" },
    ShapeMeta { name: "hd_popcnt_intrinsic",    category: "popcnt/parity",    kind: "straight", hd_ref: "HD §5-1 (ctrl)" },
    ShapeMeta { name: "hd_parity_loop",         category: "popcnt/parity",    kind: "loop",     hd_ref: "HD §5-2" },
    ShapeMeta { name: "hd_parity_xorfold",      category: "popcnt/parity",    kind: "straight", hd_ref: "HD §5-2" },
    ShapeMeta { name: "hd_ctz_loop",            category: "ctz/clz/lowbit",   kind: "loop",     hd_ref: "HD §5-4" },
    ShapeMeta { name: "hd_ctz_intrinsic",       category: "ctz/clz/lowbit",   kind: "straight", hd_ref: "HD §5-4 (ctrl)" },
    ShapeMeta { name: "hd_clz_loop",            category: "ctz/clz/lowbit",   kind: "loop",     hd_ref: "HD §5-3" },
    ShapeMeta { name: "hd_clz_intrinsic",       category: "ctz/clz/lowbit",   kind: "straight", hd_ref: "HD §5-3 (ctrl)" },
    ShapeMeta { name: "hd_lowbit_loop",         category: "ctz/clz/lowbit",   kind: "loop",     hd_ref: "HD §2-1 (lowbit ctrl)" },
    ShapeMeta { name: "hd_udiv_c3",             category: "divconst",         kind: "straight", hd_ref: "HD §10-8 (ctrl)" },
    ShapeMeta { name: "hd_urem_c7",             category: "divconst",         kind: "straight", hd_ref: "HD §10-8 (ctrl)" },
    ShapeMeta { name: "hd_sdiv_c10",            category: "divconst",         kind: "straight", hd_ref: "HD §10-3 (ctrl)" },
];

const U64_INPUTS: &[u64] = &[
    0,
    1,
    2,
    3,
    4,
    5,
    7,
    8,
    9,
    15,
    16,
    17,
    31,
    32,
    63,
    64,
    65,
    127,
    128,
    255,
    256,
    1023,
    1024,
    2047,
    2048,
    4095,
    4096,
    0x0000_0000_FFFF_FFFF,
    0x0000_0001_0000_0000,
    0x0000_0000_0000_8000,
    0x0000_0000_0080_0000,
    0x0000_0100_0000_0000,
    0x0001_0000_0000_0000,
    0x0100_0000_0000_0000,
    0x5555_5555_5555_5555,
    0xAAAA_AAAA_AAAA_AAAA,
    0x0F0F_0F0F_0F0F_0F0F,
    0x0123_4567_89AB_CDEF,
    0xFEDC_BA98_7654_3210,
    0x3FFF_FFFF_FFFF_FFFF,
    0x4000_0000_0000_0000,
    0x7FFF_FFFF_FFFF_FFFE,
    0x7FFF_FFFF_FFFF_FFFF,
    0x8000_0000_0000_0000,
    0x8000_0000_0000_0001,
    0xFFFF_FFFF_0000_0000,
    0xFFFF_FFFF_FFFF_FFFE,
    0xFFFF_FFFF_FFFF_FFFF,
    0x0000_0000_0000_007F,
    0x0000_0000_0000_0080,
    0x0000_0000_0000_07FF,
    0x0000_0000_0000_0800,
    0x0000_0000_0000_0FFF,
    0x0000_0000_0000_1000,
    0x0000_0000_0000_1234,
    0x0000_0000_0001_0000,
    0x0000_0000_000F_0000,
    0x0000_0000_8000_0000,
    0x0000_0000_8000_0001,
    0x0000_00FF_0000_0000,
    0x0000_8000_0000_0000,
    0x000F_0000_0000_0000,
    0x0100_0000_0000_0001,
    0x1000_0000_0000_0000,
];

const I64_INPUTS: &[i64] = &[
    0,
    1,
    -1,
    2,
    -2,
    3,
    -3,
    7,
    -7,
    8,
    -8,
    10,
    -10,
    15,
    -15,
    16,
    -16,
    63,
    -63,
    64,
    -64,
    127,
    -128,
    1024,
    -1024,
    0x0123_4567_89AB_CDEF,
    -0x0123_4567_89AB_CDEF,
    i32::MAX as i64,
    i32::MIN as i64,
    i64::MAX,
    i64::MAX - 1,
    i64::MIN,
    i64::MIN + 1,
    0x5555_5555_5555_5555,
    -0x5555_5555_5555_5555,
    0x0000_0000_8000_0000,
    -0x0000_0000_8000_0000,
];

const SHIFTS: &[u32] = &[0, 1, 7, 13, 31, 32, 63, 64, 65, 127];

/// Realistic 64-entry mix for dynamic loop benchmarking (avoids `0` and `1<<63`
/// so `hd_lowbit_loop` terminates cleanly; exercises 0..=40 trailing/leading zeros
/// and 1..=32 set bits).
const LOOP_BENCH_INPUTS: [u64; 64] = {
    let mut arr = [0u64; 64];
    let mut i = 0usize;
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    while i < 64 {
        // splitmix64 step for varied bit density
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        // Ensure a mix of low trailing zeros and moderate trailing zeros
        let tz = (i % 16) as u32;
        let v = ((z | 1) << tz) | (if i % 8 == 0 { 0 } else { 0 });
        arr[i] = if v == 0 || v == (1u64 << 63) { 1 << tz } else { v };
        i += 1;
    }
    arr
};

struct Hasher(u64);
impl Hasher {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn feed(&mut self, v: u64) {
        self.0 ^= v;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }
}

fn check_all() {
    let mut report = |name: &str, h: u64| {
        println!("{name}\t{h:016x}");
    };

    // Macro helpers for clean 1-arg and 2-arg hashing
    macro_rules! h_u1 {
        ($f:ident) => {{
            let mut h = Hasher::new();
            for &x in U64_INPUTS {
                h.feed($f(black_box(x)) as u64);
            }
            report(stringify!($f), h.0);
        }};
    }
    macro_rules! h_i1 {
        ($f:ident) => {{
            let mut h = Hasher::new();
            for &x in I64_INPUTS {
                h.feed($f(black_box(x)) as u64);
            }
            report(stringify!($f), h.0);
        }};
    }
    macro_rules! h_i2 {
        ($f:ident) => {{
            let mut h = Hasher::new();
            for &x in I64_INPUTS {
                for &y in I64_INPUTS {
                    h.feed($f(black_box(x), black_box(y)) as u64);
                }
            }
            report(stringify!($f), h.0);
        }};
    }
    macro_rules! h_u2 {
        ($f:ident) => {{
            let mut h = Hasher::new();
            for &x in U64_INPUTS {
                for &y in U64_INPUTS.iter().step_by(2) {
                    h.feed($f(black_box(x), black_box(y)) as u64);
                }
            }
            report(stringify!($f), h.0);
        }};
    }

    h_i1!(hd_abs_branch);
    h_i1!(hd_abs_hack);
    h_i1!(hd_abs_intrinsic);
    h_i1!(hd_sign_branch);
    h_i1!(hd_sign_hack);
    h_i2!(hd_min_branch);
    h_i2!(hd_min_hack);
    h_u2!(hd_max_hack_u64);
    h_u2!(hd_avg_floor_u64);
    h_u2!(hd_avg_ceil_u64);
    h_u1!(hd_sext_8to64_shift);
    h_u1!(hd_sext_12to64_xor);
    {
        let mut h = Hasher::new();
        for &x in I64_INPUTS {
            for &f in &[0u64, 1, 2, 3, u64::MAX] {
                h.feed(hd_cond_neg_hack(black_box(x), black_box(f)) as u64);
            }
        }
        report("hd_cond_neg_hack", h.0);
    }
    h_u1!(hd_pred_eq_zero_hack);
    h_u2!(hd_pred_ult_hack);
    h_u1!(hd_clear_lowbit);
    h_u1!(hd_is_pow2_nz);
    h_u1!(hd_isolate_lowbit);
    h_u1!(hd_mask_trail_zeros);
    h_u1!(hd_set_lowzero);
    h_u1!(hd_round_up_pow2);
    h_u1!(hd_next_pow2_smear);
    h_u1!(hd_next_pow2_intrinsic);
    h_u1!(hd_prev_pow2_smear);
    h_u1!(hd_rotl_const);
    {
        let mut h = Hasher::new();
        for &x in U64_INPUTS {
            for &k in SHIFTS {
                h.feed(hd_rotl_var(black_box(x), black_box(k)));
            }
        }
        report("hd_rotl_var", h.0);
    }
    {
        let mut h = Hasher::new();
        for &x in U64_INPUTS {
            for &k in SHIFTS {
                h.feed(hd_rotl_intrinsic(black_box(x), black_box(k)));
            }
        }
        report("hd_rotl_intrinsic", h.0);
    }
    h_u1!(hd_popcnt_kernighan);
    h_u1!(hd_popcnt_swar);
    h_u1!(hd_popcnt_intrinsic);
    h_u1!(hd_parity_loop);
    h_u1!(hd_parity_xorfold);
    h_u1!(hd_ctz_loop);
    h_u1!(hd_ctz_intrinsic);
    h_u1!(hd_clz_loop);
    h_u1!(hd_clz_intrinsic);
    {
        // Exclude 0 and 1<<63 per hd_lowbit_loop contract.
        let mut h = Hasher::new();
        for &x in U64_INPUTS {
            if x == 0 || x == (1u64 << 63) {
                continue;
            }
            h.feed(hd_lowbit_loop(black_box(x)));
        }
        report("hd_lowbit_loop", h.0);
    }
    h_u1!(hd_udiv_c3);
    h_u1!(hd_urem_c7);
    h_i1!(hd_sdiv_c10);

    // Also self-assert internal equivalence between paired shapes.
    for &x in I64_INPUTS {
        assert_eq!(hd_abs_branch(x), hd_abs_hack(x), "abs mismatch on {x}");
        assert_eq!(hd_abs_branch(x), hd_abs_intrinsic(x), "abs intrinsic mismatch on {x}");
        assert_eq!(hd_sign_branch(x), hd_sign_hack(x), "sign mismatch on {x}");
        for &y in I64_INPUTS {
            assert_eq!(hd_min_branch(x, y), hd_min_hack(x, y), "min mismatch on {x},{y}");
        }
    }
    for &x in U64_INPUTS {
        assert_eq!(hd_next_pow2_smear(x), hd_next_pow2_intrinsic(x), "clp2 mismatch on {x}");
        assert_eq!(hd_popcnt_kernighan(x), hd_popcnt_swar(x), "popcnt swar mismatch on {x}");
        assert_eq!(hd_popcnt_kernighan(x), hd_popcnt_intrinsic(x), "popcnt ctrl mismatch on {x}");
        assert_eq!(hd_parity_loop(x), hd_parity_xorfold(x), "parity mismatch on {x}");
        assert_eq!(hd_ctz_loop(x), hd_ctz_intrinsic(x), "ctz mismatch on {x}");
        assert_eq!(hd_clz_loop(x), hd_clz_intrinsic(x), "clz mismatch on {x}");
        assert_eq!(hd_pred_eq_zero_hack(x), (x == 0) as u64, "eq0 mismatch on {x}");
        if x != 0 && x != (1u64 << 63) {
            assert_eq!(hd_lowbit_loop(x), hd_isolate_lowbit(x), "lowbit mismatch on {x}");
        }
        for &k in SHIFTS {
            assert_eq!(hd_rotl_var(x, k), hd_rotl_intrinsic(x, k), "rotl mismatch on {x},{k}");
        }
        for &y in U64_INPUTS.iter().step_by(2) {
            assert_eq!(hd_max_hack_u64(x, y), x.max(y), "max mismatch on {x},{y}");
            assert_eq!(hd_pred_ult_hack(x, y), (x < y) as u64, "ult mismatch on {x},{y}");
            let sum = (x as u128) + (y as u128);
            assert_eq!(hd_avg_floor_u64(x, y), (sum / 2) as u64, "avg_floor mismatch on {x},{y}");
            assert_eq!(hd_avg_ceil_u64(x, y), sum.div_ceil(2) as u64, "avg_ceil mismatch on {x},{y}");
        }
    }
}

#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_noop_u64(x: u64) -> u64 {
    x
}

#[inline(never)]
#[no_mangle]
pub extern "C" fn hd_noop_u32(x: u64) -> u32 {
    x as u32
}

fn run_bench_u64(f: extern "C" fn(u64) -> u64, iters: usize) -> u64 {
    let mut acc = 0u64;
    let base = LOOP_BENCH_INPUTS.as_ptr();
    for i in 0..iters {
        let x = unsafe { std::ptr::read_volatile(base.add(i & 63)) };
        acc = acc.wrapping_add(f(x));
    }
    black_box(acc)
}

fn run_bench_u32(f: extern "C" fn(u64) -> u32, iters: usize) -> u64 {
    let mut acc = 0u64;
    let base = LOOP_BENCH_INPUTS.as_ptr();
    for i in 0..iters {
        let x = unsafe { std::ptr::read_volatile(base.add(i & 63)) };
        acc = acc.wrapping_add(f(x) as u64);
    }
    black_box(acc)
}

fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("list") => {
            for s in SHAPES {
                println!("{}\t{}\t{}\t{}", s.name, s.category, s.kind, s.hd_ref);
            }
        }
        Some("check") | None => {
            check_all();
        }
        Some("bench") => {
            let name = args.get(2).expect("missing shape name");
            let iters: usize = args.get(3).expect("missing iters").parse().expect("bad iters");
            let acc = match name.as_str() {
                "__noop_u64" => run_bench_u64(hd_noop_u64, iters),
                "__noop_u32" => run_bench_u32(hd_noop_u32, iters),
                "hd_popcnt_kernighan" => run_bench_u32(hd_popcnt_kernighan, iters),
                "hd_popcnt_swar" => run_bench_u32(hd_popcnt_swar, iters),
                "hd_popcnt_intrinsic" => run_bench_u32(hd_popcnt_intrinsic, iters),
                "hd_parity_loop" => run_bench_u32(hd_parity_loop, iters),
                "hd_parity_xorfold" => run_bench_u32(hd_parity_xorfold, iters),
                "hd_ctz_loop" => run_bench_u32(hd_ctz_loop, iters),
                "hd_ctz_intrinsic" => run_bench_u32(hd_ctz_intrinsic, iters),
                "hd_clz_loop" => run_bench_u32(hd_clz_loop, iters),
                "hd_clz_intrinsic" => run_bench_u32(hd_clz_intrinsic, iters),
                "hd_lowbit_loop" => run_bench_u64(hd_lowbit_loop, iters),
                "hd_isolate_lowbit" => run_bench_u64(hd_isolate_lowbit, iters),
                _ => panic!("unknown bench shape: {name}"),
            };
            println!("{acc:016x}");
        }
        Some(other) => panic!("unknown mode: {other}"),
    }
}
