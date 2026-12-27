# x86-64 vectorization: `PLIRON_SLP_ACC_PARTIAL`, `PLIRON_SLP_ACC_SEL_CMP64`, and 2-op `sshr.i64x2(..., 63)`

Date: 2026-12-26
Base: `b92f40b2` (rebased onto `e1ce655e`)
Follows: [`2026-12-26-x64-vec-gap-taxonomy.md`](2026-12-26-x64-vec-gap-taxonomy.md)

## Summary

| Item | Change | x86-64 exact result (`callgrind`) | AArch64 result (`popular-10`) | Status |
|---|---|---|---|---|
| (1) `png::filter::unfilter` Paeth bytes (`i16x8`) | `PLIRON_SLP_ACC_PARTIAL` (`slp.rs::run_acc_partial_loop`) | `unfilter` x2: `57,996,734 -> 51,600,278` (**`-6.40M`, `-11.0%`**); `popular-image` `x2-x1`: `429.63M -> 426.79M` (**`-2.83M/iter`**) | 10/10 exact checksums, geomean `0.9975x` (`on/off`), `image` `227.01M -> 225.60M` | **Landed & flipped default-on** |
| (2) `arrow_arith::aggregate::min/max` (`f64` nullable `total_cmp`) | `PLIRON_SLP_ACC_SEL_CMP64` (`slp.rs::acc_plan`) + 2-op `lower_i64x2_sshr_imm(..., 63)` (`isa/x64/lower.isle`) | `popular-arrow` `x2-x1`: `202.23M -> 196.38M` (**`-5.85M/iter`, `-2.89%`**; **`1.0334x -> 1.0035x` LLVM**) | No-op (`cmp64` already `true` on AArch64; ISLE rule is x86-64 only) | **Landed & flipped default-on** |
| (3) `arrow_string::length` (`windows(2)` + `TrustedLen`) | None (deferred architectural `loopvec` dual-exit + sliding-window item) | — | — | Deferred |

## 1. `PLIRON_SLP_ACC_PARTIAL` (`paeth` `i16x8` partial-width loop-carried SLP)

Implemented as a self-contained single-block natural-loop matcher/emitter
`run_acc_partial_loop` in `pliron-clif-opt/src/slp.rs` (called from `run_acc`,
so it fires at `s_slp2` right after `mergechain` merges the unrolled channels
into one block).

- Handles 2-bpp (`n = 2`), 3-bpp (`n = 2`, packing bytes `1..3` and leaving
  byte `0` scalar at offset `+0` to match LLVM), 4-bpp (`n = 4`), 6-bpp
  (`4 + 2`), and 8-bpp (`n = 8`).
- Matches coupled `(a_p, c_p)` `i16` header params, optional strength-reduced
  `s_p = imul(c_p, 3)` shadow params (verified on entry and latch, dropped when
  packing), `uload8.i32 -> ireduce.i16` / `uextend.i16(load.i8)` leaves, and
  `ireduce.i8 -> iadd(curr, .) -> store.i8 -> uextend.i16` wraps.
- Proves entry values fit in `0..=255` via `const_int(..., 4)` (handles
  `ireduce.i16(ushr(0, 16))` in `block333`) before emitting `unarrow`
  (`packuswb`) + `paddb` + `uwiden_low` (`punpcklbw`).
- Uses `na_entry_base` to prove distinct `noalias` entry-block pointer
  parameters indexed by pure integer IV offsets disjoint so `prev` is reused
  across the loop with zero reload (`movdqa %xmm2, %xmm0; movdqa %xmm1, %xmm5`);
  without `noalias`, safely emits a merged reload after the stores.
- Fired on `png::filter::unfilter` `block374` (2), `block400` (2), `block430`
  (4), and `block464` (4 + 2); **zero** unintended firings across the other 8
  `x64pop` crates (`blake3`, `csv`, `httparse`, `rayon`, `ripgrep`, `sha2`,
  `tokio`, `zstd`).
- Generated `block400` loop (`7eb5d..7ec45`) is 53 instructions total (matching
  LLVM's 53 instructions), with zero spills and zero `prev[1..2]` reloads.
- Interleaved x86-64 wall time (`popular-image`, `ITERS=4`, 5 rounds):
  `llvm` min `142.1 ms` / med `143.1 ms`, `off` min `165.5 ms` / med `166.8 ms`,
  `on` min `165.9 ms` / med `167.5 ms` (wall time is latency-bound by the
  loop-carried critical path while retired instructions drop `-6.40M` x2).
- Bidirectional test: `pliron-clif-opt/tests/slp_acc_partial.rs` (5/5 pass with
  `=1`, 3/3 positive fail with `=0`; covers `noalias` reuse, aliased reload,
  4-bpp `load.i32`, out-of-`u8`-range init rejection, and cross-channel
  dependency rejection, differential-checked with `diffcheck::check`).

## 2. `PLIRON_SLP_ACC_SEL_CMP64` + 2-op `lower_i64x2_sshr_imm(..., 63)`

Testing `PLIRON_SLP_ACC_SEL_CMP64=1` alone on baseline SSE2 x86-64 initially
**regressed** `popular-arrow` (`202.23M -> 205.01M`, `+2.78M/iter`, `+1.38%`),
even though Cranelift's `x64_pcmpgt $I64X2` (`vendor/cranelift-codegen/src/isa/x64/inst.isle:4236`)
already implements the SSE2 sequence.

Disassembly of `aggregate_nullable_lanes<f64, MaxAccumulator, 2>` (`3de940`)
pinpointed the culprit: `lower_i64x2_sshr_imm` for `imm == 63` fell through to
the general `imm > 32` weave (`movdqa; psrad; pshufd; movdqa; psrad; pshufd;
punpckldq` — 7 ops, twice per iteration).

Adding a 3-line `(rule 1 (lower_i64x2_sshr_imm vec 63) ...)` emitting
`psrad $31; pshufd $0xf5` (2 baseline SSE2 ops) flipped the result decisively:

| Side | `x1` | `x2` | `x2 - x1` | vs `c64=0` | vs LLVM |
|---|---:|---:|---:|---:|---:|
| `c64=0` (scalar) | `549,242,301` | `751,468,248` | `202,225,947` | — | `1.0334x` |
| `c64=1` (7-op `sshr 63`) | `552,025,752` | `757,035,469` | `205,009,717` | `+2,783,770` (`+1.38%`) | `1.0476x` |
| `c64=1s` (2-op `sshr 63`) | `543,391,465` | `739,766,800` | `196,375,335` | **`-5,850,612` (`-2.89%`)** | **`1.0035x`** |
| `llvm` | `537,086,614` | `732,778,102` | `195,691,488` | — | `1.0000x` |

- Interleaved x86-64 wall time (`popular-arrow`, `ITERS=4`, 5 rounds, exact
  checksum `3154492887798086052`): `llvm` min `183.0 ms` / med `185.4 ms`,
  `c64=0` min `187.6 ms` / med `189.8 ms`, `c64=1s` min `185.1 ms` / med
  `189.8 ms`.
- Remaining `+0.68M/iter` gap on `popular-arrow` is mostly the un-hoisted
  `movdqu` sign-bit mask load inside the `Max`/`Min` loop (`3de90c`) plus
  `lea 0x1f0(%r8), %rbp`.
- Bidirectional test: `pliron-clif-opt/tests/slp_acc_sel_cmp64.rs` (passes with
  `=1` under `x64=true, cmp64=false` + `diffcheck::check`, fails with `=0`).

## 3. AArch64 parity (`bench/popular/run.py --rounds 2`, all 10 crates)

`PLIRON_SLP_ACC_PARTIAL=0` (`off`) vs `=1` (`on`), all checksums exact:

| Crate | LLVM M | `off` M | `on` M | `on/off` | `on/llvm` |
|---|---:|---:|---:|---:|---:|
| `ripgrep` | 579.93 | 554.62 | 553.98 | 0.9989 | 0.9553 |
| `rayon` | 68.75 | 62.71 | 62.51 | 0.9969 | 0.9093 |
| `sha2` | 6.04 | 6.11 | 6.10 | 0.9975 | 1.0091 |
| `httparse` | 101.75 | 102.03 | 102.07 | 1.0004 | 1.0032 |
| `csv` | 485.08 | 493.12 | 491.24 | 0.9962 | 1.0127 |
| `blake3` | 89.97 | 90.53 | 90.70 | 1.0018 | 1.0081 |
| `zstd` | 286.66 | 262.82 | 261.68 | 0.9957 | 0.9129 |
| `image` | 240.97 | 227.01 | 225.60 | 0.9938 | 0.9362 |
| `arrow` | 135.65 | 140.16 | 139.28 | 0.9937 | 1.0268 |
| `tokio` | 289.30 | 303.86 | 303.95 | 1.0003 | 1.0506 |
| **geomean** | | | | **0.9975** | **0.9813** |

## 4. Deferred

- `arrow_string::length` (`+2.39M` x2, `5.86x` LLVM): `windows(2)` +
  `TrustedLen` dual-exit sliding-window `i32x4` `psubd` remains a dedicated
  `loopvec` architectural item.

## 5. x86-64 residue check at `f23832f8` (`big-vps`, exact callgrind `2x - 1x`)

Apples-to-apples against the saved board LLVM refs (`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, 3/3 checksums exact):

| Crate | `f23832f8` (`dbg=lt`) | `f23832f8` (`dbg=none`) | Board LLVM | Ratio (`dbg=lt`) | Delta (`dbg=lt`) | Prior `PARITY.md` |
|---|---:|---:|---:|---:|---:|---|
| `image` | `392,968,093` | `426,793,928` (`1.2298x`) | `347,036,288` | **`1.1324x`** | `+45,931,805` | `1.1409x` (`395,923,720`) |
| `arrow` | `196,375,349` | `196,375,349` (`1.0035x`) | `195,691,488` | **`1.0035x`** | `+683,861` | `1.0322x` |
| `tokio` | `268,257,741` | `267,090,608` (`1.0611x`) | `251,717,455` | **`1.0657x`** | `+16,540,286` | `1.0655x` (`268,205,063`) |

- **`arrow` (`1.0035x`)**: closed; only `+684k` remains (`arrow_string::length` deferred architectural item + un-hoisted `movdqu` mask load in `Max`/`Min`).
- **`tokio` (`1.0657x`)**: closed; diffuse `poll` control-flow / register-pressure boundary.
- **`image` (`1.1324x`)**: `-2.96M` better than `395.92M` under `dbg=lt`; remaining gap is structural (`horizontal_sample`, `resize`, `fdeflate`, `CicpRgb`).
- **Notable finding (`debug=none` vs `line-tables-only` on `image`)**: plain `cargo build --release` (`debug=none`) executes **`+33,825,835` (`+8.61%`)** more instructions on x86-64 `popular-image` than `debug=line-tables-only` (`426.79M` vs `392.97M`; `x1` `446.75M` vs `412.93M`, verified with `PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`), with jumps in `CicpRgb::cast_pixels_by_layout` (`8.74M -> 20.94M`), `fdeflate::compress::write_data` (`13.63M -> 21.32M`), `popular_image::picture` (`15.67M -> 20.89M`), `read_compressed` (`24.12M -> 27.42M`), and `unfilter` (`23.15M -> 25.75M`). Likely caused by `st.dbg` gates in `pliron-ir-opt/src/cleanup.rs:119` (`clean_fn`), `pliron-ir-opt/src/inline.rs:964` (`movable`), or `pliron-ir-opt/src/irunroll.rs:1644`. (`arrow` is identical under both; `tokio` is `-1.17M` better under `debug=none`.)
