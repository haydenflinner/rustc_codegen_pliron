# 2026-12-20: PGO Endgame Assessment (`pliron+PGO` vs `LLVM+PGO` on macOS, `53ec140e`)

End-to-end verification and interleaved held-out comparison of `pliron+PGO` vs `LLVM+PGO` on macOS (`aarch64-apple-darwin`, `nightly-2026-12-19`, `bench/heldout/run.py --pgo --rounds 15`, `fast` dylib; `SIGHTGLASS_BENCHMARKS=/Users/wow/code/purerust/are-we-fast-yet/sightglass/benchmarks`).

## 1. End-to-End Loop Status & `lutcorr.rs` Overflow Fix

- The PGO generate/run/use loop (`PLIRON_PGO=1` → `pliron-prof merge` → `PLIRON_PGO_USE`) works end-to-end on `nightly-2026-12-19` on macOS. `tools/pliron-prof` and `tools/pliron-prof-rt` build cleanly out of the box.
- **Minimal fix needed for `rust-compression` under `fast`/`dev`:** `brotli-decompressor-4.0.3` panicked in `pliron-ir-opt/src/lutcorr.rs:605` (`max - min + 1` overflows `u64` when `min == 0` and `max == u64::MAX`). Replaced with `let span = max - min; if span == 0 || span >= MAX_N { return None; } let n = span + 1;` plus regression test `full_u64_switch_span_does_not_overflow`. (In `release`, `max - min + 1` wrapped to `0 < 2` and returned `None`, so this was a debug-assertions panic rather than a release miscompile.) With the fix, **8/8** heldout programs build and pass stdout verification on all 4 sides.

## 2. Held-Out PGO-vs-PGO Comparison (macOS, 15 Interleaved Rounds)

### Geomeans

| Config | `pliron / llvm` | `llvm-pgo / llvm` | `pliron-pgo / pliron` | `pliron-pgo / llvm` | **`pliron-pgo / llvm-pgo`** | Build loop (`pliron-pgo` / `llvm-pgo`) |
|---|---:|---:|---:|---:|---:|---:|
| **Default PGO** (7/8*) | `1.011 [1.003,1.021]*` | `0.933 [0.922,0.951]*` | `0.999 [0.981,1.004]` | `1.010 [0.995,1.015]` | **`1.082 [1.058,1.089]*`** | `63 s / 47 s` (`2.91×` plain LLVM) |
| **`TWOPHASE=1 MEMOP=1`** (8/8) | `1.012 [1.002,1.023]*` | `0.935 [0.927,0.954]*` | **`0.981 [0.974,0.994]*`** | **`0.992 [0.986,1.008]`** | **`1.061 [1.044,1.073]*`** | `70 s / 54 s` (`2.84×` plain LLVM) |

\*In the first 8-app default run, `rust-compression` hit the `lutcorr.rs:605` panic; after fixing it, `rust-compression` ran individually at `pliron/llvm = 1.018`, `pliron-pgo/pliron = 1.005`, `pliron-pgo/llvm-pgo = 1.005` (`llvm-pgo/llvm = 1.018`).

### Per-Program Ratios

| Program | Default `pliron/llvm` | Default `pgo/pliron` | Default `llvm-pgo/pliron` | `TP+MEM` `pgo/pliron` | `TP+MEM` `llvm-pgo/pliron` |
|---|---:|---:|---:|---:|---:|
| `blake3-scalar` | `1.044*` | `0.996` | `0.929*` | `0.993` | `0.933*` |
| `blind-sig` | `0.980*` | `1.066*` | `1.121*` | `1.053*` | `1.124*` |
| `pulldown-cmark` | `1.052*` | `0.909*` | `0.798*` | `0.920*` | `0.804*` |
| `regex` | `1.030` | **`1.090*`** | `0.926*` | **`0.958`** | `0.876*` |
| `rust-compression` | `1.018*` | `1.005` | `1.000` | `1.008` | `0.975` |
| `rust-html-rewriter` | `1.068*` | `0.976*` | `0.801*` | `0.971*` | `0.818*` |
| `rust-json` | `0.992` | `0.969*` | `0.975*` | `0.970*` | `0.932*` |
| `rust-protobuf` | `0.919*` | `0.999` | `0.952*` | `0.978*` | `0.971*` |

Key takeaways:
- Without PGO, `pliron` is essentially at parity with plain LLVM on macOS (`1.011–1.012×`).
- With **default** PGO, `llvm-pgo` gains **`−6.7%`** while `pliron-pgo` is **flat (`−0.1%`)**, opening a **`1.082×` (`+8.2%`)** gap against `llvm-pgo`.
- Enabling the already-landed opt-ins **`PLIRON_PGO_INLINE_TWOPHASE=1` + `PLIRON_PGO_MEMOP=1`** turns `pliron-pgo` from flat (`0.999×`) into **`0.981×` (`−1.9%` vs plain `pliron`, `0.992×` vs plain LLVM)** and cuts the `llvm-pgo` gap by **`2.1` points** (`1.082× → 1.061×`). The largest single flip is **`regex`** (`1.090× → 0.958×`, a **`13.2-point` swing**).
- Both compilers regress on `blind-sig` with PGO (`pliron-pgo` `+5.3%`, `llvm-pgo` `+12.4%`).

## 3. Block-Layout / Profile-Quality Gaps (`harness/layout_score.py`, Default PGO)

| Program | Fns | Block execs | Transfers/block | Floor | Taken jumps (backward = unrotated) | Taken branches (backward) | Top hotspot (`excess` transfers) |
|---|---:|---:|---:|---:|---:|---:|---|
| `pulldown-cmark` | 124 | `285.50M` | **`0.499`** | **`0.005`** | `65.44M` (`65.16M`) | `76.97M` (`10.25M`) | `scan_containers` (`129.0M` excess: `64.5M` backjumps) |
| `rust-json` | 76 | `15.38M` | **`0.468`** | **`0.034`** | `5.96M` (`5.83M`) | `1.24M` (`0.68M`) | `Post::serialize` (`5.44M`, `5.42M` backjumps); `parse_whitespace` (`598k`) |
| `blake3-scalar` | 16 | `0.24M` | `0.467` | `0.091` | `0.08M` (`0.08M`) | `0.03M` (`0.00M`) | `compress_subtree_wide` (`60k`, `57k` backjumps) |
| `rust-protobuf` | 46 | `14.34M` | **`0.508`** | `0.253` | `2.03M` (`1.55M`) | `5.26M` (`1.88M`) | `message::encode` (`1.34M`), `string::encode_repeated` (`970k`) |
| `rust-html-rewriter` | 363 | `9.02M` | `0.418` | `0.218` | `0.89M` (`0.47M`) | `2.88M` (`0.84M`) | `utf8_valid_up_to` (`311k`), `SpecFromIterNested` (`170k`) |
| `rust-compression` | 231 | `0.28M` | `0.443` | `0.137` | `0.02M` (`0.01M`) | `0.10M` (`0.06M`) | `FindMatchLengthWithLimit` (`58k`) |
| `regex` | 426 | `5.06M` | `0.376` | `0.268` | `0.32M` (`0.27M`) | `1.58M` (`0.30M`) | `dfa::push_inst_ptr` (`217k`), `_add_char_class` (`116k` backjumps) |
| `blind-sig` | 222 | `1.93M` | `0.321` | `0.256` | `0.05M` (`0.03M`) | `0.57M` (`0.10M`) | `SmallVec::extend` (`33k`), `SmallVec::resize` (`25k`) |

## 4. Highest-Leverage Remaining PGO Gaps

1. **Unrotated hot loops dominate layout excess:** `pulldown-cmark` (`scan_containers`: **`64.5M` unrotated backward unconditional jumps**, `0.499` vs `0.005` floor) and `rust-json` (`Post::serialize`: `5.42M` unrotated backjumps, `0.468` vs `0.034` floor) together account for the vast majority of layout waste across the suite.
2. **Flip `PLIRON_PGO_INLINE_TWOPHASE=1` + `PLIRON_PGO_MEMOP=1` (DONE — flipped into `DEFAULT_ON` on 2026-12-20):** Already measured on x64 (`−2.34%` exact `Ir` geomean) and confirmed on macOS (`pliron-pgo/pliron 0.999 → 0.981*`, `pliron-pgo/llvm 1.010 → 0.992`, `pliron-pgo/llvm-pgo 1.082* → 1.061*`, fixing `regex`'s `+9.0%` regression to `−4.2%`). Documented build-loop tradeoff: ~`+7 s` across the 8-app held-out loop (`70 s` vs `54 s` for `llvm-pgo`, `2.84×` plain LLVM; non-PGO builds are byte-identical). Off switches: `PLIRON_PGO_INLINE_TWOPHASE=0`, `PLIRON_PGO_MEMOP=0`.
3. **Largest remaining `pliron-pgo` vs `llvm-pgo` gaps after `TP+MEM`:**
   - **`rust-html-rewriter`:** `0.971×` vs `0.818×` (**`18.7%` gap** vs `llvm-pgo`) — `utf8_valid_up_to` and `SpecFromIterNested`.
   - **`pulldown-cmark`:** `0.920×` vs `0.804×` (**`14.4%` gap** vs `llvm-pgo`) — `scan_containers` unrotated loop.
   - **`regex`:** `0.958×` vs `0.876×` (**`9.4%` gap** vs `llvm-pgo`).
   - **`blake3-scalar`:** `0.993×` vs `0.933×` (**`6.4%` gap** vs `llvm-pgo`).
