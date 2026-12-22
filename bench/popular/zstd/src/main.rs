//! zstd format, pure Rust (ruzstd): decode a fixed ~2 MiB text-like stream
//! (compressed once at setup) and compress the same input at `Fastest`
//! (zstd level 1; ruzstd implements no higher level). The C `zstd` crate is
//! not used: its hot code would be the same object on both sides.
//! `popular-zstd ITERS` prints `chk <checksum> ns <ns>`.
use ruzstd::decoding::FrameDecoder;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::hint::black_box;
use std::time::Instant;

const WORDS: &[&str] = &[
    "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "error", "warning",
    "compression", "frame", "block", "literal", "sequence", "offset", "match", "length",
    "fn", "let", "mut", "impl", "struct", "return", "self", "0x1f", "1024", "2048",
    "København", "naïve", "Ελλάδα", "東京", "Sherlock", "Holmes", "Watson", "London",
];

fn corpus(n: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut out = Vec::with_capacity(n + 64);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let w = WORDS[(x % WORDS.len() as u64) as usize];
        out.extend_from_slice(w.as_bytes());
        out.push(match (x >> 32) % 13 {
            0 => b'\n',
            1 => b',',
            2 => b'.',
            _ => b' ',
        });
        if (x >> 40) % 61 == 0 {
            // A short run of numbers: less repetitive bytes.
            out.extend_from_slice(format!("{} ", (x >> 20) % 100_000).as_bytes());
        }
    }
    out.truncate(n);
    out
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let input = corpus(2 << 20);
    let packed = compress_to_vec(&input[..], CompressionLevel::Fastest);
    let mut out = vec![0u8; input.len() + 4096];
    let mut dec = FrameDecoder::new();
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        let n = dec.decode_all(black_box(&packed[..]), &mut out).unwrap();
        assert_eq!(&out[..n], &input[..]);
        let c = compress_to_vec(black_box(&input[..]), CompressionLevel::Fastest);
        let h = c.iter().step_by(97).fold(c.len() as u64, |s, &b| s.rotate_left(3) ^ b as u64);
        chk = chk.wrapping_mul(1_000_003).wrapping_add(n as u64 ^ h);
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {} # {} -> {} bytes", black_box(chk), ns, input.len(), packed.len());
}
