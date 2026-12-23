// core's `quicksort::partition` calls `partition_lomuto_branchless_cyclic`
// through a constant function pointer (`const { inst_partition::<T, F>() }`).
// Three instantiations in three modules land in different CGUs; with
// `PLIRON_REPART_FNPTR=1` the cut-edge copies see that call, lomuto is
// inlined into `quicksort` (no out-of-line symbol), and with
// `PLIRON_LICM_FROZEN_LOOP=1` the pivot key stays in a register.
use std::hint::black_box;
pub mod a { #[inline(never)] pub fn srt(v: &mut [(u32, i64)]) { v.sort_unstable_by(|a, b| a.1.cmp(&b.1)); } }
pub mod b { #[inline(never)] pub fn srt(v: &mut [(u32, i8)]) { v.sort_unstable_by(|a, b| a.1.cmp(&b.1)); } }
pub mod c { #[inline(never)] pub fn srt(v: &mut [(u32, u16)]) { v.sort_unstable_by(|a, b| b.1.cmp(&a.1)); } }
fn main() {
    let n = black_box(1usize << 14);
    let mut x = 0x9e3779b97f4a7c15u64;
    let mut v: Vec<(u32, i64)> = (0..n as u32).map(|i| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (i, (x >> 40) as i64 - (1 << 23)) }).collect();
    let mut w: Vec<(u32, i8)> = v.iter().map(|e| (e.0, e.1 as i8)).collect();
    let mut u: Vec<(u32, u16)> = v.iter().map(|e| (e.0, e.1 as u16)).collect();
    a::srt(&mut v);
    b::srt(&mut w);
    c::srt(&mut u);
    assert!(v.windows(2).all(|p| p[0].1 <= p[1].1));
    assert!(w.windows(2).all(|p| p[0].1 <= p[1].1));
    assert!(u.windows(2).all(|p| p[0].1 >= p[1].1));
    let h = |s: u64, e: u64| s.wrapping_mul(0x100000001b3).wrapping_add(e);
    let s = v.iter().fold(0, |s, e| h(s, e.0 as u64 ^ e.1 as u64));
    let t = w.iter().fold(s, |s, e| h(s, e.0 as u64 ^ e.1 as u64));
    let r = u.iter().fold(t, |s, e| h(s, e.0 as u64 ^ e.1 as u64));
    println!("{s:x} {t:x} {r:x}");
}
