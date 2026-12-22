// PLIRON_MEMFAST_STRIDE: a runtime-size copy whose size is a known multiple
// of a stride drops the inline tiers that hold no multiple of it; sizes the
// dropped tiers covered go to the libc call. Every length 0..=200 is copied
// (forward, and overlapping both ways through `copy_within`) and every byte
// of the destination is hashed, so a misrouted size shows in the output.
// `PLIRON_MEMFAST_STRIDE_FORCE=<s>` claims a wrong stride at every site.
use std::hint::black_box;

fn h(acc: u64, b: &[u8]) -> u64 {
    b.iter().fold(acc, |a, &x| (a ^ x as u64).wrapping_mul(0x100_0000_01b3))
}

#[inline(never)]
fn bytes_loop(dst: &mut [u8], src: &[u8], max: usize) -> u64 {
    let mut acc = 0xcbf2_9ce4_8422_2325;
    for n in 0..=max {
        dst.fill(0xee);
        dst[..n].copy_from_slice(&src[..n]);
        acc = h(acc, dst);
        dst.copy_within(1..1 + n, 0);
        acc = h(acc, dst);
        dst.copy_within(0..n, 3);
        acc = h(acc, dst);
    }
    acc
}

#[inline(never)]
fn words_loop(dst: &mut [u64], src: &[u64], max: usize) -> u64 {
    let mut acc = 7;
    for k in 0..=max {
        dst.fill(0x5555);
        dst[..k].copy_from_slice(&src[..k]);
        acc = dst.iter().fold(acc, |a, &x| (a ^ x).wrapping_mul(0x100_0000_01b3));
    }
    acc
}

#[inline(never)]
fn triples_loop(dst: &mut [[u32; 3]], src: &[[u32; 3]], max: usize) -> u64 {
    let mut acc = 11;
    for k in 0..=max {
        dst.fill([9; 3]);
        dst[..k].copy_from_slice(&src[..k]);
        acc = dst.iter().flatten().fold(acc, |a, &x| (a ^ x as u64).wrapping_mul(0x100_0000_01b3));
    }
    acc
}

// Stride 40: over 32, no inline tier can run (the plain libc call).
#[inline(never)]
pub fn copy_s40(dst: &mut [[u8; 40]], src: &[[u8; 40]], k: usize) {
    dst[..k].copy_from_slice(&src[..k]);
}

fn main() {
    let src: Vec<u8> = (0..256u32).map(|i| (i * 37 + 11) as u8).collect();
    let mut dst = vec![0u8; 220];
    let a = bytes_loop(black_box(&mut dst), black_box(&src), black_box(200));
    let ws: Vec<u64> = (0..40u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15)).collect();
    let mut wd = vec![0u64; 40];
    let b = words_loop(black_box(&mut wd), black_box(&ws), black_box(30));
    let ts: Vec<[u32; 3]> = (0..30u32).map(|i| [i, i * 3, i ^ 0x55]).collect();
    let mut td = vec![[0u32; 3]; 30];
    let c = triples_loop(black_box(&mut td), black_box(&ts), black_box(20));
    let bs: Vec<[u8; 40]> = (0..8u8).map(|i| [i.wrapping_mul(29); 40]).collect();
    let mut bd = vec![[1u8; 40]; 8];
    let mut d = 3u64;
    for k in 0..=8 {
        copy_s40(black_box(&mut bd), black_box(&bs), black_box(k));
        d = h(d, bd.as_flattened());
    }
    println!("{a:x} {b:x} {c:x} {d:x}");
}
