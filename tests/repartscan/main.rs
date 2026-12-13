// Cross-CGU copy-closure shape: callers in several pinned slots share
// scan-combinator instantiations that live in one home CGU. The copy
// closure of a scan worker is almost entirely small `#[inline]` glue the
// partition marks `inlined`; before those stopped spending the closure
// budget the copies died on the budget and every caller CGU kept the scan
// out of line. See src/repart.rs `PLIRON_REPART_INLFREE`.
use scanlib::{Inner, Nest, Stream, scan_delimited};
use std::hint::black_box;

type S4<'a> = Nest<Nest<Nest<Nest<Inner<'a>>>>>;
type S2<'a> = Nest<Nest<Inner<'a>>>;

fn mk4(buf: &[u8]) -> S4<'_> {
    Nest {
        inner: Nest {
            inner: Nest {
                inner: Nest {
                    inner: Inner { buf, pos: 0 },
                    state: 0,
                },
                state: 1,
            },
            state: 2,
        },
        state: 3,
    }
}

fn mk2(buf: &[u8]) -> S2<'_> {
    Nest {
        inner: Nest {
            inner: Inner { buf, pos: 0 },
            state: 0,
        },
        state: 1,
    }
}

macro_rules! caller {
    ($m:ident, $mk:ident, $t:ty, $lo:expr, $hi:expr) => {
        pub mod $m {
            #[inline(never)]
            pub extern "C" fn go(buf: &[u8]) -> usize {
                let mut s = crate::$mk(buf);
                scanlib::scan_delimited::<_, 1>(&mut s, $lo, $hi)
            }
        }
    };
}

caller!(m0, mk4, S4<'_>, b'a', b'z');
caller!(m1, mk4, S4<'_>, b'A', b'Z');
caller!(m2, mk4, S4<'_>, b'0', b'9');
caller!(m3, mk2, S2<'_>, 0x80, 0xff);
caller!(m4, mk4, S4<'_>, b'c', b'x');
caller!(m5, mk2, S2<'_>, b'B', b'Y');
caller!(m6, mk4, S4<'_>, b'1', b'8');
caller!(m7, mk2, S2<'_>, 0x81, 0xfe);

fn main() {
    let mut input = Vec::new();
    for _ in 0..40 {
        input.extend_from_slice(b"abcz_AZ09\x99bla ");
    }
    input.extend_from_slice(b" ");
    let input = black_box(&input[..]);
    let total = m0::go(input)
        + m1::go(input)
        + m2::go(input)
        + m3::go(input)
        + m4::go(input)
        + m5::go(input)
        + m6::go(input)
        + m7::go(input);
    println!("{total}");
}
