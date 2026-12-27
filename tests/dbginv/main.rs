// Debug-invariance oracle (`test.sh --only=dbginv`).
// Exercises:
//  1. A bounded constant-trip loop (`irunroll`) whose body contains an
//     Option::next-style select/branch diamond (the `horizontal_sample` shape
//     where `cleanup::clean_fn` after `irunroll` diverged between dbg=none and
//     dbg=line-tables-only).
//  2. A single-caller local helper (`PLIRON_INLINE_MOVE`).
//  3. Multiple arithmetic/slice ops under `-O -C debuginfo=none` vs
//     `-O -C debuginfo=line-tables-only` (with `PLIRON_PANICSTUB=0`, since
//     `panicstub` intentionally keys on `srcloc` for `-g` backtraces).

const NEEDLES: &[&[u8]] = &[b"alpha", b"beta", b"gamma", b"delta"];

fn single_caller_helper(buf: &[u8], seed: u64) -> u64 {
    let mut acc = seed;
    for (i, &n) in NEEDLES.iter().enumerate() {
        let len = n.len().min(buf.len());
        let eq = &buf[..len] == &n[..len];
        acc = acc.wrapping_add(if eq { (i as u64) + 17 } else { len as u64 });
    }
    acc
}

pub fn kernel(src: &[f32], weights: &[f32], out: &mut [u8]) -> u64 {
    let n = weights.len().min(src.len());
    let mut idx = 0usize;
    let mut acc = 0.0f32;
    let mut w_pos = 0usize;
    let mut w_end = n;
    while w_pos < w_end {
        let w = weights[w_pos];
        acc += src[idx] * w;
        idx = (idx + 1).min(src.len().saturating_sub(1));
        if w < 0.0 {
            w_end -= 1;
        } else {
            w_pos += 1;
        }
    }
    let b = (acc.round().clamp(0.0, 255.0)) as u8;
    for slot in out.iter_mut() {
        *slot = b;
    }
    single_caller_helper(out, acc.to_bits() as u64)
}

fn main() {
    let src = [1.0f32, 2.5, 3.0, 4.5, 5.0];
    let w = [0.25f32, 0.5, 0.125, 0.125];
    let mut out = [0u8; 8];
    let h = kernel(&src, &w, &mut out);
    println!("{h} {:?}", out);
}
