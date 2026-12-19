use std::hint::black_box;
use std::time::Instant;

fn bench_lz4() -> u64 {
    let mut data = Vec::with_capacity(256 * 1024);
    let pat = b"rustc_codegen_pliron benchmark payload with repeated phrases and numbers 0123456789abcdef\n";
    while data.len() < 256 * 1024 {
        let k = data.len();
        data.extend_from_slice(pat);
        data.extend_from_slice(&(k as u32).to_le_bytes());
    }
    let mut acc = 0u64;
    for _ in 0..400 {
        let c = lz4_flex::compress_prepend_size(black_box(&data));
        let u = lz4_flex::decompress_size_prepended(black_box(&c)).unwrap();
        assert_eq!(u.len(), data.len());
        acc = acc.wrapping_add(c.len() as u64);
    }
    acc
}

fn bench_fft() -> u64 {
    use rustfft::{num_complex::Complex, FftPlanner};
    let n = 4096usize;
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let ifft = planner.plan_fft_inverse(n);
    let mut buf: Vec<Complex<f64>> = (0..n)
        .map(|i| {
            let x = i as f64 * 0.013;
            Complex::new(x.sin(), x.cos())
        })
        .collect();
    for _ in 0..1000 {
        fft.process(black_box(&mut buf));
        ifft.process(black_box(&mut buf));
        let s = 1.0 / n as f64;
        for v in &mut buf {
            v.re *= s;
            v.im *= s;
        }
    }
    buf.iter()
        .take(8)
        .fold(0u64, |a, v| a.wrapping_add((v.re * 1e6).round() as i64 as u64))
}

fn bench_petgraph() -> u64 {
    use petgraph::algo::{dijkstra, toposort};
    use petgraph::graph::DiGraph;
    let mut acc = 0u64;
    for round in 0u64..150 {
        let mut g: DiGraph<u32, u32> = DiGraph::new();
        let nodes: Vec<_> = (0..400u32).map(|i| g.add_node(i)).collect();
        let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ round;
        for i in 0..400usize {
            for _ in 0..4 {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let j = ((x >> 32) as usize) % 400;
                if i != j {
                    g.add_edge(nodes[i], nodes[j], ((x >> 16) as u32 % 100) + 1);
                }
            }
        }
        let dists = dijkstra(&g, nodes[0], None, |e| *e.weight());
        acc = acc.wrapping_add(dists.values().map(|&v| v as u64).sum::<u64>());
        let _ = toposort(&g, None);
    }
    acc
}

fn bench_bigint() -> u64 {
    use num_bigint::BigUint;
    let m = BigUint::from(1u32) << 2047 | BigUint::from(1u32);
    let b = BigUint::from(65537u32);
    let e = BigUint::from(0x0100_0001_2345_6789u64);
    let mut acc = BigUint::from(1u32);
    for _ in 0..200 {
        acc = (acc * b.modpow(black_box(&e), black_box(&m))) % &m;
    }
    acc.to_u64_digits()[0]
}

fn bench_chacha_arx() -> u64 {
    // Portable branchless 20-round ARX stream cipher (SIMD-shaped quarter rounds).
    #[inline(always)]
    fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        s[a] = s[a].wrapping_add(s[b]);
        s[d] ^= s[a];
        s[d] = s[d].rotate_left(16);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] ^= s[c];
        s[b] = s[b].rotate_left(12);
        s[a] = s[a].wrapping_add(s[b]);
        s[d] ^= s[a];
        s[d] = s[d].rotate_left(8);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] ^= s[c];
        s[b] = s[b].rotate_left(7);
    }
    let mut st = [
        0x61707865u32,
        0x3320646e,
        0x79622d32,
        0x6b206574,
        1,
        2,
        3,
        4,
        5,
        6,
        7,
        8,
        0,
        0,
        0x4a000000,
        0,
    ];
    let mut out = [0u32; 16];
    let mut acc = 0u64;
    for ctr in 0u32..400_000 {
        st[12] = ctr;
        let mut w = black_box(st);
        for _ in 0..10 {
            qr(&mut w, 0, 4, 8, 12);
            qr(&mut w, 1, 5, 9, 13);
            qr(&mut w, 2, 6, 10, 14);
            qr(&mut w, 3, 7, 11, 15);
            qr(&mut w, 0, 5, 10, 15);
            qr(&mut w, 1, 6, 11, 12);
            qr(&mut w, 2, 7, 8, 13);
            qr(&mut w, 3, 4, 9, 14);
        }
        for i in 0..16 {
            out[i] = w[i].wrapping_add(st[i]);
        }
        acc = acc.wrapping_add(black_box(out)[0] as u64);
    }
    acc
}

fn main() {
    let wl = std::env::args().nth(1).unwrap_or_default();
    let list: &[(&str, fn() -> u64)] = &[
        ("lz4_roundtrip", bench_lz4),
        ("fft_f64", bench_fft),
        ("petgraph_alloc", bench_petgraph),
        ("bigint_modpow", bench_bigint),
        ("chacha_arx", bench_chacha_arx),
    ];
    for &(name, f) in list {
        if !wl.is_empty() && wl != name {
            continue;
        }
        let t0 = Instant::now();
        let chk = black_box(f());
        println!("{name} {chk} {:.3}", t0.elapsed().as_secs_f64() * 1e3);
    }
}
