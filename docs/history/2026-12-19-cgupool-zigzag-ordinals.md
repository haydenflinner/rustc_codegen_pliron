# 2026-12-19: `cgupool` Zig-Zag Ordinal Alignment & Deadlock Fixes

Follow-up to [`2026-12-19-syn-cgu-retention-audit.md`](2026-12-19-syn-cgu-retention-audit.md), which showed that `rustc`'s zig-zag CGU submission order (`0, N-1, 1, N-2, ...`) silently bypassed both `PLIRON_CGU_INFLIGHT` and `PLIRON_CGU_ACAP` and parked nearly the entire crate's `pliron` `Context` slabs in `STORE.parked`.

## Changes (`src/cgupool.rs`, `test.sh`)

1. **`assign_zigzag_ordinals(names: Vec<String>) -> FxHashMap<String, u32>`**:
   Assigns deterministic 1-based ordinals in `rustc_codegen_ssa`'s actual zig-zag submission order (`0, N-1, 1, N-2, ...`) instead of sequential `collect_and_partition_mono_items` order (`0, 1, 2, ..., N-1`). Because it is a pure function of `collect_and_partition_mono_items`, publication order and output bytes remain 100% deterministic under all schedules (`pardet`, `cacheident`).
2. **Tightened `may_unblock` in `submit()`**:
   Changed `g.submitted.iter().any(|&o| o > ord)` to `g.submitted.iter().any(|&o| o > ord && !g.published.contains(&o))` (both before and after `help_once_main`) so already-published higher ordinals cannot permanently bypass `PLIRON_CGU_INFLIGHT`.
3. **Unconditional `submit()` deadlock fix**:
   Changed `if mthelp { ... }` to `if mthelp || g.has_runnable() { ... }` so `submit()` never sleeps in `cv_wait` while runnable pool work exists (fixes the `PLIRON_XFACTS=0 PLIRON_CGU_INFLIGHT=1 PLIRON_CGU_ACAP=1` deadlock). Unconditional correctness guard — no `=0` escape hatch.
4. **Unconditional `serial_publish_or_defer()` deadlock fix**:
   Added `release_parked(&mut g); CV.notify_all();` after `g.published.insert(ord)`. Previously, when a higher zig-zag ordinal (`cgu.09`, `ord=2`) finished `define` before `cgu.00` (`ord=1`) and parked in `g.parked`, `cgu.00` inserted `ord=1` into `g.submitted`/`g.published` without releasing `ord=2`, causing `opt cgu.09` in `run_until_or_defer` to see `has_unsubmitted_wait() == false` with an empty `ready` queue and sleep forever (`tests/xcguhome -Ccodegen-units=16 PLIRON_CGUPAR=0`).
5. **Regression tests**:
   - Unit test `cgupool::tests::assign_zigzag_ordinals_matches_rustc_order` (`N = 0, 1, 2, 3, 16`).
   - Extended `t_pardet` in `test.sh` to verify `PLIRON_CGUPAR=0 -Ccodegen-units=16` on `tests/xcguhome/main.rs` matches default parallel output byte-for-byte.

## Trace Verification (`syn`, `big-vps`, `rustc 1.103.0-nightly`)

Every cap now binds to the exact integer:

| Config | `max_inflight` | `max_started` | Submit `ord` sequence |
|---|---:|---:|---|
| Before `f8887824` `def(8/8)` | `14` | `14` | `16 1 2 15 3 14 4 13 5 12 6 11 7 10 8 9` |
| Before `f8887824` `-Zthreads=1` | `16` | `16` | `1 16 2 15 3 14 4 13 5 12 6 11 7 10 8 9` |
| Patched `def(8/8)` | **`8`** | **`8`** | `2 1 3 4 5 6 7 8 9 10 11 12 13 14 15 16` |
| Patched `-Zthreads=1(8/8)` | **`8`** | **`8`** | `1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16` |
| Patched `inf4(4/4)` | **`4`** | **`4`** | `2 1 3 4 5 6 7 8 9 10 11 12 13 14 15 16` |
| Patched `inf2(2/2)` | **`2`** | **`2`** | `2 1 3 4 5 6 7 8 9 10 11 12 13 14 15 16` |
| Patched `inf1(1/1)` | **`1`** | **`1`** | `1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16` |

## `big-vps` x86-64 Linux Measurements

### `syn` with audit feature set (`+visit, fold, extra-traits`, apples-to-apples vs `2026-12-19-syn-cgu-retention-audit.md`)

Median of 3 runs (`os.wait4` `ru_maxrss`). Baseline `f8887824` numbers are from the audit doc.

| Config | `f8887824` RSS (MiB) | Patched RSS (MiB) | Delta | `f8887824` Wall (ms) | Patched Wall (ms) |
|---|---:|---:|---:|---:|---:|
| `stock-llvm` | `522.03` | `513.15` | — | `6456` | `6570` |
| `def(8/8)` | `1032.24` | **`839.77`** *(interleaved: `863.23`)* | **`−192.47` (`−18.6%`)** | `8270` | `8374` *(interleaved med; clean r2 `7617`)* |
| `inf0(0/0)` | `1064.91` | **`869.88`** *(interleaved: `882.05`)* | **`−195.03` (`−18.3%`)** | `8447` | `8362` *(interleaved: `7558`)* |
| `inf4(4/4)` | `1071.89` | **`780.22`** | **`−291.67` (`−27.2%`)** | `8215` | `9364` |
| `inf2(2/2)` | `1052.52` | **`663.24`** | **`−389.28` (`−37.0%`)** | `7836` | `11477` |
| `inf1(1/1)` | `661.23` | **`573.00`** | **`−88.23` (`−13.3%`)** | `14084` | `14505` |
| `cgupar0` | `822.63` | **`553.15`** | **`−269.48` (`−32.8%`)** | `16801` | `14347` |

*(During the non-interleaved run, `big-vps` briefly hit load 5.1, inflating `def(8/8)` to `12.3 s`. Follow-up interleaved 3-round check at load ~3.0 measured medians `def(8/8)` `863.23 MiB / 8373.7 ms`, `mthelp1(8/8)` `825.77 MiB / 7812.9 ms`, `inf0(0/0)` `882.05 MiB / 7557.8 ms` — clean r2 was `7617 / 7613 / 7558 ms`.)*

### `syn` and `regex-syntax` with `harness/ctime.py` feature set (`big-vps`, median of 3)

| Config | `syn` RSS (MiB) | `syn` Wall (ms) | `regex-syntax` RSS (MiB) | `regex-syntax` Wall (ms) |
|---|---:|---:|---:|---:|
| `stock-llvm` | `431.64` | `5649.1` | `268.46` | `2317.1` |
| `inf0(0/0)` | `798.50` | `7414.9` | `520.33` | `2723.6` |
| **`pliron-def(8/8)`** | **`770.34`** | **`7721.5`** | **`505.27`** | `3988.0` *(quiet check: `2892.6`)* |
| `inf6(6/6)` | `749.42` | `7722.8` | `449.81` | `3880.5` |
| `inf4(4/4)` | `631.07` | `8116.6` | `428.13` | `3208.3` |
| `inf3(3/3)` | `608.95` | `8020.2` | `398.27` | `3339.1` |
| `inf2(2/2)` | `549.42` | `9491.2` | `377.58` | `3451.5` |
| `inf1(1/1)` | `486.58` | `13668.0` | `370.83` | `5084.9` |
| `cgupar0` | `508.78` | `12952.0` | `349.08` | `4690.6` |
| `Zthreads=1(8/8)` | `733.73` | `7659.5` | `474.56` | `2841.0` |
| `Zthreads=1(4/4)` | `624.75` | `9254.1` | `403.71` | `3097.9` |
| `Zthreads=1(2/2)` | `512.19` | `9711.1` | `350.51` | `3590.7` |
| `xf0(8/8)` | `814.97` | `10594.3` | `494.04` | `2607.5` |
| `xf0(4/4)` | `653.26` | `7623.7` | `425.00` | `2724.6` |
| `xf0(2/2)` | `553.45` | `9011.6` | `377.74` | `3286.2` |
| `xf0(1/1)` | `489.76` (`rc=0`) | `16455.2` | `364.60` (`rc=0`) | `4984.1` |
| `sc1-warm(8/8)` | `741.18` | `7397.2` | `488.16` | `1836.9` |
| `sc1-warm(4/4)` | `636.12` | `8305.1` | `412.80` | `2050.2` |
| `sc1-warm(2/2)` | `546.10` | `11149.2` | `372.55` | `2523.7` |

Both `PLIRON_XFACTS=0 PLIRON_CGU_INFLIGHT=1 PLIRON_CGU_ACAP=1` and adding `PLIRON_MTHELP=0` finished with `rc=0` on `syn`.

## macOS (`aarch64-apple-darwin`) Cap Sweep (`ctime.py` features, median of 3)

| Config | `syn` RSS (MiB) | `syn` Wall (ms) | `regex-syntax` RSS (MiB) | `regex-syntax` Wall (ms) |
|---|---:|---:|---:|---:|
| `stock-llvm` | `617.09` | `2055.6` | `299.81` | `928.8` |
| `inf0(0/0)` | `791.95` | `2509.2` | `452.94` | `847.2` |
| **`def(8/8)`** | **`610.20`** | **`2417.6`** | **`385.55`** | **`939.4`** |
| `inf6(6/6)` | `624.62` | `2567.7` | `359.53` | `1072.4` |
| `inf4(4/4)` | `557.61` | `3033.1` | `338.00` | `1229.3` |
| `inf2(2/2)` | `485.92` | `3885.6` | `318.84` | `1799.0` |
| `inf1(1/1)` | `455.00` | `6205.6` | `307.70` | `2725.1` |

## Default Decision: Keep `PLIRON_CGU_INFLIGHT=8` / `PLIRON_CGU_ACAP=8`

`8/8` remains the right default on both platforms: on macOS it brings `syn` **below stock LLVM RSS** (`610.20` vs `617.09 MiB`, `−181.75 MiB` vs `0/0`) and runs faster than `0/0` (`2417.6` vs `2509.2 ms`), whereas `6/6` and `4/4` add `+6–31%` wall. On `big-vps`, `8/8` already cuts `syn` by `192 MiB` (`−18.6%`) vs `f8887824`; memory-constrained hosts can opt into `PLIRON_CGU_INFLIGHT=4 PLIRON_CGU_ACAP=4` (`−292 MiB` vs `f8887824` at `+5–12%` wall). `PLIRON_MTHELP=1` is a promising follow-up (`825.77 MiB / 7812.9 ms` vs `863.23 MiB / 8373.7 ms` in the interleaved check).

## Byte-Identity Verification

- `big-vps` `syn`: **16/16 `.rcgu.o` byte-identical** across `def(8/8)`, `inf4(4/4)`, `inf2(2/2)`, `inf1(1/1)`, and `cgupar0`.
- macOS: **68/68 ordering-varied builds byte-identical** across `tests/xcguhome/main.rs` and `tests/sroa/main.rs` at `-Ccodegen-units=4` and `-Ccodegen-units=16` (`def`, `inf1`, `inf2`, `inf4`, `inf8`, `inf0`, `cgupar0`, `cgupar0+inf1`, `mthelp0+inf1`, `mthelp0+inf2`; and `xfacts=0` across `def`, `inf1`, `mthelp0+inf1`, `inf2`, `inf4`, `inf0`, `cgupar0`).
- `t_pardet` and `t_cacheident` both passed.
