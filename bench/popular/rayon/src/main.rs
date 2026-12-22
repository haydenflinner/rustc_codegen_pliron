//! rayon: parallel map-reduce, a parallel sort and a recursive `join` over
//! fixed data. `popular-rayon ITERS` prints `chk <checksum> ns <timed ns>`.
//! `bench/popular/run.py` runs it with one worker (`POPULAR_THREADS`): idle workers
//! spin and sleep on timers, so with more threads the instruction count is
//! not repeatable. One worker still runs rayon's registry, job injection,
//! splitting and `join` paths, and the iterator adapters around them.
use rayon::prelude::*;
use std::hint::black_box;
use std::time::Instant;

fn fib_join(n: u32) -> u64 {
    if n < 2 {
        return n as u64;
    }
    if n < 12 {
        return fib_join(n - 1) + fib_join(n - 2);
    }
    let (a, b) = rayon::join(|| fib_join(n - 1), || fib_join(n - 2));
    a + b
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let n = 1 << 20;
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let data: Vec<u64> = (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        })
        .collect();
    let fdata: Vec<f64> = data.iter().map(|&v| (v >> 11) as f64 / (1u64 << 53) as f64).collect();
    // The loop runs inside the pool: a caller outside it would inject every
    // parallel call, and the worker would idle (spin) between them.
    let threads = std::env::var("POPULAR_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
    let t0 = Instant::now();
    let chk = pool.install(|| run(iters, &data, &fdata));
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}

fn run(iters: u64, data: &[u64], fdata: &[f64]) -> u64 {
    let mut chk = 0u64;
    for it in 0..iters {
        let d = black_box(data);
        // map/filter/reduce over integers
        let s: u64 = d
            .par_iter()
            .map(|&v| v.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 7)
            .filter(|v| v & 3 != 0)
            .reduce(|| 0, |a, b| a.wrapping_add(b));
        // floating-point map + sum with chunking
        let f: f64 = black_box(fdata).par_chunks(4096).map(|c| c.iter().map(|v| v * v + 0.5).sum::<f64>()).sum();
        // collect into a Vec and sort it in parallel
        let mut v: Vec<u32> = d.par_iter().take(1 << 18).map(|&v| (v >> 32) as u32 ^ it as u32).collect();
        v.par_sort_unstable();
        // recursive fork-join
        let fj = fib_join(black_box(24));
        chk = chk
            .wrapping_mul(1_000_003)
            .wrapping_add(s ^ f.to_bits() ^ v[v.len() / 3] as u64 ^ fj);
    }
    chk
}
