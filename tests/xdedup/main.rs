// Stanza `xdedup` (test.sh): survivor-aware per-CGU inline copy dedup
// (`PLIRON_XDEDUP=1`).
// - `common::shared_work` is a crate-owned `#[inline]` body below MONOMIN
//   that survives out-of-line in multiple CGUs (cold/multi-site calls).
// - `a` calls it with constant 42, `b` with constant 99, `c` with a dynamic
//   arg, `d` with constant 123: if `spec` specialized the elected owner's copy
//   to 42, the other CGUs would compute wrong results.
// - `common::shared_pair` returns `[u64; 4]` (sret): if `sret2reg` rewrote the
//   elected owner's ABI, callers in other CGUs would miscompile.
// - Both `dep` and `main` instantiate `Vec<u64>` across multiple CGUs so
//   upstream-primitive generics exercise crate-disambiguated hidden aliases
//   without colliding across crates.

extern crate dep;

pub mod common {
    #[inline]
    pub fn shared_work(mut x: u64, k: u64) -> u64 {
        let mut acc = k.wrapping_mul(0x517c_c1b7_2722_0a95);
        let mut i = 0u64;
        while i < 16 {
            let t = x.rotate_left(((i.wrapping_mul(5).wrapping_add(k)) & 63) as u32);
            acc ^= t.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            if acc & 15 == 0 {
                x = x.wrapping_add(acc >> 17);
            } else if acc & 15 == 5 {
                x = x.wrapping_sub(i.wrapping_mul(31));
            } else if acc & 15 == 9 {
                x = x.rotate_right(11) ^ k;
            } else {
                x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            }
            if i == k {
                acc = acc.wrapping_add(x ^ 0x1234_5678_9abc_def0);
            }
            if x == 0xdead_beef {
                return std::hint::black_box(acc.wrapping_add(1));
            }
            i += 1;
        }
        acc ^ x
    }

    #[inline]
    pub fn shared_pair(a: u64, b: u64) -> [u64; 4] {
        let mut out = [a, b, a ^ b, a.wrapping_add(b)];
        let mut i = 0usize;
        while i < 8 {
            let x = out[i & 3].rotate_left((i as u32) * 3 + 1);
            let y = out[(i + 1) & 3].wrapping_mul(0x9e37_79b9_7f4a_7c15);
            out[i & 3] = x ^ y;
            out[(i + 2) & 3] = out[(i + 2) & 3].wrapping_add(x);
            if out[i & 3] & 31 == 13 {
                out[3] ^= std::hint::black_box(i as u64);
            }
            i += 1;
        }
        out
    }

    #[inline(never)]
    pub fn sink(v: u64) -> u64 {
        std::hint::black_box(v)
    }
}

macro_rules! cgu_mod {
    ($m:ident, $c:expr, $k:expr, $n:expr) => {
        pub mod $m {
            #[inline(never)]
            pub fn filler(v: &mut [u64]) -> u64 {
                let mut h = $k as u64;
                let mut i = 0usize;
                while i < v.len() {
                    let mut r = 0u32;
                    while r < $n {
                        h = h.rotate_left(7 + r) ^ v[i].wrapping_mul(0xff51_afd7_ed55_8ccd);
                        r += 1;
                    }
                    if h & 1 == 0 {
                        v[i] = h;
                    }
                    i += 1;
                }
                h
            }

            #[inline(never)]
            pub fn call_const(sel: usize) -> u64 {
                let mut vec = Vec::with_capacity(sel + 3);
                vec.push(crate::common::shared_work($c, $k));
                vec.push(crate::common::shared_work($c, $k + 1));
                vec.push(crate::common::shared_work($c, $k + 2));
                vec.push(crate::common::shared_work($c, $k + 3));
                let p = crate::common::shared_pair($c, $k);
                let mut h = p[0] ^ p[1] ^ p[2] ^ p[3];
                for x in vec {
                    h ^= crate::common::sink(x);
                }
                h
            }

            #[inline(never)]
            pub fn call_dyn(x: u64) -> u64 {
                let r1 = crate::common::shared_work(x, $k);
                let r2 = crate::common::shared_work(x.wrapping_add(5), $k + 4);
                let p = crate::common::shared_pair(x, r1);
                crate::common::sink(r1 ^ r2 ^ p[0] ^ p[2])
            }
        }
    };
}

cgu_mod!(m_a, 42u64, 1u64, 1);
cgu_mod!(m_b, 99u64, 2u64, 3);
cgu_mod!(m_c, 77u64, 3u64, 5);
cgu_mod!(m_d, 123u64, 4u64, 7);

fn main() {
    let n = std::env::args().count() + 4;
    let mut buf: Vec<u64> = (0..n as u64 * 4).collect();
    let f = m_a::filler(&mut buf)
        ^ m_b::filler(&mut buf)
        ^ m_c::filler(&mut buf)
        ^ m_d::filler(&mut buf);
    let dyn_x = std::hint::black_box(n as u64 * 17 + 3);
    let a = m_a::call_const(n) ^ m_a::call_dyn(dyn_x);
    let b = m_b::call_const(n) ^ m_b::call_dyn(dyn_x + 1);
    let c = m_c::call_const(n) ^ m_c::call_dyn(dyn_x + 2);
    let d = m_d::call_const(n) ^ m_d::call_dyn(dyn_x + 3);
    let dp = dep::dep_total(n);
    println!("{f:016x} {a:016x} {b:016x} {c:016x} {d:016x} {dp:016x}");
}
