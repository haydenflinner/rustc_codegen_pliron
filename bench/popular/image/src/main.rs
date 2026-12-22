//! image: a fixed generated 640x480 RGBA picture is resized (Lanczos3 down,
//! Triangle up), converted to grayscale and to RGB, blurred, encoded to PNG
//! in memory and decoded again. `popular-image ITERS` prints
//! `chk <checksum> ns <ns>`.
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use std::hint::black_box;
use std::io::Cursor;
use std::time::Instant;

fn picture(w: u32, h: u32) -> RgbaImage {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    RgbaImage::from_fn(w, h, |i, j| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        // Smooth gradients and rings with a little noise: compressible like
        // a photo, not like random bytes.
        let r = ((i * 255) / w) as u8;
        let g = ((j * 255) / h) as u8;
        let d = (i as i64 - w as i64 / 2).pow(2) + (j as i64 - h as i64 / 2).pow(2);
        let b = ((d as f64).sqrt() as u32 * 3 % 256) as u8;
        let n = (x & 7) as u8;
        Rgba([r.wrapping_add(n), g ^ n, b, 255 - (n << 2)])
    })
}

fn sum(b: &[u8]) -> u64 {
    b.iter().step_by(31).fold(b.len() as u64, |s, &v| s.rotate_left(5) ^ v as u64)
}

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(4);
    let img = picture(640, 480);
    let mut png = Vec::with_capacity(4 << 20);
    let t0 = Instant::now();
    let mut chk = 0u64;
    for _ in 0..iters {
        let src = black_box(&img);
        let small = imageops::resize(src, 320, 240, FilterType::Lanczos3);
        let big = imageops::resize(&small, 800, 600, FilterType::Triangle);
        let dynimg = DynamicImage::ImageRgba8(big);
        let gray = dynimg.to_luma8();
        let rgb = dynimg.to_rgb8();
        let blur = imageops::blur(&small, 1.5);
        png.clear();
        DynamicImage::ImageRgb8(rgb).write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        let back = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap().to_rgb8();
        chk = chk.wrapping_mul(1_000_003).wrapping_add(
            sum(gray.as_raw()) ^ sum(blur.as_raw()).rotate_left(7) ^ sum(back.as_raw()).rotate_left(13) ^ png.len() as u64,
        );
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
