// Stanza `cgucache` (test.sh): the CGU tier (`PLIRON_CGUCACHE=1`) across
// an edit. `a::f` and its callers `b::g`, `c::g`, `d::g` are in different
// CGUs; the callers read `a::S` around a call of `a::f` and adopt
// `a::f`'s facts (pliron's own: `nowrite`, which rustc does not infer, so
// the callers' MIR does not change with `a::f`'s body). The script makes
// `a::f` write `S` (`EDIT_WRITE`): `a`'s CGU must miss key A, and a
// caller's must miss key B, because a replayed caller would still forward
// its first read of `S` past the call.
//
// A CGU adopts the facts of lower ordinals only, and rustc orders CGUs by
// size: `a::big` makes `a`'s CGU large, and three callers of different
// sizes make sure one comes after it.
pub mod a {
    pub static mut S: u64 = 5;
    // Plain code, no generics (their instances go to other CGUs).
    macro_rules! mix {
        ($name:ident, $k:expr) => {
            #[inline(never)]
            pub fn $name(v: &mut [u64]) -> u64 {
                let mut h = $k as u64;
                let mut i = 0;
                while i < v.len() {
                    v[i] = v[i].rotate_left((i as u32 + $k) % 63) ^ h;
                    h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(v[i]);
                    if h % 3 == 0 {
                        h ^= h >> 17;
                    } else if h % 5 == 1 {
                        h = h.wrapping_sub(i as u64 * $k);
                    } else {
                        h = h.rotate_right(5);
                    }
                    i += 1;
                }
                h
            }
        };
    }
    mix!(m1, 1);
    mix!(m2, 2);
    mix!(m3, 3);
    mix!(m4, 4);
    mix!(m5, 5);
    mix!(m6, 6);
    mix!(m7, 7);
    mix!(m8, 8);
    mix!(m9, 9);
    mix!(m10, 10);
    mix!(m11, 11);
    mix!(m12, 12);
    mix!(m13, 13);
    mix!(m14, 14);
    mix!(m15, 15);
    mix!(m16, 16);
    #[inline(never)]
    pub fn big(v: &mut [u64]) -> u64 {
        m1(v) ^ m2(v) ^ m3(v) ^ m4(v) ^ m5(v) ^ m6(v) ^ m7(v) ^ m8(v)
            ^ m9(v) ^ m10(v) ^ m11(v) ^ m12(v) ^ m13(v) ^ m14(v) ^ m15(v) ^ m16(v)
    }
    #[inline(never)]
    pub fn f(x: u32) -> u32 {
        // EDIT_WRITE
        let mut s = x;
        for i in 0..x % 7 {
            s = s.wrapping_mul(31).wrapping_add(i);
        }
        s
    }
}
macro_rules! caller {
    ($m:ident, $k:expr, $n:expr) => {
        pub mod $m {
            #[inline(never)]
            pub fn mid(v: &mut [u64]) -> u64 {
                let mut h = $k as u64;
                let mut i = 0;
                while i < v.len() {
                    let mut r = 0;
                    while r < $n {
                        h = h.rotate_left(7 + r) ^ v[i].wrapping_mul(0xff51_afd7_ed55_8ccd);
                        r += 1;
                    }
                    if h & 1 == 0 {
                        v[i] = h;
                    }
                    i += 1;
                }
                h
            }
            #[inline(never)]
            pub fn g(x: u32) -> u64 {
                let before = unsafe { crate::a::S };
                let r = crate::a::f(x) as u64;
                let after = unsafe { crate::a::S };
                before * 1000 + after * 10 + (r & 1)
            }
        }
    };
}
caller!(b, 1, 1);
caller!(c, 2, 3);
caller!(d, 3, 7);
fn main() {
    let x: u32 = std::env::args().count() as u32 + 6;
    let mut v: Vec<u64> = (0..x as u64 * 3).collect();
    println!("big {} mid {} {} {}", a::big(&mut v), b::mid(&mut v), c::mid(&mut v), d::mid(&mut v));
    println!("g {} {} {}", b::g(x), c::g(x), d::g(x));
}
