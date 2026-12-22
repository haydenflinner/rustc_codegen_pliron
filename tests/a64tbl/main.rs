// aarch64 byte-table lookups: vqtbl{1,2,3,4}q_u8 / vqtbx{1..4}q_u8 (16-byte
// indices) and vqtbl{1..4}_u8 / vqtbx{1..4}_u8 (8-byte), against a scalar
// model on random tables and indices (each index byte uniform over 0..=255,
// so most are out of range for the small tables). Prints one hash per
// form: the output must equal stock rustc's. httparse's NEON scanner is
// vqtbl1q_u8. The 8-byte forms trapped (`brk #1`) until 2026-12-22.
#![allow(unused, unnecessary_transmutes)]
#[cfg(target_arch = "aarch64")]
mod t {
    use core::arch::aarch64::*;
    use core::mem::transmute as t;
    use std::collections::BTreeMap;

    fn model(tab: &[[u8; 16]], idx: &[u8], pass: Option<&[u8]>) -> Vec<u8> {
        idx.iter()
            .enumerate()
            .map(|(i, &x)| {
                let x = x as usize;
                if x < 16 * tab.len() { tab[x / 16][x % 16] } else { pass.map_or(0, |p| p[i]) }
            })
            .collect()
    }

    #[target_feature(enable = "neon")]
    unsafe fn run(n: u32) -> (BTreeMap<&'static str, u32>, BTreeMap<&'static str, u64>) {
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut r = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut bad = BTreeMap::<&str, u32>::new();
        let mut hash = BTreeMap::<&str, u64>::new();
        for it in 0..n {
            let mut b16 = || -> [u8; 16] { t(((r() as u128) << 64) | r() as u128) };
            let tabs = [b16(), b16(), b16(), b16()];
            let mut idx = b16();
            if it % 3 == 0 {
                // Mostly in range for the bigger tables.
                for x in idx.iter_mut() {
                    *x &= 63;
                }
            }
            let pass = b16();
            let (i16v, i8v): (uint8x16_t, uint8x8_t) = (t(idx), t(*(idx.as_ptr() as *const [u8; 8])));
            let (p16, p8): (uint8x16_t, uint8x8_t) = (t(pass), t(*(pass.as_ptr() as *const [u8; 8])));
            let tv: [uint8x16_t; 4] = [t(tabs[0]), t(tabs[1]), t(tabs[2]), t(tabs[3])];
            let t2 = uint8x16x2_t(tv[0], tv[1]);
            let t3 = uint8x16x3_t(tv[0], tv[1], tv[2]);
            let t4 = uint8x16x4_t(tv[0], tv[1], tv[2], tv[3]);
            let mut chk = |name: &'static str, got: &[u8], want: Vec<u8>| {
                if got != &want[..] {
                    *bad.entry(name).or_default() += 1;
                }
                let h = hash.entry(name).or_default();
                for &g in got {
                    *h = h.rotate_left(7) ^ g as u64;
                }
            };
            let g16 = |v: uint8x16_t| -> [u8; 16] { t(v) };
            let g8 = |v: uint8x8_t| -> [u8; 8] { t(v) };
            chk("tbl1q", &g16(vqtbl1q_u8(tv[0], i16v)), model(&tabs[..1], &idx, None));
            chk("tbl2q", &g16(vqtbl2q_u8(t2, i16v)), model(&tabs[..2], &idx, None));
            chk("tbl3q", &g16(vqtbl3q_u8(t3, i16v)), model(&tabs[..3], &idx, None));
            chk("tbl4q", &g16(vqtbl4q_u8(t4, i16v)), model(&tabs[..4], &idx, None));
            chk("tbx1q", &g16(vqtbx1q_u8(p16, tv[0], i16v)), model(&tabs[..1], &idx, Some(&pass)));
            chk("tbx2q", &g16(vqtbx2q_u8(p16, t2, i16v)), model(&tabs[..2], &idx, Some(&pass)));
            chk("tbx3q", &g16(vqtbx3q_u8(p16, t3, i16v)), model(&tabs[..3], &idx, Some(&pass)));
            chk("tbx4q", &g16(vqtbx4q_u8(p16, t4, i16v)), model(&tabs[..4], &idx, Some(&pass)));
            chk("tbl1", &g8(vqtbl1_u8(tv[0], i8v)), model(&tabs[..1], &idx[..8], None));
            chk("tbl2", &g8(vqtbl2_u8(t2, i8v)), model(&tabs[..2], &idx[..8], None));
            chk("tbl3", &g8(vqtbl3_u8(t3, i8v)), model(&tabs[..3], &idx[..8], None));
            chk("tbl4", &g8(vqtbl4_u8(t4, i8v)), model(&tabs[..4], &idx[..8], None));
            chk("tbx1", &g8(vqtbx1_u8(p8, tv[0], i8v)), model(&tabs[..1], &idx[..8], Some(&pass[..8])));
            chk("tbx2", &g8(vqtbx2_u8(p8, t2, i8v)), model(&tabs[..2], &idx[..8], Some(&pass[..8])));
            chk("tbx3", &g8(vqtbx3_u8(p8, t3, i8v)), model(&tabs[..3], &idx[..8], Some(&pass[..8])));
            chk("tbx4", &g8(vqtbx4_u8(p8, t4, i8v)), model(&tabs[..4], &idx[..8], Some(&pass[..8])));
            // The 64-bit-table forms (vtbl1..4_u8, vtbx1..4_u8) build a
            // 16-byte table with vcombine and use the same intrinsics.
            let lo: uint8x8_t = t(*(tabs[0].as_ptr() as *const [u8; 8]));
            let hi: uint8x8_t = t(*(tabs[1].as_ptr() as *const [u8; 8]));
            let v2 = uint8x8x2_t(lo, hi);
            let m2: Vec<u8> = idx[..8]
                .iter()
                .map(|&x| match x {
                    0..8 => tabs[0][x as usize],
                    8..16 => tabs[1][x as usize - 8],
                    _ => 0,
                })
                .collect();
            chk("vtbl2", &g8(vtbl2_u8(v2, i8v)), m2);
            let m1: Vec<u8> = idx[..8].iter().enumerate().map(|(i, &x)| if x < 8 { tabs[0][x as usize] } else { pass[i] }).collect();
            chk("vtbx1", &g8(vtbx1_u8(p8, lo, i8v)), m1);
        }
        (bad, hash)
    }

    pub fn main() {
        let (bad, hash) = unsafe { run(20_000) };
        for (k, h) in &hash {
            println!("{k} {h:016x}");
        }
        println!("mismatches {} {bad:?}", bad.values().sum::<u32>());
    }
}

fn main() {
    #[cfg(target_arch = "aarch64")]
    t::main();
}
