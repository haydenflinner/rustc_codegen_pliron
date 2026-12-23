// The aarch64 cryptographic extension intrinsics (AES, SHA-1, SHA-256,
// SHA-512, PMULL) against an ARM-pseudocode model on random inputs, then a
// SHA-256 compression loop built from them. Prints one hash per op: the
// output must equal stock rustc's. With `PLIRON_A64_CRYPTO=1` each is one
// instruction (`a64_*` CLIF ops); before, a call to a `.word` stub.
#![allow(unused, unnecessary_transmutes)]
#[cfg(target_arch = "aarch64")]
mod model;

#[cfg(target_arch = "aarch64")]
mod t {
    use super::model;
    use core::arch::aarch64::*;
    use core::mem::transmute as t;
    use std::collections::BTreeMap;
    use std::hint::black_box;

    #[target_feature(enable = "neon,aes,sha2,sha3")]
    unsafe fn ops(n: u32) -> (BTreeMap<&'static str, u32>, BTreeMap<&'static str, u128>) {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut r = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut bad = BTreeMap::<&str, u32>::new();
        let mut hash = BTreeMap::<&str, u128>::new();
        let sha3 = std::env::var_os("A64CRYPTO_NO_SHA3").is_none();
        for i in 0..n {
            let mut w = || (r() as u128) << 64 | r() as u128;
            let (a, b, c) = match i {
                0 => (0, 0, 0),
                1 => (u128::MAX, u128::MAX, u128::MAX),
                _ => (w(), w(), w()),
            };
            let e = black_box(a as u32 ^ (c >> 96) as u32);
            let (va, vb, vc): (uint32x4_t, uint32x4_t, uint32x4_t) = (t(a), t(b), t(c));
            let v4 = |v: u128| -> model::V4 { t(v) };
            let v2 = |v: u128| -> model::V2 { t(v) };
            let b16 = |v: u128| -> model::B16 { t(v) };
            let mut chk = |n: &'static str, got: u128, want: u128| {
                if got != want {
                    *bad.entry(n).or_default() += 1;
                }
                let h = hash.entry(n).or_default();
                *h = h.rotate_left(5) ^ got;
            };
            chk("sha256h", t(vsha256hq_u32(va, vb, vc)), t(model::sha256h(v4(a), v4(b), v4(c))));
            chk("sha256h2", t(vsha256h2q_u32(va, vb, vc)), t(model::sha256h2(v4(a), v4(b), v4(c))));
            chk("sha256su0", t(vsha256su0q_u32(va, vb)), t(model::sha256su0(v4(a), v4(b))));
            chk("sha256su1", t(vsha256su1q_u32(va, vb, vc)), t(model::sha256su1(v4(a), v4(b), v4(c))));
            chk("sha1c", t(vsha1cq_u32(va, e, vc)), t(model::sha1c(v4(a), e, v4(c))));
            chk("sha1p", t(vsha1pq_u32(va, e, vc)), t(model::sha1p(v4(a), e, v4(c))));
            chk("sha1m", t(vsha1mq_u32(va, e, vc)), t(model::sha1m(v4(a), e, v4(c))));
            chk("sha1h", vsha1h_u32(e) as u128, model::sha1h(e) as u128);
            chk("sha1su0", t(vsha1su0q_u32(va, vb, vc)), t(model::sha1su0(v4(a), v4(b), v4(c))));
            chk("sha1su1", t(vsha1su1q_u32(va, vb)), t(model::sha1su1(v4(a), v4(b))));
            let (qa, qb, qc): (uint64x2_t, uint64x2_t, uint64x2_t) = (t(a), t(b), t(c));
            chk("sha512h", t(vsha512hq_u64(qa, qb, qc)), t(model::sha512h(v2(a), v2(b), v2(c))));
            chk("sha512h2", t(vsha512h2q_u64(qa, qb, qc)), t(model::sha512h2(v2(a), v2(b), v2(c))));
            chk("sha512su0", t(vsha512su0q_u64(qa, qb)), t(model::sha512su0(v2(a), v2(b))));
            chk("sha512su1", t(vsha512su1q_u64(qa, qb, qc)), t(model::sha512su1(v2(a), v2(b), v2(c))));
            let (ba, bb): (uint8x16_t, uint8x16_t) = (t(a), t(b));
            chk("aese", t(vaeseq_u8(ba, bb)), t(model::aese(b16(a), b16(b))));
            chk("aesd", t(vaesdq_u8(ba, bb)), t(model::aesd(b16(a), b16(b))));
            chk("aesmc", t(vaesmcq_u8(ba)), t(model::aesmc(b16(a))));
            chk("aesimc", t(vaesimcq_u8(ba)), t(model::aesimc(b16(a))));
            // AES round as the `aes` crate chains it, operands reused after.
            let round = vaesmcq_u8(vaeseq_u8(ba, bb));
            chk("aesround", t(veorq_u8(round, ba)), {
                let m: u128 = t(model::aesmc(model::aese(b16(a), b16(b))));
                m ^ a
            });
            chk("pmull64", vmull_p64(a as u64, b as u64), model::pmull64(a as u64, b as u64));
            // FEAT_SHA3's bitwise ops (`brk #1` until 2026-12-22, and still
            // with PLIRON_A64_CRYPTO=0: the stanza sets A64CRYPTO_NO_SHA3).
            if !sha3 {
                continue;
            }
            let rotl = |v: u128, k: u32| -> u128 {
                let [x, y]: [u64; 2] = t(v);
                t([x.rotate_left(k), y.rotate_left(k)])
            };
            chk("eor3", t(veor3q_u64(qa, qb, qc)), a ^ b ^ c);
            chk("eor3s", t(veor3q_s8(t(a), t(b), t(c))), a ^ b ^ c);
            chk("bcax", t(vbcaxq_u32(va, vb, vc)), a ^ (b & !c));
            chk("bcaxs", t(vbcaxq_s16(t(a), t(b), t(c))), a ^ (b & !c));
            chk("rax1", t(vrax1q_u64(qa, qb)), a ^ rotl(b, 1));
            chk("xar0", t(vxarq_u64::<0>(qa, qb)), a ^ b);
            chk("xar5", t(vxarq_u64::<5>(qa, qb)), rotl(a ^ b, 64 - 5));
            chk("xar63", t(vxarq_u64::<63>(qa, qb)), rotl(a ^ b, 1));
            // Destructive operands stay live: `va` is read again after every op above.
            chk("reuse", t(va), a);
        }
        (bad, hash)
    }

    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    // SHA-256 of `data` (a multiple of 64 bytes, no padding) with the
    // crypto instructions, as the `sha2` crate's aarch64 backend.
    #[target_feature(enable = "neon,sha2")]
    unsafe fn sha256_blocks(data: &[u8]) -> [u32; 8] {
        let mut abcd = vld1q_u32([0x6a09e667u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a].as_ptr());
        let mut efgh = vld1q_u32([0x510e527fu32, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19].as_ptr());
        for blk in data.chunks_exact(64) {
            let (a0, e0) = (abcd, efgh);
            let mut m = [vdupq_n_u32(0); 4];
            for (j, w) in m.iter_mut().enumerate() {
                *w = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(blk[16 * j..].as_ptr())));
            }
            for i in 0..16 {
                let wk = vaddq_u32(m[i % 4], vld1q_u32(K[4 * i..].as_ptr()));
                let a = abcd;
                abcd = vsha256hq_u32(abcd, efgh, wk);
                efgh = vsha256h2q_u32(efgh, a, wk);
                if i < 12 {
                    let n = vsha256su0q_u32(m[i % 4], m[(i + 1) % 4]);
                    m[i % 4] = vsha256su1q_u32(n, m[(i + 2) % 4], m[(i + 3) % 4]);
                }
            }
            abcd = vaddq_u32(abcd, a0);
            efgh = vaddq_u32(efgh, e0);
        }
        let mut o = [0u32; 8];
        vst1q_u32(o.as_mut_ptr(), abcd);
        vst1q_u32(o[4..].as_mut_ptr(), efgh);
        o
    }

    fn sha256_soft(data: &[u8]) -> [u32; 8] {
        let mut h = [
            0x6a09e667u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        for blk in data.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(blk[4 * i..4 * i + 4].try_into().unwrap());
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let mut s = h;
            for i in 0..64 {
                let [a, b, c, d, e, f, g, hh] = s;
                let t1 = hh
                    .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                    .wrapping_add((e & f) ^ (!e & g))
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                    .wrapping_add((a & b) ^ (a & c) ^ (b & c));
                s = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
            }
            for (x, y) in h.iter_mut().zip(s) {
                *x = x.wrapping_add(y);
            }
        }
        h
    }

    pub fn main() {
        if !(std::arch::is_aarch64_feature_detected!("aes")
            && std::arch::is_aarch64_feature_detected!("sha2")
            && std::arch::is_aarch64_feature_detected!("sha3"))
        {
            println!("no crypto");
            return;
        }
        let (bad, hash) = unsafe { ops(20_000) };
        for (k, h) in &hash {
            println!("{k} {h:032x}");
        }
        let data: Vec<u8> = (0..64 * 50u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let hw = unsafe { sha256_blocks(black_box(&data)) };
        let sw = sha256_soft(&data);
        println!("sha256 {:08x?}", hw);
        let mut nbad: u32 = bad.values().sum();
        if hw != sw {
            nbad += 1;
            println!("sha256 blocks differ: {sw:08x?}");
        }
        println!("mismatches {nbad} {bad:?}");
    }
}

fn main() {
    #[cfg(target_arch = "aarch64")]
    t::main();
}
