// PLIRON_MEMFAST_LEAF: runtime-size copies whose inline size tiers survive
// the pipeline become calls to the CGU's leaf copy helper. Every length
// 0..200 goes through each site, overlapping moves both ways included;
// the output is a hash pinned from stock rustc.
use std::hint::black_box;

#[inline(never)]
pub fn cp(d: &mut [u8], s: &[u8], n: usize) -> u64 {
    let x = d.len() as u64 * 3 + s.len() as u64;
    d[..n].copy_from_slice(&s[..n]);
    x + d[0] as u64
}

#[inline(never)]
pub fn mv_up(v: &mut [u8], n: usize) {
    v.copy_within(0..n, 5);
}

#[inline(never)]
pub fn mv_down(v: &mut [u8], n: usize) {
    v.copy_within(3..3 + n, 0);
}

#[inline(never)]
pub fn push(out: &mut Vec<u8>, s: &[u8]) -> usize {
    out.extend_from_slice(s);
    out.len()
}

#[inline(never)]
pub fn name(out: &mut String, s: &str) {
    out.push_str(s);
    out.push('/');
}

fn hash(h: &mut u64, b: &[u8]) {
    for &x in b {
        *h = (*h ^ x as u64).wrapping_mul(0x100000001b3);
    }
}

fn main() {
    let src: Vec<u8> = (0..256u32).map(|i| (i * 7 + 3) as u8).collect();
    let text: String = (0..256u32).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    let mut h = 0xcbf29ce484222325u64;
    let mut out = Vec::new();
    let mut s = String::new();
    for n in 0..200 {
        let n = black_box(n);
        let mut d = vec![0u8; 200];
        let x = cp(&mut d, &src, n);
        h = h.wrapping_add(x);
        hash(&mut h, &d);
        let mut v = src.clone();
        mv_up(&mut v, n.min(150));
        hash(&mut h, &v);
        let mut v = src.clone();
        mv_down(&mut v, n.min(150));
        hash(&mut h, &v);
        out.clear();
        push(&mut out, &src[..n]);
        h = h.wrapping_add(push(&mut out, &src[n / 2..n]) as u64);
        hash(&mut h, &out);
        s.clear();
        name(&mut s, &text[..n]);
        name(&mut s, &text[n / 3..n]);
        hash(&mut h, s.as_bytes());
    }
    println!("{h:016x}");
}
