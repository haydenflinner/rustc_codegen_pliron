# 2026-12-21 — `ctime-v3` SIZ Attribution & `PLIRON_INLINE_TWOPASS_FANIN`

Follow-up to [`2026-12-21-inline-cost-model-results.md`](2026-12-21-inline-cost-model-results.md).

## 1. Answering the `ctime-v3` `SIZ` Discrepancy (`1.184x` vs dolphin's `1.157x`)

Measured apples-to-apples on the **exact same `e5325bd2` release dylib** (`PLIRON_STEPCACHE=0`, `--runs 1`):

| Crate | LLVM B | `TP=0` B | `TP=4` B | Δ B | `TP=0 / L` | `TP=4 / L` |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 35,864 | 36,712 | `+848` | `1.2170` | `1.2458` |
| `kernels-wasm` | 27,483 | 30,156 | 30,156 | `+0` | `1.0973` | `1.0973` |
| `regex-syntax` | 218,052 | 259,544 | 262,040 | `+2,496` | `1.1903` | `1.2017` |
| `regex-wasm` | 207,567 | 239,665 | 239,665 | `+0` | `1.1546` | `1.1546` |
| `syn` | 1,013,504 | 753,792 | 748,456 | `-5,336` | `0.7437` | `0.7385` |
| `aho-corasick` | 120,824 | 158,236 | 159,288 | `+1,052` | `1.3096` | `1.3183` |
| `regex-automata` | 503,816 | 678,530 | 687,106 | `+8,576` | `1.3468` | `1.3638` |
| `gimli` | 60,348 | 52,376 | 52,376 | `+0` | `0.8679` | `0.8679` |
| `serde-derive` | 1,865,008 | 1,826,544 | 1,827,568 | `+1,024` | `0.9794` | `0.9799` |
| `serde-json` | 60,048 | 86,656 | 86,752 | `+96` | `1.4431` | `1.4447` |
| `miniz-oxide` | 37,756 | 48,848 | 45,820 | `-3,028` | `1.2938` | `1.2136` |
| **`num-bigint`** | **121,428** | **165,336** | **190,476** | **`+25,140`** | **`1.3616`** | **`1.5686`** |
| `unicode-norm` | 3,852 | 4,596 | 4,564 | `-32` | `1.1931` | `1.1848` |
| `futures-util` | 3,692 | 4,580 | 4,788 | `+208` | `1.2405` | `1.2969` |
| **TOTAL / geomean** | **4,272,846** | **4,344,723** | **4,375,767** | **`+31,044`** | **`1.1570`** | **`1.1704`** |

- **Half (`+1.40 pp`) was the base difference**: our earlier report's pre-rebase baseline (`1.1706x`) predated dolphin's `PLIRON_TAILMERGE_STORE=1` (`7058d177`) and `PLIRON_BCHECK_SKIP_REVSUB=1` (`b35849e5`), which lowered `TP=0` to **`1.1570x`**.
- **Half (`+1.34 pp`, `+31,044 B`) was `TWOPASS` itself** (`1.1570x -> 1.1704x`), while improving `CMP` (`1.1529x -> 1.1196x`).
- **81% of that `+31,044 B` was `num-bigint` alone (`+25,140 B`, `+15.2%`)**; the other 13 crates totaled only `+5,904 B`.
- Root cause via `PLIRON_REMARKS` on `num-bigint`: `reject (score)` collapsed from `2,929` (`TP=0`) to `838` (`TP=4`). `BigDigits::{normalize, from_slice, push, resize}` got inlined broadly, swelling `div_rem_digit` (`248 -> 1356`), `set_negative_bit` (`715 -> 2681`), and `bigint_from_slice` (`79 -> 1545`) past their own callers' thresholds and leaving oversized out-of-line copies.

## 2. Divergence Follow-Up Ablations (`864fb915`)

Knobs added default-off in `pliron-ir-opt/src/inline.rs` and `inline_cost.rs`:
- `PLIRON_INLINE_TWOPASS_FANIN=1` (**D5/D6**: keep `fanin` unit-consistent as `sn * n > orig_t * fanin` instead of mixing clean `lc.n` with raw `orig_t`).
- `PLIRON_INLINE_TWOPASS_NONORET=1` (**D3**: subtract `lc.noret_calls` from `lc.ncalls` in `twopass_score`).
- `PLIRON_INLINE_TWOPASS_RT_CAP=<k>` (**D5**: cap `#[inline]`-boosted `rt` for non-loop call-carrying callees at `twopass_t * k`).
- Existing knob `PLIRON_INLINE_TWOPASS=2` (tighter Pass-1 raw cap).

### `ctime-v3` 14 crates (`PLIRON_STEPCACHE=0`, `--runs 1`, vs `TP=0` on `e5325bd2`)

| Variant | Total B | vs `TP=0` | vs `TP=4` | `syn` | `rx` | `ra` | `mz` | `nb` | `SIZ` | `CMP` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `TP=0` | 4,344,723 | `+0` | `-31,044` | `+0` | `+0` | `+0` | `+0` | `+0` | `1.1570` | `1.1529` |
| `TP=4` (`FANIN=0`) | 4,375,767 | `+31,044` | `+0` | `-5,336` | `+2,496` | `+8,576` | `-3,028` | `+25,140` | `1.1704` | `1.1196` |
| **`fanin1`** | **4,309,553** | **`-35,170`** | **`-66,214`** | **`-21,928`** | **`-4,382`** | **`-2,532`** | **`-3,028`** | **`+7,120`** | **`1.1529`** | `1.1569` |
| `fanin1_rtcap2` | 4,306,433 | `-38,290` | `-69,334` | `-21,928` | `-4,510` | `-2,532` | `-3,028` | `+7,120` | `1.1516` | `1.1269` |
| `cap2` | 4,337,471 | `-7,252` | `-38,296` | `-11,480` | `+528` | `+792` | `+12` | `+3,524` | `1.1591` | `1.1089` |
| `nonoret` | 4,463,199 | `+118,476` | `+87,432` | `+15,988` | `+18,608` | `+24,828` | `-420` | `+29,476` | `1.1893` | `1.1521` |
| `fanin1_nonoret` | 4,393,989 | `+49,266` | `+18,222` | `-7,956` | `+8,834` | `+19,688` | `-420` | `+13,444` | `1.1718` | `1.1268` |

All `wasm` crates `+0 B` across every variant.

### Dual-platform runtime comparison (`864fb915`)

| Variant | `ctime-v3` SIZ / ΔB | ARM64 `heldout` 8/8 ins / Δ`__text` (vs `tp0`) | ARM64 `appbench-ext` 5/5 (w/i/c) | x86-64 `appbench-w11` 8/8 ins / Δ`.text` (vs `tp0`) |
|---|---|---|---|---|
| `tp0` (`TWOPASS=0`) | `1.1570x` / `+0 B` | `1.0000x` / `+0 B` | — | `1.00000x` / `+0 B` |
| `tp4_def` (`FANIN=0`) | `1.1704x` / `+31,044 B` | `0.9948x` / `-14,784 B` | `1.018 / 1.080 / 1.020` | `0.99775x` (`-0.225%`) / `-33,364 B` |
| **`fanin1`** | **`1.1529x` / `-35,170 B`** | **`0.9969x` / `-17,088 B`** | **`0.998 / 1.083 / 1.011`** | **`0.99951x` (`-0.049%`) / `-59,584 B`** |
| `fanin1_rt2` | `1.1516x` / `-38,290 B` | `1.0010x` / `-33,344 B` | — | `1.00966x` (`+0.966%`) / `-63,716 B` |
| `fanin1_nn` | `1.1718x` / `+49,266 B` | — | — | `1.00763x` (`+0.763%`) / `+19,364 B` |
| `cap2` | `1.1591x` / `-7,252 B` | `0.9969x` / `-14,144 B` | `1.020 / 1.082 / 1.022` | `1.00120x` (`+0.120%`) / `-62,088 B` |

Per-workload x86-64 `appbench-w11` (`864fb915`, `tp0` `.text = 4,654,698 B`):
- `fanin1`: `syn_parse +1.016%`, `serde_json +0.034%`, `toml_roundtrip -0.828%`, `regex_search +0.004%`, `flate2_deflate +0.264%`, `sha256 -2.626%`, `tiny_skia_2d +1.581%`, `hashbrown_100k +0.219%`.
- `fanin1_rt2` regressed `hashbrown_100k +8.296%`.
- `fanin1_nn` regressed `syn_parse +6.049%`, `regex_search +2.434%`, `flate2_deflate +1.568%`, `hashbrown_100k +1.917%`.
- `cap2` regressed `hashbrown_100k +1.514%`.

Per-workload ARM64 `heldout` 8/8 (`fanin1` vs `tp0`, 8r):
- `pulldown-cmark`: `0.998x` ins / `-3,520 B`
- `regex`: `0.999x` ins / `-256 B`
- `rust-json`: `1.000x` ins / `-3,392 B`
- `rust-html-rewriter`: `0.999x` ins / `-2,752 B`
- `rust-protobuf`: `0.984x` ins / `-1,408 B`
- `rust-compression`: `0.993x` ins / `-8,320 B`
- `blake3-scalar`: `1.002x` ins / `-448 B`
- `blind-sig`: `1.000x` ins / `+3,008 B` (down from `+5,440 B` under `FANIN=0`).

Native kernels (`placement.py kernels all --copies 2`, `fanin1` vs `tp4_def`): 19/19 clean (`hashmap -0.002% / -0.28% cyc`, `hmget +0.012%`, `sieve -0.007% / -1.73% cyc`, `sortw +0.000% / -1.02% cyc`, `iterw -0.038% / -0.67% cyc`, `eqbug -0.045% / -0.90% cyc`, `chars_mixed +0.003% / -1.16% cyc`; only `contains_rng +0.224%`).

## 3. Decision

- **Flip `PLIRON_INLINE_TWOPASS_FANIN` default-on** (off switch: `PLIRON_INLINE_TWOPASS_FANIN=0`): it fixes the mixed-unit `fanin` bug (`lc.n` vs `orig_t` -> `sn` vs `orig_t`), eliminates the entire `TWOPASS` `ctime-v3` size regression (`-66,214 B` vs `FANIN=0`, **`-35,170 B` below `TWOPASS=0`**, `SIZ 1.1529x`), shrinks both real-app suites further (`heldout -17,088 B`, x86-64 `appbench-w11 -59,584 B`), beats LLVM on `appbench-ext` wall (`0.998x`), and stays strictly faster than `TWOPASS=0` on both ARM64 (`-0.31%` ins) and x86-64 (`-0.049%` ins).
- **Rule out** `PLIRON_INLINE_TWOPASS_NONORET=1` (acts like a threshold raise at `T=170`: `+87.4 KB` `ctime-v3`, `+52.7 KB` x86-64 `.text`, `+6.0%` `syn_parse`), `PLIRON_INLINE_TWOPASS_RT_CAP=2` (`hashbrown_100k +8.3%`), and `PLIRON_INLINE_TWOPASS=2` (`hashbrown_100k +1.5%`).
- Note: `origin/main` has since moved to `5baef89c` (`PLIRON_EPIMERGE=5`, `-60.6 KB` `ctime-v3`), which will lower both `TP=0` and `TWOPASS+FANIN` further on rebase.
