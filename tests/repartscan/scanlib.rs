// Scan combinator library playing winnow's role in the cross-CGU copy
// shape: generic scan helpers instantiated by the downstream crate purely
// over this crate's types, so the instantiations are not crate-owned in
// the user crate, rustc's partition keeps them out-of-line roots in one
// CGU, and every other caller CGU needs a copy to inline the scan.
#![crate_type = "lib"]

pub trait Stream {
    fn scan_offset(&mut self, lo: u8, hi: u8) -> usize;
}

pub struct Inner<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

impl<'a> Stream for Inner<'a> {
    #[inline]
    fn scan_offset(&mut self, lo: u8, hi: u8) -> usize {
        let rest = &self.buf[self.pos.min(self.buf.len())..];
        let n = rest
            .iter()
            .enumerate()
            .position(|(i, &c)| {
                !(lo..=hi).contains(&c)
                    && c != b'_'
                    && !(b'0'..=b'9').contains(&c)
                    && (i == 0 || !(0x80u8..=0xbf).contains(&c))
            })
            .unwrap_or(rest.len());
        let extra: usize = rest[..n.min(rest.len())]
            .iter()
            .filter(|&&c| (b'a'..=b'f').contains(&c))
            .count();
        let bump = rest[..n.min(rest.len())]
            .iter()
            .map(|&c| c.wrapping_sub(32) as usize)
            .filter(|&x| x < 3)
            .count();
        self.pos += n;
        n + extra.min(1) + bump.min(1)
    }
}

pub struct Nest<S> {
    pub inner: S,
    pub state: u32,
}

impl<S: Stream> Stream for Nest<S> {
    #[inline]
    fn scan_offset(&mut self, lo: u8, hi: u8) -> usize {
        let n = self.inner.scan_offset(lo, hi);
        self.state = self.state.wrapping_add(n as u32);
        n
    }
}

// The scan worker: loop-bearing, big enough that rustc's partition does not
// mark instantiations of it `inlined` — winnow's `take_till0/1` shape.
pub fn scan_tokens<S: Stream, const MIN: usize>(s: &mut S, lo: u8, hi: u8) -> usize {
    let mut total = 0usize;
    loop {
        let n = s.scan_offset(lo, hi);
        total += n;
        if n == 0 || n < MIN {
            break;
        }
        if total > 1 << 20 {
            break;
        }
    }
    total
}

pub fn scan_delimited<S: Stream, const MIN: usize>(s: &mut S, lo: u8, hi: u8) -> usize {
    let mut total = scan_tokens::<S, MIN>(s, lo, hi);
    total += scan_tokens::<S, 0>(s, lo.wrapping_add(1), hi);
    total += scan_tokens::<S, 2>(s, lo, hi.wrapping_sub(1));
    // Resync past one delimiter byte, like a parser recovering at a space.
    let extra = s.scan_offset(lo.wrapping_add(1), hi);
    if extra == 0 {
        total += 1;
    }
    total
}
