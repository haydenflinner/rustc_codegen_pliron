// PLIRON_A64_ISB: `core::hint::spin_loop` on aarch64 is one `isb` (CLIF
// `a64_isb`), not a call to the `__pliron_llvm_aarch64_isb` stub, so a
// function that spins is a leaf (tokio's `list::Rx::pop` saved ten
// registers per call for it). Output: the spinner sees the other thread's
// count, and loads are not moved across the barrier.
use std::sync::atomic::{AtomicUsize, Ordering::*};

#[inline(never)]
pub fn wait(a: &AtomicUsize, b: &AtomicUsize, n: usize) -> usize {
    let mut k = 0usize;
    loop {
        let x = a.load(Acquire);
        if x >= n {
            return x + (k > 0) as usize * 0 + b.load(Relaxed);
        }
        k += 1;
        std::hint::spin_loop();
    }
}

#[inline(never)]
pub fn spin_n(p: &mut u64, n: u32) -> u64 {
    // Plain memory around the hint: each trip reads what the last wrote.
    for i in 0..n {
        *p = p.wrapping_mul(6364136223846793005).wrapping_add(i as u64);
        std::hint::spin_loop();
    }
    *p
}

fn main() {
    let a = AtomicUsize::new(0);
    let b = AtomicUsize::new(3);
    std::thread::scope(|s| {
        s.spawn(|| {
            for _ in 0..1000 {
                a.fetch_add(1, Relaxed);
            }
        });
        println!("{}", wait(&a, &b, 1000) >= 1003);
    });
    let mut x = 7u64;
    println!("{}", spin_n(&mut x, 1000));
}
