// PLIRON_PARTINLINE_SLOTGEP: partinline's guard of drop glue that copies a
// two-byte `Option<u8>` out of a `Cell` into its own temporary before sroa
// (`store tag, t; store v, gep t, 1; load t; load gep t, 1`), as tokio's
// `coop::RestoreOnPending` does. The guard is copied in front of each call
// the inliner kept: a `None` budget skips the call. Restores are counted
// and summed, so a guard that skipped a `Some`, or ran the body for a
// `None`, changes the output.
use std::cell::Cell;
use std::hint::black_box;

thread_local! {
    static BUDGET: Cell<Option<u8>> = const { Cell::new(Some(128)) };
    static LOG: Cell<u64> = const { Cell::new(0) };
}

pub struct Restore(Cell<Option<u8>>);

impl Restore {
    #[inline]
    fn made_progress(&self) {
        self.0.set(None);
    }
}

impl Drop for Restore {
    #[inline]
    fn drop(&mut self) {
        if let Some(b) = self.0.get() {
            let _ = BUDGET.try_with(|c| c.set(Some(b)));
            let _ = LOG.try_with(|l| {
                let mut x = l.get();
                for k in 0..(b as u64 % 5 + 1) {
                    x = x.rotate_left(7) ^ (b as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(k);
                }
                l.set(x.wrapping_add(1));
            });
        }
    }
}

#[inline(never)]
pub fn poll(i: u64) -> u64 {
    let cur = BUDGET.with(|c| c.get());
    let r = Restore(Cell::new(cur));
    if let Some(b) = cur {
        BUDGET.with(|c| c.set(Some(b.wrapping_sub(1))));
    }
    if i % 3 != 1 {
        r.made_progress();
        return i * 2;
    }
    black_box(&r);
    i + 1
}

#[inline(never)]
pub fn poll2(i: u64, unconstrained: bool) -> u64 {
    let r = Restore(Cell::new(if unconstrained { None } else { Some(i as u8) }));
    if i % 5 == 0 {
        r.made_progress();
    }
    black_box(i)
}

fn main() {
    let mut t = 0u64;
    for i in 0..300u64 {
        t = t.wrapping_mul(31).wrapping_add(poll(black_box(i)));
        t = t.wrapping_mul(31).wrapping_add(poll2(black_box(i), black_box(i % 7 == 0)));
        if i % 50 == 0 {
            BUDGET.with(|c| c.set(if i % 100 == 0 { None } else { Some(200) }));
        }
    }
    println!("{t} {} {:?}", LOG.with(|l| l.get()), BUDGET.with(|c| c.get()));
}
