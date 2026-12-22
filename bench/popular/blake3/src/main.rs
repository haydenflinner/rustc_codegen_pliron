//! blake3: hash a fixed 4 MiB buffer (one-shot, then incremental in 1000-byte
//! updates) and many short messages, plus keyed hashing and XOF output.
//! `popular-blake3 ITERS` prints `chk <checksum> ns <ns>`.
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let buf: Vec<u8> = (0..4 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let key = [7u8; 32];
    let t0 = Instant::now();
    let mut chk = 0u64;
    let w = |h: &blake3::Hash| u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap());
    for _ in 0..iters {
        let b = black_box(&buf[..]);
        let a = blake3::hash(b);
        let mut h = blake3::Hasher::new();
        for c in b[..1 << 20].chunks(1000) {
            h.update(c);
        }
        let inc = h.finalize();
        // Short messages: per-call setup, one chunk, finalization.
        let mut acc = 0u64;
        for (i, m) in b[..256 * 1024].chunks(61).enumerate() {
            let d = blake3::Hasher::new_keyed(&key).update(m).update(&(i as u32).to_le_bytes()).finalize();
            acc = acc.wrapping_mul(31).wrapping_add(w(&d));
        }
        let mut xof = [0u8; 4096];
        blake3::Hasher::new_derive_key("popular bench").update(&b[..4096]).finalize_xof().fill(&mut xof);
        let xs = xof.chunks(8).fold(0u64, |s, c| s.rotate_left(5) ^ u64::from_le_bytes(c.try_into().unwrap()));
        chk = chk.wrapping_mul(1_000_003).wrapping_add(w(&a) ^ w(&inc).rotate_left(17) ^ acc ^ xs);
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
