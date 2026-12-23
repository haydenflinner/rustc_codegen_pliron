// `catch_unwind` around closures that own values with drop glue and panic
// part way: the closure body (`do_call`) has landing pads of its own. With
// `PLIRON_INLINE_EHCATCH` it is inlined into the catch invoke; its pads must
// then catch too, or the unwinder's search phase passes this frame and the
// process aborts with "failed to initiate panic". Drops run in order, the
// panic is caught, and code after it runs. `#![no_main]`: std's
// `lang_start` wraps `main` in a `catch_unwind` of its own, and with that
// outer handler on the stack the search phase succeeds anyway and the
// cleanup-then-resume path still lands in the inner catch; without it, a
// clone whose pads do not catch aborts.
#![no_main]

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};

thread_local!(static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) });

struct Noisy(&'static str, u32);
impl Drop for Noisy {
    fn drop(&mut self) {
        LOG.with(|l| l.borrow_mut().push(format!("drop {} {}", self.0, self.1)));
    }
}

#[inline(never)]
fn maybe_panic(x: u32) -> u32 {
    if x % 3 == 2 {
        panic!("boom {x}");
    }
    x * 7
}

#[inline(never)]
fn guarded(x: u32) -> Result<u32, ()> {
    let owned = Noisy("owned", x);
    catch_unwind(AssertUnwindSafe(move || {
        let _a = Noisy("a", x);
        let v = vec![Noisy("v0", x), Noisy("v1", x)];
        let r = maybe_panic(x);
        let _b = Noisy("b", r);
        drop(v);
        let _keep = &owned;
        r + 1
    }))
    .map_err(|_| ())
}

#[inline(never)]
fn nested(x: u32) -> Result<Result<u32, ()>, ()> {
    catch_unwind(AssertUnwindSafe(|| {
        let _o = Noisy("outer", x);
        let inner = guarded(x + 1);
        let r = maybe_panic(x);
        if r % 2 == 1 {
            return Err(());
        }
        Ok::<u32, ()>(r + inner.unwrap_or(0))
    }))
    .map_err(|_| ())
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    std::panic::set_hook(Box::new(|_| {}));
    let mut total = 0u64;
    for x in 0..12 {
        match guarded(x) {
            Ok(v) => total += v as u64,
            Err(()) => total += 1000,
        }
        match nested(x) {
            Ok(Ok(v)) => total += v as u64,
            Ok(Err(())) => total += 7,
            Err(()) => total += 2000,
        }
        let log = LOG.with(|l| std::mem::take(&mut *l.borrow_mut()));
        println!("{x}: {}", log.join(", "));
    }
    println!("total {total}");
    0
}
