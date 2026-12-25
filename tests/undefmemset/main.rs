// PLIRON_UNDEFMEMSET: an all-uninit repeat (`[MaybeUninit::uninit(); N]`)
// is a memset of `undef` in rustc's MIR lowering; it must not become a
// real fill. The buffers here are written before every read, so the output
// does not depend on what the bytes held.
use std::hint::black_box;
use std::mem::MaybeUninit;

pub struct List {
    inner: [MaybeUninit<u64>; 32],
    len: usize,
}

impl List {
    #[inline(never)]
    pub fn new() -> List {
        List { inner: [const { MaybeUninit::uninit() }; 32], len: 0 }
    }
    #[inline(always)]
    fn push(&mut self, v: u64) {
        if self.len < 32 {
            self.inner[self.len] = MaybeUninit::new(v);
            self.len += 1;
        }
    }
    #[inline(always)]
    fn sum(&self) -> u64 {
        let mut s = 0u64;
        for i in 0..self.len {
            s = s.wrapping_mul(31).wrapping_add(unsafe { self.inner[i].assume_init() });
        }
        s
    }
}

#[inline(never)]
pub fn fill(n: usize) -> u64 {
    let mut l = List::new();
    for i in 0..n {
        l.push((i as u64) * 7 + 3);
    }
    l.sum()
}

#[inline(never)]
pub fn bytes(n: usize) -> u32 {
    let mut b: [MaybeUninit<u8>; 256] = [MaybeUninit::uninit(); 256];
    for i in 0..n.min(256) {
        b[i] = MaybeUninit::new(i as u8 ^ 0x5a);
    }
    let mut h = 0u32;
    for i in 0..n.min(256) {
        h = h.rotate_left(5) ^ unsafe { b[i].assume_init() } as u32;
    }
    h
}

fn main() {
    let mut t = 0u64;
    for n in 0..40 {
        t = t.wrapping_add(fill(black_box(n)));
        t = t.wrapping_add(bytes(black_box(n * 7)) as u64);
    }
    // A volatile all-uninit fill is not this case: write_bytes of a byte.
    let mut v = [1u8; 64];
    unsafe { std::ptr::write_volatile(&mut v, [0u8; 64]) };
    println!("{t} {}", v.iter().map(|&x| x as u32).sum::<u32>());
}
