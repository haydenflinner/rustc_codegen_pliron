// r[verify front.intrinsic.blackbox]
// `black_box(&s)` scalarizes a fat `&str` into data pointer + len barriers.
// The data-pointer leaf is non-null by the input reference's type layout even
// when the string bytes were loaded out of a long-lived object (the bench
// harness shape). PLIRON_BBNN must seed that fact through the barrier; if it
// does not, Chars::next keeps the Option<&u8> niche null test after the
// ptr == end test. Runtime behavior is identical either way — test.sh checks
// the final CLIF shape.

use std::hint::black_box;

#[inline(never)]
fn setup() -> String {
    let mut s = String::new();
    while s.len() < 300 {
        s.push_str("abc xyz ");
    }
    s
}

#[inline(always)]
fn scan(s: &str) -> usize {
    let mut n = 0usize;
    for _ in 0..10 {
        for c in s.chars() {
            if c.is_alphabetic() {
                n += 1;
            }
        }
    }
    n
}

fn main() {
    let s = setup();
    let mut acc = 0usize;
    for _ in 0..1000 {
        acc = acc.wrapping_add(scan(black_box(&s)));
    }
    assert!(acc != 0);
    black_box(acc);
}
