#![feature(integer_atomics)]

use std::sync::atomic::{AtomicI128, AtomicU128, Ordering};
use std::thread;

static COUNT: AtomicU128 = AtomicU128::new(1u128 << 64);

fn simple_ops() {
    let a = AtomicU128::new(0x1234_5678_9abc_def0_1357_9bdf_2468_ace0u128);
    assert_eq!(a.load(Ordering::SeqCst), 0x1234_5678_9abc_def0_1357_9bdf_2468_ace0u128);
    a.store(7, Ordering::SeqCst);
    assert_eq!(a.load(Ordering::SeqCst), 7);
    assert_eq!(a.compare_exchange(7, (1u128 << 96) + 11, Ordering::SeqCst, Ordering::SeqCst), Ok(7));
    assert_eq!(a.compare_exchange(7, 999, Ordering::SeqCst, Ordering::SeqCst), Err((1u128 << 96) + 11));
    assert_eq!(a.fetch_add((1u128 << 64) + 5, Ordering::SeqCst), (1u128 << 96) + 11);
    assert_eq!(a.load(Ordering::SeqCst), (1u128 << 96) + (1u128 << 64) + 16);
    assert_eq!(a.fetch_sub(16, Ordering::SeqCst), (1u128 << 96) + (1u128 << 64) + 16);
    assert_eq!(a.fetch_or(0xf0f0_u128 << 64, Ordering::SeqCst), (1u128 << 96) + (1u128 << 64));
    assert_eq!(a.fetch_and(!(0xffu128 << 64), Ordering::SeqCst), (1u128 << 96) + (0xf0f1u128 << 64));
    assert_eq!(a.fetch_xor(0xaaaa_u128 << 64, Ordering::SeqCst), (1u128 << 96) + (0xf000u128 << 64));
    assert_eq!(a.swap(42, Ordering::SeqCst), (1u128 << 96) + (0x5aaau128 << 64));
    assert_eq!(a.fetch_max(100, Ordering::SeqCst), 42);
    assert_eq!(a.load(Ordering::SeqCst), 100);
    assert_eq!(a.fetch_min(50, Ordering::SeqCst), 100);
    assert_eq!(a.load(Ordering::SeqCst), 50);
    assert_eq!(a.fetch_nand(0xff, Ordering::SeqCst), 50);
    assert_eq!(a.load(Ordering::SeqCst), u128::MAX - 50);

    let c = AtomicU128::new(u128::MAX);
    assert_eq!(c.fetch_add(1, Ordering::SeqCst), u128::MAX);
    assert_eq!(c.load(Ordering::SeqCst), 0);
    assert_eq!(c.fetch_sub(1, Ordering::SeqCst), 0);
    assert_eq!(c.load(Ordering::SeqCst), u128::MAX);

    let s = AtomicI128::new(-5);
    assert_eq!(s.fetch_max(-1, Ordering::SeqCst), -5);
    assert_eq!(s.load(Ordering::SeqCst), -1);
    assert_eq!(s.fetch_min(-100, Ordering::SeqCst), -1);
    assert_eq!(s.load(Ordering::SeqCst), -100);
}

fn contended_add() {
    const THREADS: u128 = 4;
    const ITERS: u128 = 2_000;
    let before = COUNT.load(Ordering::SeqCst);
    let hs: Vec<_> = (0..THREADS)
        .map(|_| thread::spawn(|| {
            for _ in 0..ITERS {
                COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }))
        .collect();
    for h in hs { h.join().unwrap(); }
    assert_eq!(COUNT.load(Ordering::SeqCst), before + THREADS * ITERS);
}

fn main() {
    simple_ops();
    contended_add();
    println!("atomic128 ok");
}
