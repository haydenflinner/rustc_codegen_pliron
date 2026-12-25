// `PLIRON_EHRESUME=1`: callees with drop glue on their unwind paths are
// inlined into invokes whose pads clean up too, so each inlined `resume`
// (`_Unwind_Resume`, an invoke of the outer pad) becomes a jump to that
// pad. Panics start at every depth; every value is dropped once, inner
// first, and the panic is caught at the top. The output is stock rustc's.

use std::cell::RefCell;
use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};

thread_local!(static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });

struct Noisy(&'static str, u32);
impl Drop for Noisy {
    fn drop(&mut self) {
        LOG.with(|l| l.borrow_mut().push(format!("drop {} {}", self.0, self.1)));
    }
}

#[inline(never)]
fn maybe_panic(x: u32, at: u32) -> u32 {
    if black_box(x) == at {
        panic!("boom {x}");
    }
    x.wrapping_mul(7)
}

#[inline(always)]
fn leaf(x: u32, at: u32) -> u32 {
    let _l = Noisy("leaf", x);
    let v = vec![Noisy("lv", x)];
    let r = maybe_panic(x, at);
    black_box(&v);
    r + 1
}

#[inline(always)]
fn mid(x: u32, at: u32) -> u32 {
    let _m = Noisy("mid", x);
    let s = String::from("mid-owned");
    let a = leaf(x, at);
    let _m2 = Noisy("mid2", a);
    let b = leaf(x + 1, at);
    black_box(&s);
    a ^ b
}

#[inline(always)]
fn top(x: u32, at: u32) -> u32 {
    let _t = Noisy("top", x);
    let v: Vec<Noisy> = (0..2).map(|i| Noisy("tv", x + i)).collect();
    let a = mid(x, at);
    let b = mid(x + 10, at);
    black_box(&v);
    a.wrapping_add(b)
}

#[inline(never)]
fn run(at: u32) -> Result<u32, ()> {
    catch_unwind(AssertUnwindSafe(|| top(black_box(1), at))).map_err(|_| ())
}

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    for at in [0, 1, 2, 7, 11, 12, 99] {
        LOG.with(|l| l.borrow_mut().clear());
        let r = run(at);
        let log = LOG.with(|l| l.borrow().join(", "));
        println!("at={at} -> {r:?}: {log}");
    }
}
