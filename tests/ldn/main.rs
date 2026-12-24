//! Interleaved pixel loops (image's `cicp` conversions): RGB/RGBA fields
//! loaded and stored as structures (`ld3`/`ld4`/`st3`/`st4` under
//! `PLIRON_A64_LDN`), `u32 -> u8` lane stores merged (`PLIRON_A64_NSTMERGE`),
//! `round() as u8` (`PLIRON_A64_FCVTAU`), the clamp's vector `umax v, 0`
//! (`PLIRON_SATCLAMP_VEC`). Edge values: NaN, negatives, values past 255,
//! `.5` ties; every length up to 70 and a few more, unaligned slices.
use std::hint::black_box;

#[inline(never)]
fn luma(inp: &[f32], out: &mut [u8], c: [f32; 3]) {
    for (rgb, o) in inp.as_chunks::<3>().0.iter().zip(out.iter_mut()) {
        let l = rgb[0] * c[0] + rgb[1] * c[1] + rgb[2] * c[2];
        *o = (l * 255.0).round() as u8;
    }
}
#[inline(never)]
fn luma_rgba(inp: &[f32], out: &mut [u8], c: [f32; 3]) {
    for (p, o) in inp.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
        *o = (p[0] * c[0] + p[1] * c[1] + p[2] * c[2]).round() as u8;
    }
}
#[inline(never)]
fn to_u8_rgb(inp: &[f32], out: &mut [u8]) {
    for (p, o) in inp.as_chunks::<3>().0.iter().zip(out.as_chunks_mut::<3>().0.iter_mut()) {
        for k in 0..3 {
            o[k] = (p[k] * 255.0).round() as u8;
        }
    }
}
#[inline(never)]
fn drop_alpha(inp: &[f32], out: &mut [f32]) {
    for (rgba, rgb) in inp.as_chunks::<4>().0.iter().zip(out.as_chunks_mut::<3>().0.iter_mut()) {
        rgb[0] = rgba[0];
        rgb[1] = rgba[1];
        rgb[2] = rgba[2];
    }
}
#[inline(never)]
fn add_alpha(inp: &[f32], out: &mut [f32]) {
    for (rgb, rgba) in inp.as_chunks::<3>().0.iter().zip(out.as_chunks_mut::<4>().0.iter_mut()) {
        rgba[0] = rgb[0];
        rgba[1] = rgb[1];
        rgba[2] = rgb[2];
        rgba[3] = 1.0;
    }
}
#[inline(never)]
fn bgr_u8(px: &mut [u8]) {
    for p in px.as_chunks_mut::<3>().0.iter_mut() {
        p.swap(0, 2);
    }
}
#[inline(never)]
fn rgba_u16_sum(px: &[u16], out: &mut [u16]) {
    for (p, o) in px.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
        *o = p[0].wrapping_add(p[1]).wrapping_add(p[2]) ^ p[3];
    }
}
#[inline(never)]
fn split_f64(inp: &[f64], a: &mut [f64], b: &mut [f64], c: &mut [f64]) {
    for (((p, x), y), z) in inp.as_chunks::<3>().0.iter().zip(a.iter_mut()).zip(b.iter_mut()).zip(c.iter_mut()) {
        *x = p[0];
        *y = p[1] * 2.0;
        *z = p[2] - p[0];
    }
}

fn mix(h: &mut u64, x: u64) {
    *h = (*h ^ x).wrapping_mul(0x100_0000_01b3);
}

fn main() {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let special = [f32::NAN, -1.0, -0.5, 0.0, 0.5 / 255.0, 1.5 / 255.0, 2.5 / 255.0, 1.0, 1.001, 2.0, 300.0, f32::INFINITY, f32::NEG_INFINITY, 1e-40];
    let mut ws: Vec<usize> = (0..=70).collect();
    ws.extend([127, 128, 129, 255, 256, 257, 1000]);
    for &w in &ws {
        for skew in 0..2usize {
            let inp: Vec<f32> = (0..w * 4 + 8)
                .map(|i| if i % 7 == 3 { special[i % special.len()] } else { ((i * 37 % 101) as f32) / 100.0 })
                .collect();
            let inp = &inp[skew..skew + w * 4];
            let mut o = vec![0u8; w];
            let mut o2 = vec![0u8; w];
            let mut o3 = vec![0u8; w * 3];
            let mut f3 = vec![0f32; w * 3];
            let mut f4 = vec![0f32; w * 4];
            luma(black_box(&inp[..w * 3]), &mut o, [0.2126, 0.7152, 0.0722]);
            luma_rgba(black_box(inp), &mut o2, [54.2, 182.4, 18.4]);
            to_u8_rgb(black_box(&inp[..w * 3]), &mut o3);
            drop_alpha(black_box(inp), &mut f3);
            add_alpha(black_box(&f3), &mut f4);
            let mut b: Vec<u8> = (0..w * 3 + 1).map(|i| (i * 7) as u8).collect();
            bgr_u8(black_box(&mut b[skew..]));
            let u: Vec<u16> = (0..w * 4).map(|i| (i * 2654435761usize >> 7) as u16).collect();
            let mut us = vec![0u16; w];
            rgba_u16_sum(black_box(&u), &mut us);
            let d: Vec<f64> = (0..w * 3).map(|i| i as f64 * 0.25 - 3.0).collect();
            let (mut da, mut db, mut dc) = (vec![0f64; w], vec![0f64; w], vec![0f64; w]);
            split_f64(black_box(&d), &mut da, &mut db, &mut dc);
            for x in o.iter().chain(&o2).chain(&o3).chain(&b) {
                mix(&mut h, u64::from(*x));
            }
            for x in f3.iter().chain(&f4) {
                mix(&mut h, u64::from(x.to_bits()));
            }
            for x in &us {
                mix(&mut h, u64::from(*x));
            }
            for x in da.iter().chain(&db).chain(&dc) {
                mix(&mut h, x.to_bits());
            }
        }
    }
    println!("{h:016x}");
}
