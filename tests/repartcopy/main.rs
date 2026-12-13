use std::hint::black_box;

#[derive(Clone)]
struct Wide([u64; 9]);

#[inline(never)]
fn swap_wide(a: &mut Wide, b: &mut Wide) {
    std::mem::swap(a, b);
}

#[inline(never)]
fn extend(v: &mut Vec<u8>, bytes: &[u8]) {
    v.extend_from_slice(bytes);
}

macro_rules! extend_caller {
    ($m:ident, $k:expr) => {
        mod $m {
            #[inline(never)]
            pub fn go(v: &mut Vec<u8>) {
                crate::extend(v, &[$k, $k ^ 3, 17]);
            }
        }
    };
}

extend_caller!(m0, 0);
extend_caller!(m1, 1);
extend_caller!(m2, 2);
extend_caller!(m3, 3);
extend_caller!(m4, 4);
extend_caller!(m5, 5);
extend_caller!(m6, 6);
extend_caller!(m7, 7);

fn main() {
    let mut a = Wide([1; 9]);
    let mut b = Wide([2; 9]);
    for _ in 0..8 {
        swap_wide(black_box(&mut a), black_box(&mut b));
    }
    let mut v = Vec::new();
    for _ in 0..2 {
        m0::go(black_box(&mut v));
        m1::go(black_box(&mut v));
        m2::go(black_box(&mut v));
        m3::go(black_box(&mut v));
        m4::go(black_box(&mut v));
        m5::go(black_box(&mut v));
        m6::go(black_box(&mut v));
        m7::go(black_box(&mut v));
    }
    let sum: u64 = a.0.iter().chain(&b.0).sum::<u64>() + v.iter().map(|&x| x as u64).sum::<u64>();
    println!("{sum}");
}
