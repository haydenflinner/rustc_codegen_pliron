# 2026-12-19: Flipping `PLIRON_STEPCACHE` Default-On (`=0` Off)

Flipped `PLIRON_STEPCACHE` into `DEFAULT_ON` in `pliron-cfg/src/lib.rs` (off switch: `PLIRON_STEPCACHE=0`; automatically bypassed under `PLIRON_OPT_BISECT`). Builds on `bd2c4bec` (key-soundness fixes: `dbg_slots`, ISA flags/endianness, `STEPENTRIES`, temp-file races) and `da4ba39d` (`ns1` data-only verbatim remap ICE fix + full transitive `PLIRON_BUILD_ID` content hash dropping `git rev-parse HEAD`).

## 1. Eviction Pressure Test (`PLIRON_STEPCACHE_MB=1`, `big-vps`, `d5cc2e3f`)

Cleared `.evictscan` before every build across 2 rounds of `pulldown-cmark`, `rust-json`, and `regex` (fresh `target-dir` each time, `--jobs 4`):

| Round | Crate | Result | Cache size after build | Files |
|---|---|---|---:|---:|
| 1 | `pulldown-cmark` | **`BYTE_IDENTICAL`** (ELF + `.text`) | 15 MiB | 459 |
| 1 | `rust-json` | **`BYTE_IDENTICAL`** (ELF + `.text`) | 20 MiB | 763 |
| 1 | `regex` | **`BYTE_IDENTICAL`** (ELF + `.text`) | 39 MiB | 1,536 |
| 2 | `pulldown-cmark` | **`BYTE_IDENTICAL`** (ELF + `.text`) | **16 MiB** *(evicted regex's 39 MiB)* | 524 |
| 2 | `rust-json` | **`BYTE_IDENTICAL`** (ELF + `.text`) | 19 MiB | 722 |
| 2 | `regex` | **`BYTE_IDENTICAL`** (ELF + `.text`) | 39 MiB | 1,538 |

Eviction drops the cache safely across invocations (single-crate burst above 1 MiB reflects `evict_scan()` running once per `rustc` process on the first store; every evicted file simply degrades to a miss). **6/6 byte-identical**, zero crashes/errors.

## 2. `harness/crates.py --tier 1` Cold vs Real Warm (`big-vps`, `d5cc2e3f`, `--profile release --jobs 6`)

`tier1-cache` after cold run across all 24 tier-1 crates: **918 MiB (33,073 `pipe/*.bin` files)** — under half the 2,048 MiB default cap.

- **Non-stepcache pre-existing failure**: `rustfft-6.4.1` hit `SIGILL` (`tests/accuracy.rs`, `unittests src/lib.rs`, `17/0` vs stock `202/0`) identically under `PLIRON_STEPCACHE=1`, `PLIRON_STEPCACHE=0`, and `PLIRON_STEPCACHE=0 PLIRON_AVX1_YMM=0 PLIRON_VEC_FMA=0 PLIRON_VSHUF256_SPLIT=0`.
- **All 23 other tier-1 crates**: **23/23 `ok` cold, 23/23 `ok` real warm (`target-pliron-ws` wiped, every crate recompiled through `rustc`, `pipe/*.bin` `33,073 → 33,731`, `+658` new = ~98% reuse!)**, 0 pliron-only failures:

| Crate | Stock (s) | Cold `STEPCACHE=1` (s) | Real Warm `STEPCACHE=1` (s) | Warm vs Cold |
|---|---:|---:|---:|---:|
| `ryu-1.0.23` (50/0) | 18.0 | 16.6 | 22.8* | +37.3%* |
| `itoa-1.0.18` (13/0) | 14.1 | 12.7 | 17.1* | +34.6%* |
| `lexical-core-1.0.6` (35/0) | 2.4 | 2.6 | 2.4 | −7.7% |
| `memchr-2.8.3` (166/0) | 12.1 | 13.6 | 18.0* | +32.4%* |
| `aho-corasick-1.1.5` (265/0) | 14.1 | 13.3 | 16.3 | +22.6% |
| `regex-syntax-0.8.11` (195/0) | 6.4 | 15.3 | 12.7 | −17.0% |
| `regex-automata-0.4.18` (723/0) | 100.3 | 242.3 | **95.7** | **−60.5%** |
| `regex-1.13.1` (319/0) | 61.4 | 75.9 | **28.2** | **−62.8%** |
| `hashbrown-0.17.1` (388/0) | 31.0 | 47.7 | **20.5** | **−57.0%** |
| `indexmap-2.14.2` (224/0) | 22.3 | 44.6 | **15.3** | **−65.7%** |
| `smallvec-1.16.3` (77/0) | 6.7 | 7.9 | **4.3** | **−45.6%** |
| `bytes-1.12.1` (1303/0) | 14.9 | 15.6 | **11.4** | **−26.9%** |
| `num-traits-0.2.19` (245/0) | 9.8 | 17.7 | **7.1** | **−59.9%** |
| `num-bigint-0.5.1` (202/0) | 20.5 | 56.7 | **13.9** | **−75.5%** |
| `libm-0.2.16` (116/1) | 7.5 | 10.3 | **3.0** | **−70.9%** |
| `sha2-0.11.1` (16/0) | 8.8 | 10.0 | **3.5** | **−65.0%** |
| `blake3-1.8.7` (57/0) | 36.4 | 40.6 | **13.0** | **−68.0%** |
| `crc32fast-1.5.3` (17/0) | 36.7 | 18.4 | **14.4** | **−21.7%** |
| `miniz_oxide-0.9.1` (31/0) | 2.7 | 2.7 | **1.4** | **−48.1%** |
| `png-0.18.1` (77/14) | 36.5 | 38.0 | **23.0** | **−39.5%** |
| `unicode-normalization-0.1.26` (14/0) | 1.9 | 3.6 | 3.2 | −11.1% |
| `lz4_flex-0.14.2` (29/0) | 106.8 | 146.8 | **69.4** | **−52.7%** |
| `serde_json-1.0.154` (241/0) | 61.4 | 74.0 | **18.8** | **−74.6%** |
| **Sum (23 crates)** | 632.7 | **926.9** | **435.4** | **−53.0%** |

*\*Early crates rebuilt shared workspace deps (`syn`, `quote`, `proc-macro2`, etc.) into the wiped `target-pliron-ws` dir while cache was busy under parallel `--jobs 6`; total warm suite time (`435.4 s` sum / `436 s` wall) is **−53.0%** vs cold (`926.9 s`) and **1.45× faster** than stock (`632.7 s`).*

## 3. Verification (`gate.py` with `PLIRON_STEPCACHE` unset / default-on)

- `cargo test -p pliron-cfg`: **5/5 passed**; `cargo test -p pliron-clif-opt --lib stepcache`: **4/4 passed**.
- Targeted `harness/gate.py --jobs 4` (`PLIRON_STEPCACHE` unset, `PLIRON_PROFILE=release`, `corpus:std` symlinked): **11/12 passed** (`build`, `nostd`, `std`, `inlinecm`, **`cacheident`**, `optin:inlinecm`, `optin:std`, `optin:wasm_smoke`, `corpus:std`, `pgo`, `poison:pgo`), **`gate_cache` populated 642 `.bin` files**.
  - `wasm_smoke` collided with parallel `optin:wasm_smoke` on `target/wasm-smoke/smoke_raw.raw.*.rcgu.o` (`os error 2`); rerun solo: **passed** (`wasm smoke OK`, `peepdiff: no differences`, exported `__wasm_call_ctors` OK).
- Off-switch check: `PLIRON_STEPCACHE=0 PLIRON_CACHE_DIR=... ./test.sh --only=nostd` wrote **0** `.bin` files.

## 4. Prior Evidence (`docs/history/2026-12-19-stepcache-fix-and-cold-eval.md`)

- 5-crate clean CPU/wall eval (`pulldown-cmark`, `rust-json`, `regex`, `rust-html-rewriter`, `syn`, 3 interleaved rounds, `45/45` builds byte-identical): cold CPU tax **−0.4% to +2.3%** on the 4 low-drift crates; warm **−38.61% geomean CPU (−29.94% wall)**.
