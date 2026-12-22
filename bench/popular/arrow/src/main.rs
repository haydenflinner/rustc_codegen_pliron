//! arrow-rs columnar kernels over a fixed generated table (1M rows of i64,
//! f64 with nulls, i32 keys, 256k strings): arithmetic, aggregates, compare
//! and filter, cast, sort and take, string length and `LIKE`.
//! `popular-arrow ITERS` prints `chk <checksum> ns <ns>`.
use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, Float64Array, Int32Array, Int64Array, StringArray};
use arrow::compute::kernels::{aggregate, boolean, cast, cmp, length, numeric};
use arrow::compute::{filter, sort_to_indices, take, SortOptions};
use arrow::datatypes::{DataType, Float64Type, Int32Type, Int64Type};
use std::hint::black_box;
use std::time::Instant;

const N: usize = 1 << 20;

fn main() {
    let iters: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(4);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let a = Int64Array::from_iter_values((0..N).map(|_| (rnd() % 2_000_001) as i64 - 1_000_000));
    let b = Int64Array::from_iter_values((0..N).map(|_| (rnd() % 1000) as i64));
    let f = Float64Array::from_iter((0..N).map(|i| if i % 97 == 0 { None } else { Some((rnd() % 1_000_000) as f64 / 7.0) }));
    let k = Int32Array::from_iter_values((0..N).map(|_| (rnd() % 100) as i32));
    const CITIES: &[&str] = &["London", "Paris", "Boston", "Tokyo", "Lyon", "Oslo", "Kraków", "Toronto"];
    let s = StringArray::from_iter_values((0..N / 4).map(|i| format!("{}-{}", CITIES[rnd() as usize % CITIES.len()], i % 1000)));
    let t0 = Instant::now();
    let mut chk = 0u64;
    for it in 0..iters {
        let (a, b, f, k, s) = black_box((&a, &b, &f, &k, &s));
        // Arithmetic and aggregates.
        let sum_ab = numeric::add_wrapping(a, b).unwrap();
        let prod = numeric::mul_wrapping(&sum_ab, &Int64Array::new_scalar(3)).unwrap();
        let s1 = aggregate::sum(prod.as_primitive::<Int64Type>()).unwrap_or(0);
        let fmin = aggregate::min(f).unwrap_or(0.0);
        let fmax = aggregate::max(f).unwrap_or(0.0);
        let fsum = aggregate::sum(f).unwrap_or(0.0);
        // Predicate, filter, aggregate of the survivors.
        let gt = cmp::gt(a, &Int64Array::new_scalar(it as i64 * 1000)).unwrap();
        let small = cmp::lt(k, &Int32Array::new_scalar(30)).unwrap();
        let mask: BooleanArray = boolean::and(&gt, &small).unwrap();
        let kept = filter(f, &mask).unwrap();
        let ksum = aggregate::sum(kept.as_primitive::<Float64Type>()).unwrap_or(0.0);
        // Cast, then sort a slice and gather by the order.
        let fa: ArrayRef = cast::cast(&a.slice(0, N / 4), &DataType::Float64).unwrap();
        let order = sort_to_indices(&a.slice(0, N / 4), Some(SortOptions { descending: false, nulls_first: true }), None).unwrap();
        let sorted = take(&fa, &order, None).unwrap();
        let sorted = sorted.as_primitive::<Float64Type>();
        let mid = sorted.value(sorted.len() / 2);
        let keys = take(k, &order, None).unwrap();
        let ks = aggregate::sum(&keys.as_primitive::<Int32Type>().slice(0, 1000)).unwrap_or(0);
        // Strings: lengths and a contains-pattern.
        let lens = length::length(s).unwrap();
        let lsum = aggregate::sum(lens.as_primitive::<Int32Type>()).unwrap_or(0);
        let hits = arrow::compute::kernels::comparison::like(s, &StringArray::new_scalar("%on-1%")).unwrap();
        chk = chk
            .wrapping_mul(1_000_003)
            .wrapping_add(s1 as u64)
            .wrapping_add((fmin + fmax * 3.0 + fsum + ksum + mid).to_bits())
            .wrapping_add(ks as u64 ^ (lsum as u64) << 20)
            .wrapping_add(hits.true_count() as u64 * 31 + kept.len() as u64 + mask.true_count() as u64);
    }
    let ns = t0.elapsed().as_nanos();
    println!("chk {} ns {}", black_box(chk), ns);
}
