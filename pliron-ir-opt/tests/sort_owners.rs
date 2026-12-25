//! `pliron::context::sort_owners_by_off` (the span-owner order of
//! `Context::compact_ir_pools`) agrees with the comparison sort it
//! replaced, below and above its radix threshold.
use pliron::context::sort_owners_by_off;

#[test]
fn sort_owners_by_off_matches_the_comparison_sort() {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for &(n, span) in &[(10usize, 100u32), (5000, 1 << 15), (9000, 1 << 24), (20000, u32::MAX)] {
        for _ in 0..4 {
            // Unique offsets (a well-formed pool), in arena order.
            let mut offs: Vec<u32> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            while offs.len() < n {
                let o = (next() as u32) % span.max(n as u32 + 1);
                if seen.insert(o) {
                    offs.push(o);
                }
            }
            let mut a: Vec<(u32, u32, usize)> =
                offs.iter().enumerate().map(|(i, &o)| (o, 1, i)).collect();
            let mut b = a.clone();
            a.sort_unstable_by_key(|&(off, _, _)| off);
            sort_owners_by_off(&mut b);
            assert_eq!(a, b);
        }
    }
}
