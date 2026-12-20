# 2026-12-20: `PLIRON_SLP_PAIR_INV` — pack repeated invariant 8-byte store pairs

Follow-up to [`2026-12-20-slotprov-addrdist-inv.md`](2026-12-20-slotprov-addrdist-inv.md)
targeting `SpecFromElem::from_elem` for `Complex<f64>` (`+28.9M` insns in `fft_f64`).

## Root cause

In `appbench-ext`, `SpecFromElem::from_elem` for `Complex<f64>` is called out-of-line
(`n=558, calls=15, warm=9/522, cost=858, t=340, lean=152`) and its 8× unrolled loop
emits 16 scalar `movsd` stores (`store.f64 v0, p; store.f64 v1, p+8` × 8) where
`v0` and `v1` are loop-invariant parameters. `slp::plan_store` rejected single-row
`Pack::Store2` trees whose data leaf is a `Pack::Gather`.

## Change

- `pliron-clif-opt/src/slp.rs`: added `pair_inv_stores` (gated on
  `PLIRON_SLP_PAIR_INV=1`, default-off in `cde54ec4`), invoked from `slp::run_inner`.
  Groups adjacent `notrap` little-endian 8-byte (`f64`/`i64`) store pairs in the
  same block whose values are both defined outside the block and whose addresses
  resolve to `(base, off)` and `(base, off + 8)` with no intervening memory/control
  ops. Requires `pairs.len() >= 2` (and `>= 3` when `v_lo != v_hi` so the
  `splat + insertlane` setup strictly pays off even without LICM). Emits a single
  shared `splat` (+ `insertlane` when distinct) and unaligned 128-bit vector
  stores (`aligned = false`).
- Regression test: `pliron-clif-opt/tests/slp_pair_inv.rs` (2/2 pass both off
  and on).

## Measured results (`big-vps` x86-64, release dylib, `origin/main` `cc4d6646`)

First cut (`pairs.len() >= 2` unconditionally) regressed `petgraph_alloc` by
`+0.27M` (`+0.35%`) from packing 2-pair distinct-lane `i64` stores. Tightening to
`pairs.len() >= 3` when `v_lo != v_hi` (`cde54ec4`) eliminated that regression:

| Workload | `base` insns | `PLIRON_SLP_PAIR_INV=1` insns | delta |
|---|---:|---:|---:|
| `lz4_roundtrip` | 611,095,268 | **609,257,181** | **-1,838,087 (-0.30%)** |
| `fft_f64` | 299,553,785 | **291,227,592** | **-8,326,193 (-2.78%)** |
| `petgraph_alloc` | 76,992,336 | **76,984,833** | **-7,503** |
| `bigint_modpow` | 574,256,974 | 574,539,574 | +282,600 (+0.05%) |
| `chacha_arx` | 490,050,172 | **490,030,620** | -19,552 |

In `SpecFromElem::from_elem` (`Complexd`), `n=161 -> 155`, **`movsd=20 -> 4`**,
**`movupd/ups/dqu=6 -> 14`**.

3-round `bench/appbench-ext/run.py --rounds 3 --offline`:
`fft_f64` **`1.290x` ins**, `lz4_roundtrip` `1.214x`, `petgraph_alloc` `1.265x`,
`bigint_modpow` `1.241x`, `chacha_arx` `0.979x`, **`GEOMEAN (5) ins 1.192x`** (5/5 OK).

## Corpus verification

- `std` (`4,350` fns, `PLIRON_VERIFY=full`, `PLIRON_SLP_PAIR_INV=1`):
  `3,912 ok, 438 inconclusive, 0 panics` (`37.90s`).
