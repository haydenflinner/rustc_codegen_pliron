# 2026-12-20: `slotprov` loadfwd/DSE + `PLIRON_ADDRDIST_INV` on x86-64 `fft_f64`

Follow-up to [`2026-12-20-x64-fft-spd.md`](2026-12-20-x64-fft-spd.md) targeting the
remaining `fft_f64` gap on `big-vps` (`x86_64-unknown-linux-gnu`) starting from
`e115b2ec` (`PLIRON_ALIGN16_LOCAL`, `PLIRON_VRP_LATCH_RANGE`, and
`PLIRON_X64_FMADDSUB` default-on).

## Changes (all default-off, `=0` off switch)

1. **`loadfwd,dse`: `PLIRON_LOADFWD_SLOTPROV`, `PLIRON_DSE_SLOTPROV`, `PLIRON_VECSLOTFWD_DSE`**
   (`2972431c`)
   - Root cause in `MixedRadix8xnAvx::perform_column_butterflies`: the `f64x4`
     main loop (`block8 -> block78 -> block955`) wrote 8 `f64x4` values to
     `ss32` (`explicit_slot 256, align = 16`), wrote the first result to the
     caller's output buffer (`v2211 = iadd v2501, v1`), and reloaded 7 `f64x4`
     values from `ss32` (`v3012..v3042`) after `unroll3`. Because a separate
     `f64x2` tail loop (`block59`) accessed `ss32` via a pure-counter dynamic
     index (`v488 = iadd (ishl v2769, 4), v3088`), `loadfwd::isolated_escapes`
     marked `S(ss32)` escaped, causing both `loadfwd` (to kill all 8 `ss32`
     entries at `store v1218, v2211`) and `dse` (to keep all 8 `ss32` stores
     live) to bail.
   - `pliron-clif-opt/src/loadfwd.rs`: consult `slotprov::SlotProv` when
     `PLIRON_LOADFWD_SLOTPROV=1` and `_escapes` contains a `Root::S(_)`, keeping
     contained slots alive across stores/calls rooted in other objects.
     `slot_of(V(v488)) == Some(ss32)`, so dynamic writes inside `ss32` still
     kill `ss32`.
   - `pliron-clif-opt/src/dse.rs`: under `PLIRON_DSE_SLOTPROV=1`, keep contained
     slots in a local `iso` clone; decode dynamic-offset loads via
     `bounded_slot_reads` when a sole-predecessor `brif (icmp ult/ule idx, bound)`
     (`bound <= 16`) proves `idx < bound` and `1 << sh == load_width`, emitting
     exact element demands instead of poisoning `d.roots`.
     In `mx8_col`, `block18`'s 8 `f64x2` stores overwrite `[0, 128)`, fully
     covering `block59`'s `v2769 < 8` demand and killing all 8 `ss32` stores in
     `block8`.
   - `pliron-clif-opt/src/pipeline.rs`: under `PLIRON_VECSLOTFWD_DSE=1`, run
     `an.invalidate` + `s_dse3` after `s_vecslotfwd` when it fires.
   - Regression tests: `pliron-clif-opt/tests/slotprov_fwd_dse.rs` (3/3 pass
     both off and on, including tainted-index negative test and bounded
     dynamic-tail test).

2. **`clifpeep`: `PLIRON_ADDRDIST_INV`** (`9010908a`)
   - Root cause in `MixedRadix8xnAvx::transpose`, `perform_column_butterflies`,
     and `Butterfly512Avx64::row_butterflies`: loops computed
     `base + ((inv + (i << J)) << K)` (with `i * 2` emitted as `iadd i, i`) and
     re-shifted/re-added every invariant row offset on every iteration.
   - `clifpeep::addrdist_inv` hoists `base + (inv << K)` into a unique
     preheader (splitting a single non-loop `brif` edge on demand when candidates
     exist), distributes `iadd(a, a)` as `sh + 1`, and shares one `i << (J + K)`
     per block. Exact in modular 2's-complement arithmetic; uses
     `crate::target::ptr_type(target)`.
   - Regression tests: `pliron-clif-opt/tests/addrdist_inv.rs` (2/2 pass:
     dedicated `Jump` preheader and `brif` edge-split + `iadd(i, i)`).

## Measured results (`big-vps` x86-64, release dylib, exact checksum `363713`)

### `fft_f64` single-run `perf stat` progression

| Build | insns | vs base | vs LLVM | cycles | wall (ms) |
|---|---:|---:|---:|---:|---:|
| `llvm` | 225,768,765 | — | 1.000× | 173.8M | 45.95 |
| `base` (`e115b2ec`) | 337,447,859 | 0 | 1.495× | 225.3M | 66.85 |
| `PLIRON_LOADFWD_SLOTPROV=1` | 334,519,336 | -4.82M (`task-8138` base 339.34M) | 1.482× | 213.6M | 51.98 |
| `+ DSE_SLOTPROV + VECSLOTFWD_DSE` | 326,607,199 | -12.73M (`task-8138` base 339.34M) | 1.447× | 209.7M | 60.52 |
| `PLIRON_ADDRDIST_INV=1` alone | 318,235,768 | -19.06M (`task-8201` base 337.30M) | 1.405× | 145.1M | 35.82 |
| `slotprov + addrdist_inv` (`sp_ad1`, Jump-only) | 310,517,200 | -26.93M | 1.375× | 215.0M | 61.05 |
| `slotprov + addrdist_inv` (`sp_ad2`, + `brif` + `iadd(i,i)`) | **299,375,195** | **-38.07M (-11.28%)** | **1.326×** | **202.5M** | **52.14** |

Adding `PLIRON_IVSR=1 PLIRON_IVSR_INV=1 PLIRON_IVSR_POW2=16` on top of `sp_ad1`
regressed by `+1.24M` insns (`308.61M -> 309.85M` in `task-8201`): `addrdist_inv`
subsumes it without adding extra loop-carried pointer IVs.

### Static disassembly deltas (`objdump`, `base` → `sp_ad2`)

| Function | insns | `shl` | `lea` | `rsp` | `vmovups`/`vmovupd` |
|---|---:|---:|---:|---:|---:|
| `MixedRadix8xnAvx::transpose` | 146 → **130** | 20 → **18** | 16 → **10** | 7 → **0** | 32 → 32 |
| `MixedRadix8xnAvx::perform_column_butterflies` | 404 → **380** | 24 → **22** | 25 → **20** | 43 → **33** | 77 → **65** |
| `Butterfly512Avx64::row_butterflies` | 565 → **513** | 3 → 3 | 8 → 8 | 105 → **86** | 137 → **115** |
| `Butterfly512Avx64::column_butterflies_and_transpose` | 165 → 165 | 4 → 4 | 3 → 3 | 19 → 19 | 36 → 36 |

All 7 `ss32` `vmovups` reloads and all 8 `ss32` `vmovups` stores in `mx8_col`
were eliminated.

### Full `bench/appbench-ext/run.py --rounds 3 --offline` (`sp_ad2`)

| Workload | L (ms) | P (ms) | wall | ins | cyc | chk |
|---|---:|---:|---:|---:|---:|---|
| `lz4_roundtrip` | 80.69 | 90.38 | 1.120× | 1.214× | 1.101× | OK |
| `fft_f64` | 52.44 | 54.59 | **1.041×** | **1.327×** | **1.126×** | OK |
| `petgraph_alloc` | 18.19 | 15.43 | 0.848× | **1.253×** | 1.069× | OK |
| `bigint_modpow` | 65.52 | 71.75 | 1.095× | 1.241× | 1.211× | OK |
| `chacha_arx` | 66.78 | 60.48 | 0.906× | 0.979× | 0.949× | OK |
| **GEOMEAN (5)** | — | — | **0.996×** | **1.197×** | **1.088×** | 5/5 OK |

Baseline `e115b2ec` was `GEOMEAN (5): wall 1.038×, ins 1.229×, cyc 1.061×`
(`fft_f64` `1.495×` ins, `petgraph_alloc` `1.270×` ins).

## Corpus verification

- `std` (`4,350` fns, `PLIRON_VERIFY=full`):
  - `slotprov` ON: `3,912 ok, 438 inconclusive, 0 panics` (`15.95s`).
  - `PLIRON_ADDRDIST_INV=1` (`sp_ad2`): `3,912 ok, 438 inconclusive, 0 panics` (`35.78s`).
  - All 4 knobs ON together (`sp_ad2`): `3,912 ok, 438 inconclusive, 0 panics` (`36.38s`).
