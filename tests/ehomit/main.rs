//! Regression test for `PLIRON_OMIT_EH` (gating `.eh_frame`/`__eh_frame` on
//! `unwind || sess.must_emit_unwind_tables()`) and `PLIRON_A64_LEAF_NOFP`
//! (10-argument frameless leaf reading stack args SP-relative).

use std::hint::black_box;

struct Guard(&'static str);
impl Drop for Guard {
    fn drop(&mut self) {
        println!("drop:{}", self.0);
    }
}

#[inline(never)]
pub fn run_with_drop(f: fn()) {
    let _g = Guard("inner");
    f();
}

#[inline(never)]
pub extern "C" fn sum10_leaf(
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    a6: u64,
    a7: u64,
    a8: u64,
    a9: u64,
) -> u64 {
    a0.wrapping_add(a1)
        .wrapping_add(a2)
        .wrapping_add(a3)
        .wrapping_add(a4)
        .wrapping_add(a5)
        .wrapping_add(a6)
        .wrapping_add(a7)
        .wrapping_add(a8.wrapping_mul(3))
        .wrapping_add(a9.wrapping_mul(7))
}

#[cfg(panic = "unwind")]
fn trigger_panic() {
    panic!("boom");
}

fn main() {
    let s = black_box(sum10_leaf)(
        black_box(1),
        black_box(2),
        black_box(4),
        black_box(8),
        black_box(16),
        black_box(32),
        black_box(64),
        black_box(128),
        black_box(1000),
        black_box(10000),
    );
    println!("sum10={s}");
    #[cfg(panic = "unwind")]
    {
        let r = std::panic::catch_unwind(|| run_with_drop(trigger_panic));
        println!("caught={}", r.is_err());
    }
}
