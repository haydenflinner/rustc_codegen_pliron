// PLIRON_INLINE_LEAN_TP=3: the lean wrapper test after a two-pass refusal,
// where the site's first argument is a small caller slot. tokio's coop path
// shape: a thread-local budget read through `try_with(..).unwrap_or(default)`,
// whose `Ok` arm drops the unused default `Poll::Ready(Restore(None))`
// through `drop_glue::<Poll<Restore>>` (raw score passes, mode 2 refuses).
// Restores are counted and hashed, so a wrong inline changes the output.
use std::cell::Cell;
use std::hint::black_box;
use std::task::Poll;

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

#[inline]
fn poll_proceed() -> Poll<Restore> {
    BUDGET
        .try_with(|cell| {
            let cur = cell.get();
            match cur {
                Some(0) => Poll::Pending,
                Some(b) => {
                    cell.set(Some(b - 1));
                    Poll::Ready(Restore(Cell::new(cur)))
                }
                None => Poll::Ready(Restore(Cell::new(None))),
            }
        })
        .unwrap_or(Poll::Ready(Restore(Cell::new(None))))
}

#[inline(never)]
pub fn step(i: u64) -> u64 {
    let r = match poll_proceed() {
        Poll::Ready(r) => r,
        Poll::Pending => {
            BUDGET.with(|c| c.set(Some(3)));
            return 7;
        }
    };
    if i % 3 != 1 {
        r.made_progress();
        return i * 2;
    }
    black_box(&r);
    i + 1
}

fn main() {
    let mut t = 0u64;
    for i in 0..500u64 {
        t = t.wrapping_mul(31).wrapping_add(step(black_box(i)));
        if i % 64 == 0 {
            BUDGET.with(|c| c.set(if i % 128 == 0 { None } else { Some(40) }));
        }
    }
    println!("{t} {} {:?}", LOG.with(|l| l.get()), BUDGET.with(|c| c.get()));
}
