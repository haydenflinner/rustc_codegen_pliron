// PLIRON_SLP_BYTES: image's `vertical_sample` reads an RGBA8 pixel as one
// word, takes its four channels apart (through `channels4`'s `[255; 4]`
// copy) and accumulates `channel as f32 * w` per channel. With the knob
// the four lanes are one `f32x4` accumulator fed by
// `uwiden_low(uwiden_low(word))`. `bgra` swaps two channels (lane k is
// not byte k: stays scalar), `rgb3` copies three bytes (lane 3 is the
// constant 255).
use std::hint::black_box;

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Px(pub [u8; 4]);
impl Px {
    #[inline]
    fn channels4(&self) -> (u8, u8, u8, u8) {
        let mut c = [255u8; 4];
        c[0..4].copy_from_slice(&self.0);
        (c[0], c[1], c[2], c[3])
    }
    #[inline]
    fn channels3(&self) -> (u8, u8, u8, u8) {
        let mut c = [255u8; 4];
        c[0..3].copy_from_slice(&self.0[..3]);
        (c[0], c[1], c[2], c[3])
    }
}

pub struct Img {
    w: u32,
    h: u32,
    data: Vec<u8>,
}
impl Img {
    #[inline]
    fn get_pixel(&self, x: u32, y: u32) -> Px {
        if x >= self.w || y >= self.h {
            panic!("oob {x} {y}")
        }
        let i = (y as usize * self.w as usize + x as usize) * 4;
        let a: &[u8; 4] = self.data[i..i + 4].try_into().unwrap();
        Px(*a)
    }
}

#[inline(never)]
pub fn vsample(img: &Img, x: u32, left: u32, ws: &[f32]) -> [f32; 4] {
    let mut t = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (i, w) in ws.iter().enumerate() {
        let (k1, k2, k3, k4) = img.get_pixel(x, left + i as u32).channels4();
        t.0 += k1 as f32 * w;
        t.1 += k2 as f32 * w;
        t.2 += k3 as f32 * w;
        t.3 += k4 as f32 * w;
    }
    [t.0, t.1, t.2, t.3]
}

#[inline(never)]
pub fn bgra(img: &Img, x: u32, left: u32, ws: &[f32]) -> [f32; 4] {
    let mut t = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (i, w) in ws.iter().enumerate() {
        let (k1, k2, k3, k4) = img.get_pixel(x, left + i as u32).channels4();
        t.0 += k3 as f32 * w;
        t.1 += k2 as f32 * w;
        t.2 += k1 as f32 * w;
        t.3 += k4 as f32 * w;
    }
    [t.0, t.1, t.2, t.3]
}

#[inline(never)]
pub fn rgb3(img: &Img, x: u32, left: u32, ws: &[f32]) -> [f32; 4] {
    let mut t = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (i, w) in ws.iter().enumerate() {
        let (k1, k2, k3, k4) = img.get_pixel(x, left + i as u32).channels3();
        t.0 += k1 as f32 * w;
        t.1 += k2 as f32 * w;
        t.2 += k3 as f32 * w;
        t.3 += k4 as f32 * w;
    }
    [t.0, t.1, t.2, t.3]
}

// The words built by hand: `w >> 8k` truncated, and `(w >> 8k) & 255`.
#[inline(never)]
pub fn words(px: &[u32], ws: &[f32]) -> [f32; 4] {
    let mut t = [0.0f32; 4];
    for (p, w) in px.iter().zip(ws) {
        let p = black_box(*p);
        t[0] += (p as u8) as f32 * w;
        t[1] += ((p >> 8) & 255) as f32 * w;
        t[2] += ((p >> 16) as u8) as f32 * w;
        t[3] += (p >> 24) as f32 * w;
    }
    t
}

fn model(img: &Img, x: u32, left: u32, ws: &[f32], order: [usize; 4], n: usize) -> [f32; 4] {
    let mut t = [0.0f32; 4];
    for (i, w) in ws.iter().enumerate() {
        let y = left as usize + i;
        let o = (y * img.w as usize + x as usize) * 4;
        let p = &img.data[o..o + 4];
        for k in 0..4 {
            let c = if order[k] < n { p[order[k]] } else { 255 };
            t[k] += black_box(c) as f32 * w;
        }
    }
    t
}

fn main() {
    let (w, h) = (37u32, 41u32);
    let mut s = 0x2545_f491u32;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    };
    let data: Vec<u8> = (0..w * h * 4).map(|_| rnd() as u8).collect();
    let img = Img { w, h, data };
    let ws: Vec<f32> = (0..13).map(|i| 0.05 + i as f32 * 0.013).collect();
    let px: Vec<u32> = (0..29).map(|_| rnd()).collect();
    let mut acc = 0u64;
    let mut mism = 0;
    let mut mix = |r: [f32; 4]| {
        for f in r {
            acc = acc.wrapping_mul(1_000_003).wrapping_add(f.to_bits() as u64);
        }
    };
    for x in 0..w {
        for left in 0..h - 13 {
            for n in [0usize, 1, 5, 13] {
                let ws = &ws[..n];
                let a = vsample(black_box(&img), x, left, black_box(ws));
                let b = bgra(black_box(&img), x, left, black_box(ws));
                let c = rgb3(black_box(&img), x, left, black_box(ws));
                mism += (a != model(&img, x, left, ws, [0, 1, 2, 3], 4)) as u32;
                mism += (b != model(&img, x, left, ws, [2, 1, 0, 3], 4)) as u32;
                mism += (c != model(&img, x, left, ws, [0, 1, 2, 3], 3)) as u32;
                mix(a);
                mix(b);
                mix(c);
            }
        }
    }
    for n in 0..px.len() {
        mix(words(black_box(&px[..n]), black_box(&ws[..n.min(13)])));
    }
    println!("acc {acc}");
    println!("mismatches {mism}");
}
