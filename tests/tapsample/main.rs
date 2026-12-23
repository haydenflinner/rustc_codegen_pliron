// image's `horizontal_sample` tap loop (PLIRON_NFOLD_EARLY,
// PLIRON_BCHECK_NARROW): `get_pixel(left + i as u32, y)` under
// `ws.iter().enumerate()`, checked `x < w`, the slice range `i..i + 4`
// and its end against the buffer. The versioned loop must take the slow
// copy whenever a tap would fail: past the row, past a short buffer, and
// with `left` near `u32::MAX` (the index wraps in 32 bits).
use std::hint::black_box;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub struct Img {
    w: u32,
    h: u32,
    data: Vec<f32>,
}

impl Img {
    #[inline]
    fn pixel_indices(&self, x: u32, y: u32) -> Option<std::ops::Range<usize>> {
        if x >= self.w || y >= self.h {
            return None;
        }
        let i = (y as usize * self.w as usize + x as usize) * 4;
        Some(i..i + 4)
    }
    #[inline]
    fn get_pixel(&self, x: u32, y: u32) -> &[f32; 4] {
        match self.pixel_indices(x, y) {
            None => panic!("oob"),
            Some(r) => {
                let s = &self.data[r];
                unsafe { &*(s.as_ptr() as *const [f32; 4]) }
            }
        }
    }
}

#[inline(never)]
pub fn row(img: &Img, ws: &[f32], left: u32, y: u32) -> [f32; 4] {
    let mut t = [0.0f32; 4];
    for (i, w) in ws.iter().enumerate() {
        let p = img.get_pixel(left.wrapping_add(i as u32), y);
        t[0] += p[0] * w;
        t[1] += p[1] * w;
        t[2] += p[2] * w;
        t[3] += p[3] * w;
    }
    t
}

fn probe(img: &Img, ws: &[f32], left: u32, y: u32) -> String {
    match catch_unwind(AssertUnwindSafe(|| row(img, black_box(ws), black_box(left), black_box(y)))) {
        Ok(t) => format!("{:?}", t),
        Err(_) => "panic".to_string(),
    }
}

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    let (w, h) = (40u32, 3u32);
    let full: Vec<f32> = (0..w * h * 4).map(|i| (i % 97) as f32 * 0.25).collect();
    let img = Img { w, h, data: full.clone() };
    // A buffer one pixel short: the last pixel's slice check fails.
    let short = Img { w, h, data: full[..full.len() - 4].to_vec() };
    let mut acc = 0.0f64;
    for n in [0usize, 1, 3, 9, 16, 17] {
        let ws: Vec<f32> = (0..n).map(|i| 1.0 / (1.0 + i as f32)).collect();
        for y in 0..h + 1 {
            for left in (0..w + 2).chain([u32::MAX - 20, u32::MAX - 2, u32::MAX]) {
                for im in [&img, &short] {
                    let s = probe(im, &ws, left, y);
                    if s == "panic" {
                        acc += 1.0;
                    }
                    println!("{n} {y} {left} {s}");
                }
            }
        }
    }
    println!("panics {acc}");
}
