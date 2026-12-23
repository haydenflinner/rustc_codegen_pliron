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

// png 0.18's Avg and Paeth arms (pure `u8`: Avg without widening,
// Paeth as FPNGE's min/max form, whose `(a < c) == (c < b)` compares two
// masks) and the adaptive filter's `sum_buffer` (a widening reduction).
#[inline(always)]
fn paeth_fpnge(a: u8, b: u8, c: u8) -> u8 {
    let pa = b.max(c) - c.min(b);
    let pb = a.max(c) - c.min(a);
    let pc = if (a < c) == (c < b) { pa.max(pb) - pa.min(pb) } else { 255 };
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[inline(never)]
fn avg(bpp: usize, previous: &[u8], current: &[u8], output: &mut [u8]) {
    const CHUNK_SIZE: usize = 32;
    let len = current.len();
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK_SIZE);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK_SIZE);
    let mut cmb_chunks = current[..len - bpp].chunks_exact(CHUNK_SIZE);
    let mut prev_chunks = previous[bpp..].chunks_exact(CHUNK_SIZE);
    for (((out, cur), cmb), prev) in
        (&mut out_chunks).zip(&mut cur_chunks).zip(&mut cmb_chunks).zip(&mut prev_chunks)
    {
        for i in 0..CHUNK_SIZE {
            out[i] = cur[i].wrapping_sub((cmb[i] & prev[i]) + ((cmb[i] ^ prev[i]) >> 1));
        }
    }
    for (((out, cur), &cmb), &prev) in out_chunks
        .into_remainder()
        .iter_mut()
        .zip(cur_chunks.remainder())
        .zip(cmb_chunks.remainder())
        .zip(prev_chunks.remainder())
    {
        *out = cur.wrapping_sub((cmb & prev) + ((cmb ^ prev) >> 1));
    }
    for i in 0..bpp {
        output[i] = current[i].wrapping_sub(previous[i] / 2);
    }
}

#[inline(never)]
fn paeth(bpp: usize, previous: &[u8], current: &[u8], output: &mut [u8]) {
    const CHUNK_SIZE: usize = 32;
    let len = current.len();
    let mut out_chunks = output[bpp..].chunks_exact_mut(CHUNK_SIZE);
    let mut cur_chunks = current[bpp..].chunks_exact(CHUNK_SIZE);
    let mut a_chunks = current[..len - bpp].chunks_exact(CHUNK_SIZE);
    let mut b_chunks = previous[bpp..].chunks_exact(CHUNK_SIZE);
    let mut c_chunks = previous[..len - bpp].chunks_exact(CHUNK_SIZE);
    for ((((out, cur), a), b), c) in (&mut out_chunks)
        .zip(&mut cur_chunks)
        .zip(&mut a_chunks)
        .zip(&mut b_chunks)
        .zip(&mut c_chunks)
    {
        for i in 0..CHUNK_SIZE {
            out[i] = cur[i].wrapping_sub(paeth_fpnge(a[i], b[i], c[i]));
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
        *out = cur.wrapping_sub(paeth_fpnge(a, b, c));
    }
    for i in 0..bpp {
        output[i] = current[i].wrapping_sub(paeth_fpnge(0, previous[i], 0));
    }
}

#[inline(never)]
fn sum_buffer(buf: &[u8]) -> u64 {
    const CHUNK_SIZE: usize = 32;
    let mut buf_chunks = buf.chunks_exact(CHUNK_SIZE);
    let mut sum = 0_u64;
    for chunk in &mut buf_chunks {
        let mut acc = 0;
        for &b in chunk {
            acc += u64::from((b as i8).unsigned_abs());
        }
        sum = sum.saturating_add(acc);
    }
    let mut acc = 0;
    for &b in buf_chunks.remainder() {
        acc += u64::from((b as i8).unsigned_abs());
    }
    sum.saturating_add(acc)
}

// The PNG specification's Paeth predictor, in `i16`.
#[inline(never)]
fn model_paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[inline(never)]
fn model_rows(bpp: usize, previous: &[u8], current: &[u8], out_avg: &mut [u8], out_paeth: &mut [u8]) {
    let mut i = 0;
    while i < current.len() {
        let a = if i >= bpp { current[i - bpp] } else { 0 };
        let b = previous[i];
        let c = if i >= bpp { previous[i - bpp] } else { 0 };
        let x = black_box(current[i]);
        out_avg[i] = x.wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8);
        out_paeth[i] = x.wrapping_sub(model_paeth(a, b, c));
        i += 1;
    }
}

#[inline(never)]
fn model_sum(buf: &[u8]) -> u64 {
    let mut s = 0u64;
    let mut i = 0;
    while i < buf.len() {
        s += u64::from(black_box(buf[i] as i8).unsigned_abs());
        i += 1;
    }
    s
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
                if n > bpp {
                    let (p, c) = (&a[k..k + n], &b[k..k + n]);
                    let (mut o1, mut o2) = (vec![0u8; n], vec![0u8; n]);
                    let (mut m1, mut m2) = (vec![0u8; n], vec![0u8; n]);
                    avg(bpp, black_box(p), c, &mut o1);
                    paeth(bpp, black_box(p), c, &mut o2);
                    model_rows(bpp, p, c, &mut m1, &mut m2);
                    bad += u32::from(o1 != m1) + u32::from(o2 != m2);
                    for &v in o1.iter().chain(&o2) {
                        h = h.wrapping_mul(31).wrapping_add(u64::from(v));
                    }
                }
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
    for n in 0..=300usize {
        let s1 = sum_buffer(black_box(&a[..n]));
        bad += u32::from(s1 != model_sum(&a[..n]));
        h = h.wrapping_mul(31).wrapping_add(s1);
    }
    println!("checksum {h:016x}");
    println!("mismatches {bad}");
}
