// PLIRON_CINC: `x + (a cc b) as usize` is `cmp a, b; cinc x, cc` on
// aarch64, also for a loop counter the back edge passes and the loop's
// exit returns (the counter's two uses once kept the rule from firing:
// core's `partition_lomuto_branchless_cyclic`). Every predicate, signed
// and unsigned, i32 and i64, checked against a branchy model; the
// partition kernel is checked by sorting.
use std::hint::black_box;

macro_rules! counters {
    ($($name:ident: $t:ty, $op:tt;)*) => {$(
        #[inline(never)]
        fn $name(v: &[$t], piv: $t) -> usize {
            let mut c = 0usize;
            for &e in v { c += (e $op piv) as usize; }
            c
        }
    )*};
}
counters! {
    lt64: i64, <; le64: i64, <=; gt64: i64, >; ge64: i64, >=; eq64: i64, ==; ne64: i64, !=;
    ltu64: u64, <; geu64: u64, >=; lt32: i32, <; ge32: i32, >=; ltu32: u32, <; gtu32: u32, >;
}

#[inline(never)]
fn partition(v: &mut [(u32, i64)], piv: i64) -> usize {
    let mut c = 0usize;
    for i in 0..v.len() {
        let lt = v[i].1 < piv;
        v.swap(i, c);
        c += lt as usize;
    }
    c
}

fn model<T: Copy>(v: &[T], f: impl Fn(T) -> bool) -> usize {
    let mut c = 0;
    for &e in v { if f(e) { c += 1 } }
    c
}

fn main() {
    let mut x = 0x2545f4914f6cdd1du64;
    let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
    let mut bad = 0u32;
    let mut sum = 0u64;
    for round in 0..64 {
        let n = (rnd() % 300) as usize;
        let spread = [3u64, 100, u64::MAX][round % 3];
        let a: Vec<i64> = (0..n).map(|_| ((rnd() % spread.max(1)) as i64).wrapping_sub((spread / 2) as i64)).collect();
        let p = if n > 0 { a[(rnd() as usize) % n] } else { 0 };
        let a = black_box(a);
        let u: Vec<u64> = a.iter().map(|&e| e as u64).collect();
        let a32: Vec<i32> = a.iter().map(|&e| e as i32).collect();
        let u32v: Vec<u32> = a.iter().map(|&e| e as u32).collect();
        let r = [
            (lt64(&a, p), model(&a, |e| e < p)),
            (le64(&a, p), model(&a, |e| e <= p)),
            (gt64(&a, p), model(&a, |e| e > p)),
            (ge64(&a, p), model(&a, |e| e >= p)),
            (eq64(&a, p), model(&a, |e| e == p)),
            (ne64(&a, p), model(&a, |e| e != p)),
            (ltu64(&u, p as u64), model(&u, |e| e < p as u64)),
            (geu64(&u, p as u64), model(&u, |e| e >= p as u64)),
            (lt32(&a32, p as i32), model(&a32, |e| e < p as i32)),
            (ge32(&a32, p as i32), model(&a32, |e| e >= p as i32)),
            (ltu32(&u32v, p as u32), model(&u32v, |e| e < p as u32)),
            (gtu32(&u32v, p as u32), model(&u32v, |e| e > p as u32)),
        ];
        for (got, want) in r {
            if got != want { bad += 1; }
            sum = sum.wrapping_mul(31).wrapping_add(got as u64);
        }
        let mut t: Vec<(u32, i64)> = a.iter().enumerate().map(|(i, &e)| (i as u32, e)).collect();
        let k = partition(&mut t, p);
        if k != model(&a, |e| e < p) || t[..k].iter().any(|e| e.1 >= p) || t[k..].iter().any(|e| e.1 < p) {
            bad += 1;
        }
        t.sort_unstable_by(|x, y| x.1.cmp(&y.1));
        if t.windows(2).any(|w| w[0].1 > w[1].1) { bad += 1; }
        sum = sum.wrapping_mul(31).wrapping_add(k as u64);
    }
    println!("checksum {sum:016x}");
    println!("mismatches {bad}");
}
