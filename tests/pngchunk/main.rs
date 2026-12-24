// png 0.18's encoder filters: `chunks_exact(32)` over the row, a fixed
// 32-iteration inner loop per chunk, then the remainder. Checked against a
// scalar model for every bpp 1..=8 and widths that leave every remainder,
// plus an Avg row holding all 65536 (left, up) byte pairs.
use std::hint::black_box;
const CHUNK: usize = 32;

#[inline(never)]
fn sub(output: &mut [u8], current: &[u8], bpp: usize) {
    let len = current.len();
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK);
    let mut prev_chunks = current[..len - bpp].chunks_exact(CHUNK);
    for ((out, cur), prev) in (&mut out_chunks).zip(&mut cur_chunks).zip(&mut prev_chunks) {
        for i in 0..CHUNK {
            out[i] = cur[i].wrapping_sub(prev[i]);
        }
    }
    for ((out, cur), &prev) in out_chunks.into_remainder().iter_mut().zip(cur_chunks.remainder()).zip(prev_chunks.remainder()) {
        *out = cur.wrapping_sub(prev);
    }
    output[..bpp].copy_from_slice(&current[..bpp]);
}

#[inline(never)]
fn up(output: &mut [u8], current: &[u8], previous: &[u8]) {
    let mut out_chunks = output.chunks_exact_mut(CHUNK);
    let mut cur_chunks = current.chunks_exact(CHUNK);
    let mut prev_chunks = previous.chunks_exact(CHUNK);
    for ((out, cur), prev) in (&mut out_chunks).zip(&mut cur_chunks).zip(&mut prev_chunks) {
        for i in 0..CHUNK {
            out[i] = cur[i].wrapping_sub(prev[i]);
        }
    }
    for ((out, cur), &prev) in out_chunks.into_remainder().iter_mut().zip(cur_chunks.remainder()).zip(prev_chunks.remainder()) {
        *out = cur.wrapping_sub(prev);
    }
}

#[inline(never)]
fn avg(output: &mut [u8], current: &[u8], previous: &[u8], bpp: usize) {
    let len = current.len();
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK);
    let mut cur_minus_bpp_chunks = current[..len - bpp].chunks_exact(CHUNK);
    let mut prev_chunks = previous[bpp..].chunks_exact(CHUNK);
    for (((out, cur), cur_minus_bpp), prev) in
        (&mut out_chunks).zip(&mut cur_chunks).zip(&mut cur_minus_bpp_chunks).zip(&mut prev_chunks)
    {
        for i in 0..CHUNK {
            out[i] = cur[i].wrapping_sub((cur_minus_bpp[i] & prev[i]) + ((cur_minus_bpp[i] ^ prev[i]) >> 1));
        }
    }
    for (((out, cur), &a), &b) in out_chunks
        .into_remainder()
        .iter_mut()
        .zip(cur_chunks.remainder())
        .zip(cur_minus_bpp_chunks.remainder())
        .zip(prev_chunks.remainder())
    {
        *out = cur.wrapping_sub((a & b) + ((a ^ b) >> 1));
    }
    for i in 0..bpp {
        output[i] = current[i].wrapping_sub(previous[i] / 2);
    }
}

fn paeth_pred(a: u8, b: u8, c: u8) -> u8 {
    let pa = (b as i16 - c as i16).abs();
    let pb = (a as i16 - c as i16).abs();
    let pc = (a as i16 + b as i16 - 2 * c as i16).abs();
    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
}

#[inline(never)]
fn paeth(output: &mut [u8], current: &[u8], previous: &[u8], bpp: usize) {
    let len = current.len();
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK);
    let mut a_chunks = current[..len - bpp].chunks_exact(CHUNK);
    let mut b_chunks = previous[bpp..].chunks_exact(CHUNK);
    let mut c_chunks = previous[..len - bpp].chunks_exact(CHUNK);
    for ((((out, cur), a), b), c) in
        (&mut out_chunks).zip(&mut cur_chunks).zip(&mut a_chunks).zip(&mut b_chunks).zip(&mut c_chunks)
    {
        for i in 0..CHUNK {
            out[i] = cur[i].wrapping_sub(paeth_pred(a[i], b[i], c[i]));
        }
    }
    for ((((out, cur), &a), &b), &c) in out_chunks
        .into_remainder()
        .iter_mut()
        .zip(cur_chunks.remainder())
        .zip(a_chunks.remainder())
        .zip(b_chunks.remainder())
        .zip(c_chunks.remainder())
    {
        *out = cur.wrapping_sub(paeth_pred(a, b, c));
    }
    for i in 0..bpp {
        output[i] = current[i].wrapping_sub(paeth_pred(0, previous[i], 0));
    }
}

// The model: the filters byte by byte, the average widened.
fn model(kind: u8, cur: &[u8], prev: &[u8], bpp: usize) -> Vec<u8> {
    (0..cur.len())
        .map(|i| {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let b = prev[i];
            let p = match kind {
                0 => a,
                1 => b,
                2 => ((a as u16 + b as u16) / 2) as u8,
                _ => paeth_pred(a, b, c),
            };
            cur[i].wrapping_sub(p)
        })
        .collect()
}

fn main() {
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as u8
    };
    let mut h = 0u64;
    let mut bad = 0u32;
    let widths = [9usize, 31, 32, 33, 40, 63, 64, 65, 100, 127, 128, 129, 200, 257, 1284];
    for &w in &widths {
        for bpp in 1..=8usize {
            if w <= bpp {
                continue;
            }
            let cur: Vec<u8> = (0..w).map(|_| next()).collect();
            let prev: Vec<u8> = (0..w).map(|_| next()).collect();
            for kind in 0..4u8 {
                let mut out = vec![0u8; w];
                match kind {
                    0 => sub(black_box(&mut out), black_box(&cur), bpp),
                    1 => up(black_box(&mut out), black_box(&cur), black_box(&prev)),
                    2 => avg(black_box(&mut out), black_box(&cur), black_box(&prev), bpp),
                    _ => paeth(black_box(&mut out), black_box(&cur), black_box(&prev), bpp),
                }
                if out != model(kind, &cur, &prev, bpp) {
                    bad += 1;
                    println!("mismatch kind {kind} w {w} bpp {bpp}");
                }
                for &b in &out {
                    h = h.wrapping_mul(31).wrapping_add(b as u64);
                }
            }
        }
    }
    // Every (left, up) pair through the vector Avg: left = cur[i - 1].
    let n = 65536 + 1;
    let mut cur = vec![0u8; n];
    let mut prev = vec![0u8; n];
    for i in 1..n {
        let k = i - 1;
        cur[i - 1] = (k >> 8) as u8;
        prev[i] = k as u8;
    }
    for i in 0..n {
        cur[i] = cur[i].wrapping_add(0);
    }
    let mut out = vec![0u8; n];
    avg(black_box(&mut out), black_box(&cur), black_box(&prev), 1);
    if out != model(2, &cur, &prev, 1) {
        bad += 1;
        println!("mismatch avg pairs");
    }
    for &b in &out {
        h = h.wrapping_mul(31).wrapping_add(b as u64);
    }
    println!("hash {h}");
    println!("mismatches {bad}");
}
