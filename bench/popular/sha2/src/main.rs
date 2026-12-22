//! sha2 (RustCrypto): SHA-256 and SHA-512 of a fixed 1 MiB buffer and of
//! many short messages. `popular-sha2 ITERS` prints `chk <checksum> ns <ns>`.
//! On aarch64 SHA-256 takes the `sha2` crate's ARMv8 crypto-extension path
//! when the CPU has it (intrinsics, compiled by the backend under test).
use sha2::{Digest, Sha256, Sha512};
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let buf: Vec<u8> = (0..1 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        let b = black_box(&buf[..]);
        let a = Sha256::digest(b);
        let c = Sha512::digest(b);
        // Short messages: per-call setup, padding and finalization.
        let mut acc = 0u64;
        for (i, m) in b[..64 * 1024].chunks(61).enumerate() {
            let d = Sha256::new().chain_update(m).chain_update((i as u32).to_le_bytes()).finalize();
            acc = acc.wrapping_mul(31).wrapping_add(u64::from_le_bytes(d[..8].try_into().unwrap()));
        }
        chk = chk
            .wrapping_mul(1_000_003)
            .wrapping_add(u64::from_le_bytes(a[..8].try_into().unwrap()) ^ u64::from_le_bytes(c[..8].try_into().unwrap()) ^ acc);
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
