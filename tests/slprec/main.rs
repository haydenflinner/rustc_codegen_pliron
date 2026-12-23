// png 0.18's Paeth unfilter, one copy per pixel width, written as png
// writes it. The predictor reads the pixel just written, so only the bytes
// of one pixel can share a vector (`slprec`); the output is printed as a
// checksum per width and row length.

#[inline(always)]
fn filter_paeth(a: u8, b: u8, c: u8) -> u8 {
    let pa = (i16::from(b) - i16::from(c)).abs();
    let pb = (i16::from(a) - i16::from(c)).abs();
    let pc = ((i16::from(a) - i16::from(c)) + (i16::from(b) - i16::from(c))).abs();
    let mut out = a;
    let mut min = pa;
    if pb < min {
        min = pb;
        out = b;
    }
    if pc < min {
        out = c;
    }
    out
}

macro_rules! unfilter {
    ($name:ident, $bpp:literal, [$($c:ident),*], [$($p:ident),*], [$($i:literal),*]) => {
        #[inline(never)]
        fn $name(previous: &[u8], current: &mut [u8]) {
            let mut a_bpp = [0u8; $bpp];
            let mut c_bpp = [0u8; $bpp];
            let mut previous = &previous[..previous.len() / $bpp * $bpp];
            let current_len = current.len();
            let mut current = &mut current[..current_len / $bpp * $bpp];
            while let ([$($c,)* c_rest @ ..], [$($p,)* p_rest @ ..]) = (current, previous) {
                current = c_rest;
                previous = p_rest;
                $(*$c = $c.wrapping_add(filter_paeth(a_bpp[$i], *$p, c_bpp[$i]));)*
                a_bpp = [$(*$c),*];
                c_bpp = [$(*$p),*];
            }
        }
    };
}

unfilter!(unfilter3, 3, [c0, c1, c2], [p0, p1, p2], [0, 1, 2]);
unfilter!(unfilter4, 4, [c0, c1, c2, c3], [p0, p1, p2, p3], [0, 1, 2, 3]);
unfilter!(unfilter6, 6, [c0, c1, c2, c3, c4, c5], [p0, p1, p2, p3, p4, p5], [0, 1, 2, 3, 4, 5]);
unfilter!(unfilter8, 8, [c0, c1, c2, c3, c4, c5, c6, c7], [p0, p1, p2, p3, p4, p5, p6, p7], [0, 1, 2, 3, 4, 5, 6, 7]);

fn fill(v: &mut [u8], seed: &mut u64) {
    for x in v {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *x = (*seed >> 56) as u8;
    }
}

fn run(bpp: usize, f: fn(&[u8], &mut [u8]), seed: &mut u64) {
    for &px in &[0usize, 1, 2, 5, 16, 33] {
        let n = px * bpp + (*seed as usize % bpp);
        let mut prev = vec![0u8; n];
        let mut cur = vec![0u8; n];
        let mut h: u64 = 0xcbf29ce484222325;
        for _ in 0..8 {
            fill(&mut prev, seed);
            fill(&mut cur, seed);
            f(std::hint::black_box(&prev), std::hint::black_box(&mut cur));
            for &b in &cur {
                h = (h ^ b as u64).wrapping_mul(0x100000001b3);
            }
        }
        println!("bpp {bpp} n {n} {h:016x}");
    }
}

fn main() {
    let mut seed = 7u64;
    run(3, unfilter3, &mut seed);
    run(4, unfilter4, &mut seed);
    run(6, unfilter6, &mut seed);
    run(8, unfilter8, &mut seed);
}
