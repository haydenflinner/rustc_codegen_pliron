// PLIRON_A64_ATOMFREE: aarch64's LL/SC atomic loops (no LSE) take
// allocated registers instead of the fixed callee-saved x24-x28. Every
// RMW op at every width, compare-exchange (strong and weak), under four
// threads, plus single-threaded values checked against a model; a leaf
// with one `fetch_sub` (tokio's `DropRef`) must keep the caller's values.
use std::sync::atomic::*;
use std::sync::atomic::Ordering::*;

macro_rules! single {
    ($A:ty, $T:ty, $out:ident) => {{
        let vals: [$T; 6] = [0, 1, 3, <$T>::MAX, <$T>::MAX / 2, 0x55 as $T];
        for &a in &vals {
            for &b in &vals {
                let x = <$A>::new(a);
                let mut h = 0u64;
                h = h.wrapping_mul(31).wrapping_add(x.fetch_add(b, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_sub(a, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_and(b, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_or(a, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_xor(b, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_nand(a, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_max(b, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.fetch_min(a, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(x.swap(b, AcqRel) as u64);
                h = h.wrapping_mul(31).wrapping_add(match x.compare_exchange(b, a, AcqRel, Acquire) { Ok(v) => v as u64, Err(v) => !(v as u64) });
                h = h.wrapping_mul(31).wrapping_add(match x.compare_exchange(b, a, AcqRel, Acquire) { Ok(v) => v as u64, Err(v) => !(v as u64) });
                h = h.wrapping_mul(31).wrapping_add(x.load(SeqCst) as u64);
                $out = $out.wrapping_mul(1000003).wrapping_add(h);
            }
        }
    }};
}

#[inline(never)]
fn drop_ref(p: &AtomicUsize) -> bool {
    p.fetch_sub(64, AcqRel) >> 6 == 1
}

#[inline(never)]
fn keep(a: u64, b: u64, c: u64, p: &AtomicUsize) -> u64 {
    // Values live across the leaf's call.
    let r = drop_ref(p);
    a.wrapping_mul(3) ^ b.rotate_left(7) ^ c ^ r as u64
}

fn main() {
    let mut out = 0u64;
    single!(AtomicU8, u8, out);
    single!(AtomicU16, u16, out);
    single!(AtomicU32, u32, out);
    single!(AtomicU64, u64, out);
    single!(AtomicI8, i8, out);
    single!(AtomicI16, i16, out);
    single!(AtomicI32, i32, out);
    single!(AtomicI64, i64, out);
    println!("single {out}");

    let c64 = AtomicU64::new(0);
    let c16 = AtomicU16::new(0);
    let mx = AtomicI32::new(i32::MIN);
    let cas = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let (c64, c16, mx, cas) = (&c64, &c16, &mx, &cas);
            s.spawn(move || {
                for i in 0..20000u64 {
                    c64.fetch_add(i ^ t, Relaxed);
                    c16.fetch_sub(1, AcqRel);
                    mx.fetch_max(((i * 7919 + t) % 100003) as i32, AcqRel);
                    let mut cur = cas.load(Relaxed);
                    loop {
                        match cas.compare_exchange_weak(cur, cur + 1, AcqRel, Relaxed) {
                            Ok(_) => break,
                            Err(v) => cur = v,
                        }
                    }
                }
            });
        }
    });
    println!("threads {} {} {} {}", c64.load(SeqCst), c16.load(SeqCst), mx.load(SeqCst), cas.load(SeqCst));
    let p = AtomicUsize::new(64 * 3);
    let mut k = 0u64;
    for i in 0..3u64 {
        k = k.wrapping_add(keep(i, i + 1, i * 5, &p));
    }
    println!("keep {k} {}", p.load(SeqCst));
}
