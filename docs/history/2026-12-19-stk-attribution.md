# 2026-12-19: `STK` (Stack-Frame) Attribution Across All 12 Native `ctime-v3` Crates

Systematic attribution of stack-frame sizes (`pliron` vs stock LLVM) across all 12 native `ctime-v3` crates on `aarch64-apple-darwin` at `ae8ee69a` (`-O -Ccodegen-units=1 --emit=obj`). Attribution only — no code fixes in this commit.

## Headline Finding

1. **`miniz-oxide` accounts for 121% of the entire 12-crate net shared byte gap (`+357,248 B` from 4 functions vs `+293,360 B` net across all 12 crates).**
   Excluding `miniz-oxide`, the other 11 native crates **SUM to `0.888x` LLVM** (`453,328` vs `510,560 B`; geomean `1.105x`).
2. **Root cause of the top 4 gaps (`+89,328 / +89,312 / +89,312 / +89,296 B`)**:
   `ParamsOxide::new` and `CompressorOxide::{default, new, with_params}` all emit:
   ```text
   v15 = call __rust_alloc(85196, 1)
   call llvm.memset(ss0, 0, 85196)     ; ss0 = explicit_slot 85196
   call llvm.memcpy(v15, ss0, 85196)
   ```
   `pliron-ir-opt/src/memcpyopt.rs::memset_fwd_fn` only tracks `AllocaOp` destinations, so it never forwards `memset(src_alloca, c, N); memcpy(heap_dst, src_alloca, N)` → `memset(heap_dst, c, N)`. Generalizing `memset_fwd` to forward into any disjoint destination (including `__rust_alloc` results) eliminates all four `85,196 B` slots (`−340,784 B`), dropping `miniz-oxide` from **`2.787x` → `~1.05x`** and the 12-crate shared SUM from **`1.415x` → `~0.93x`**.
3. **Parser bug found in `harness/frames.py`**:
   `frames.py` does not decode ARM64 looped stack probes (`sub xN, sp, #imm, lsl #12; sub sp, sp, #0x1, lsl #12; ldr xzr, [sp]; cmp sp, xN; b.ne ...`). Without that fix, `frames.py` misreports LLVM's `compress_to_vec_inner` as `4,496 B` (real: **`65,936 B`**), `InflateState::new_boxed{,_with_window_bits}` as `4,608 B` (real: **`53,760 B`** — pliron's `47,472 B` is actually `−6,288 B` smaller), and `regex-automata::meta::strategy::new` as `6,032 B` (`14.982x` fake vs **`2.787x`** real on `miniz-oxide`; `0.988x` vs **`0.890x`** real on `regex-automata`).

## 12-Crate Frame Table (Looped-Probe-Corrected, `ae8ee69a`, `aarch64-apple-darwin`)

| Crate | Shared fns | `pliron` / LLVM (shared B) | Shared ratio | `pliron` / LLVM (all B) | All ratio |
|---|---:|---:|---:|---:|---:|
| `kernels` | 30 | `2,432 / 3,264` | `0.745x` | `4,000 / 3,408` | `1.174x` |
| `regex-syntax` *(card)* | 339 | `46,384 / 47,728` | `0.972x` | `56,512 / 50,544` | `1.118x` |
| `syn` | 1,346 | `154,976 / 203,424` | `0.762x` | `176,208 / 223,008` | `0.790x` |
| `aho-corasick` | 266 | `27,072 / 22,544` | `1.201x` | `33,600 / 23,328` | `1.440x` |
| `regex-automata` *(excl. from fixes)* | 805 | `135,648 / 152,464` | `0.890x` | `189,984 / 166,352` | `1.142x` |
| `gimli` | 86 | `4,112 / 2,032` | `2.024x` | `4,848 / 2,064` | `2.349x` |
| `serde-derive` | 382 | `58,752 / 56,720` | `1.036x` | `91,360 / 69,824` | `1.308x` |
| `serde-json` | 145 | `8,272 / 8,128` | `1.018x` | `11,760 / 9,280` | `1.267x` |
| **`miniz-oxide`** | **32** | **`546,768 / 196,176`** | **`2.787x`** | **`548,016 / 196,256`** | **`2.792x`** |
| `num-bigint` | 127 | `14,432 / 13,264` | `1.088x` | `19,504 / 14,624` | `1.334x` |
| `unicode-norm` | 8 | `352 / 176` | `2.000x` | `416 / 208` | `2.000x` |
| `futures-util` | 27 | `896 / 816` | `1.098x` | `1,008 / 1,072` | `0.940x` |
| **12-crate GEOMEAN / SUM** | — | **`1,000,096 / 706,736`** | **`1.194x` / `1.415x`** | **`1,137,216 / 759,968`** | **`1.377x` / `1.496x`** |
| **11-crate (ex `miniz-oxide`)** | — | **`453,328 / 510,560`** | **`1.105x` / `0.888x`** | — | — |

*(Raw unpatched `harness/frames.py` reported `miniz-oxide` `546,768 / 36,496 = 14.982x`, `12-crate geomean 1.375x`, `sum 1.871x`.)*

## Top Exact Single-Function Gaps & Root Causes

| Delta | `pliron` vs LLVM | Crate | Function | Root cause |
|---:|---:|---|---|---|
| **`+89,328 B`** | `89,456` vs `128` | `miniz-oxide` | `CompressorOxide::default` | `ss4 = 85,196 B` `memset` + `memcpy(heap, ss4)` (`memset_fwd` skips non-alloca dst) |
| **`+89,312 B`** | `89,456` vs `144` | `miniz-oxide` | `CompressorOxide::new` | Same `85,196 B` heap-init staging slot |
| **`+89,312 B`** | `89,360` vs `48` | `miniz-oxide` | `ParamsOxide::new` | Same `ss0 = 85,196 B` (`v15 = __rust_alloc(85196, 1)` in `block0`, `memset`+`memcpy` in `block11`) |
| **`+89,296 B`** | `89,456` vs `160` | `miniz-oxide` | `CompressorOxide::with_params` | Same `85,196 B` heap-init staging slot |
| `+4,096 B` | `70,032` vs `65,936` | `miniz-oxide` | `compress_to_vec_inner` | `ss5 = 65,712 B` + minor spills (`frames.py` misreported LLVM as `4,496 B`) |
| `+2,096 B` | `10,880` vs `8,784` | `miniz-oxide` | `HuffmanOxide::optimize_table` | 7 slots = `10,692 B` (`4096 + 2048 + 2048 + 1152 + 1152 + 132 + 64`) — ~one unmerged `2,048 B` buffer |
| `+1,232 B` | `1,872` vs `640` | `serde-derive` | `de::enum_adjacently::deserialize` | 349 initial `explicit_slot`s (`8,736 B`, max `376 B`) reduced to `97` distinct `[sp, #off]` slots (`max 0x6d8`, `5,509` insns) — spill + unmerged slot pressure |
| `+1,216 B` | `1,312` vs `96` | `serde-derive` | `bound::with_where_predicates_from_variants` | Spill/slot bloat in large generated closure |
| `+960 B` | `1,248` vs `288` | `syn` | `DeriveInput::clone` | `880 B` of `explicit_slot`s (`344 + 216 + 152 + ...`) |
| `+672 B` | `912` vs `240` | `aho-corasick` | `nfa::noncontiguous::Compiler::new` | Unmerged/spill slots (crate ratio `1.201x`) |
| `+128 B` (×5+) | `128` vs `0` | `gimli` | `constants::Dw*::fmt` | Small frame/callee-save vs LLVM tail-call/frameless (`gimli` ratio `2.024x`, only `+2,080 B` total) |

## Knob Sensitivity Check on `miniz-oxide` (Unpatched `harness/frames.py` totals)

| Knob | Total `miniz-oxide` B | `CompressorOxide::default` | `ParamsOxide::new` | `InflateState::new_boxed` |
|---|---:|---:|---:|---:|
| default (`ae8ee69a`) | `548,144` | `89,456` | `89,360` | `47,472` |
| `PLIRON_MEMSET_FWD=0` | `595,840` (`+47,696`) | `92,064` | `89,360` | `57,088` (`+9,616`) |
| `PLIRON_SROA=0` | `562,720` (`+14,576`) | `92,064` | `89,360` | `47,472` |
| `PLIRON_SLOTMERGE=0` | `561,424` (`+13,280`) | `93,808` | `89,360` | `47,472` |
| `PLIRON_DEADSLOT=0` / `BIGTMP=0` / `SRCFWD=0` / `SLOTPROM=0` | `548,128–548,176` | `89,456` | `89,360` | `47,472` |

`PLIRON_MEMSET_FWD=1` already cut `47.7 KB` off `miniz-oxide` (including `9.6 KB` off `InflateState::new_boxed` and `2.6 KB` off `CompressorOxide::default`); extending it to non-alloca (heap) destinations hits the remaining `340.8 KB`.

## Ranked Follow-Up Fixes (Not Implemented Yet)

1. **Extend `memcpyopt::memset_fwd_fn` to forward `memset(src_alloca, c, N); memcpy(dst, src_alloca, N)` onto non-`AllocaOp` destinations** (disjoint from the non-escaping `src_alloca`): eliminates `~340.8 KB` across 4 `miniz-oxide` functions (`1.415x → ~0.93x` 12-crate sum).
2. **Fix ARM64 looped stack-probe decoding in `harness/frames.py`** (`sub xN, sp, #imm, lsl #12; sub sp, sp, #0x1, lsl #12; ldr xzr, [sp]; cmp sp, xN; b.ne`).
3. **Check `HuffmanOxide::optimize_table` (`+2,096 B`) and `syn::DeriveInput::clone` (`+960 B`)** for `slotmerge` lifetime-sharing misses.
4. **Check `serde-derive` (`1.036x` shared, `1.308x` all)** large-function spill/slot pressure (`enum_adjacently::deserialize`, `with_where_predicates_from_variants`).
5. **Check `gimli` `Dw*::fmt` (`128 B` vs `0 B`)** frameless/tail-call opportunity (`2.024x` ratio on tiny `+2,080 B` total).
