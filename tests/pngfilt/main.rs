// png's filter loops (`png::filter::filter_internal`): zipped
// `chunks_exact(32)` with a fixed 32-trip inner loop, the remainder zip, and
// a plain three-way zip. Under `PLIRON_SELKNOWN_IMPL=1` the chunk length
// that if-conversion hid in zip's `Option` selects is the constant 32
// again; with `PLIRON_VEC_SHORTUNROLL=1 PLIRON_VEC_XARGS=1` the inner loop
// vectorizes. Every length 0..=200 and every offset 0..5 against a scalar
// model; prints a checksum stock rustc must match.
use std::hint::black_box;

#[inline(never)]
fn up(previous: &[u8], current: &[u8], output: &mut [u8]) {
    const CHUNK_SIZE: usize = 32;
    let mut out_chunks = output.chunks_exact_mut(CHUNK_SIZE);
    let mut cur_chunks = current.chunks_exact(CHUNK_SIZE);
    let mut prev_chunks = previous.chunks_exact(CHUNK_SIZE);
    for ((out, cur), prev) in (&mut out_chunks).zip(&mut cur_chunks).zip(&mut prev_chunks) {
        for i in 0..CHUNK_SIZE {
            out[i] = cur[i].wrapping_sub(prev[i]);
        }
    }
    for ((out, cur), &prev) in out_chunks.into_remainder().iter_mut().zip(cur_chunks.remainder()).zip(prev_chunks.remainder()) {
        *out = cur.wrapping_sub(prev);
    }
}

// Sub: the left neighbour `bpp` bytes back, as png filters it.
#[inline(never)]
fn sub(current: &[u8], output: &mut [u8], bpp: usize) {
    const CHUNK_SIZE: usize = 32;
    let len = current.len();
    if len <= bpp {
        output[..len].copy_from_slice(current);
        return;
    }
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK_SIZE);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK_SIZE);
    let mut prev_chunks = current[..len - bpp].chunks_exact(CHUNK_SIZE);
    for ((out, cur), prev) in (&mut out_chunks).zip(&mut cur_chunks).zip(&mut prev_chunks) {
        for i in 0..CHUNK_SIZE {
            out[i] = cur[i].wrapping_sub(prev[i]);
        }
    }
    for ((out, cur), &prev) in out_chunks.into_remainder().iter_mut().zip(cur_chunks.remainder()).zip(prev_chunks.remainder()) {
        *out = cur.wrapping_sub(prev);
    }
    output[..bpp].copy_from_slice(&current[..bpp]);
}

#[inline(never)]
fn plain(previous: &[u8], current: &[u8], output: &mut [u8]) {
    for ((o, &c), &p) in output.iter_mut().zip(current).zip(previous) {
        *o = c.wrapping_sub(p);
    }
}

// The model: plain indexing, one byte at a time.
#[inline(never)]
fn model_up(previous: &[u8], current: &[u8], output: &mut [u8]) {
    let n = previous.len().min(current.len()).min(output.len());
    let mut i = 0;
    while i < n {
        output[i] = black_box(current[i]).wrapping_sub(previous[i]);
        i += 1;
    }
}

#[inline(never)]
fn model_sub(current: &[u8], output: &mut [u8], bpp: usize) {
    let mut i = 0;
    while i < current.len() {
        let left = if i >= bpp { current[i - bpp] } else { 0 };
        output[i] = black_box(current[i]).wrapping_sub(left);
        i += 1;
    }
}

fn main() {
    let mut x = 0x1234_5678u32;
    let mut g = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as u8
    };
    let a: Vec<u8> = (0..300).map(|_| g()).collect();
    let b: Vec<u8> = (0..300).map(|_| g()).collect();
    let mut h = 0u64;
    let mut bad = 0u32;
    for n in 0..=200usize {
        for k in 0..5usize {
            for (pl, cl, ol) in [(n, n, n), (n + k, n, n), (n, n + k, n), (n, n, n + k)] {
                let (p, c) = (&a[k..k + pl], &b[..cl]);
                let mut o1 = vec![0xa5u8; ol + 3];
                let mut o2 = o1.clone();
                let mut o3 = o1.clone();
                up(black_box(p), c, &mut o1[..ol]);
                plain(black_box(p), c, &mut o3[..ol]);
                model_up(p, c, &mut o2[..ol]);
                // `up`'s remainders are each slice's own: only equal
                // lengths are elementwise (stock rustc checks the rest).
                bad += u32::from(pl == cl && cl == ol && o1 != o2) + u32::from(o3 != o2);
                for &v in &o1 {
                    h = h.wrapping_mul(31).wrapping_add(u64::from(v));
                }
            }
            for bpp in [1usize, 3, 4, 8] {
                let c = &b[k..k + n];
                let mut o1 = vec![0u8; n];
                let mut o2 = vec![0u8; n];
                sub(black_box(c), &mut o1, bpp);
                model_sub(c, &mut o2, bpp);
                bad += u32::from(o1 != o2);
                for &v in &o1 {
                    h = h.wrapping_mul(31).wrapping_add(u64::from(v));
                }
            }
        }
    }
    println!("checksum {h:016x}");
    println!("mismatches {bad}");
}
