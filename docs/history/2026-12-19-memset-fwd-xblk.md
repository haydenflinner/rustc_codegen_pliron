# 2026-12-19: Cross-Block `memset_fwd` (`PLIRON_MEMSET_FWD_XBLK`) & `frames.py` Looped-Probe Fix

Follow-up to [`2026-12-19-stk-attribution.md`](2026-12-19-stk-attribution.md).

## Root Cause Refinement

`pliron-ir-opt/src/memcpyopt.rs::memset_fwd_fn` already forwarded `memset(src_alloca, c, N); memcpy(dst, src_alloca, N)` onto non-`AllocaOp` destinations (such as `__rust_alloc` results). It failed on `miniz-oxide`'s `ParamsOxide::new` and `CompressorOxide::{default, new, with_params}` only because `memset` (`block22`) and `memcpy` (`block24`) were separated by `copy_nonoverlapping`'s branches (`block4 -> block5 -> block26 -> block24`), and `known` was reset at every block boundary.

## Changes

1. **`pliron-ir-opt/src/memcpyopt.rs`** (`PLIRON_MEMSET_FWD_XBLK`, landed default-off then enabled in `DEFAULT_ON`):
   - Propagates `known` byte-fill intervals across unique-predecessor edges and full multi-predecessor intersections in iterative RPO (only for tracked non-escaping allocas that are both `memset`-filled and copied-from in different blocks, keeping `exit_known` empty for 99%+ of blocks/functions).
   - Keeps `last_ms` strictly per-block so a dominating `memset` is never erased while still read on a sibling branch (`dead_memset_ops` erases it only after all readers vanish).
   - Replaces each `llvm.memcpy(dst, a, len)` in place with `llvm.memset(dst, byte, len)` at the exact same program point; `alloca_non_esc_simple(a)` guarantees `a` never escapes, so any distinct destination (including `__rust_alloc` heap pointers) is provably disjoint.
   - Added unit test `cross_block_heap_dst_memset_fwd_and_negatives` documenting the disjointness proof and checking positive cross-block forwarding plus escaping, partial-fill, and volatile-`memcpy` negatives (`69/69` `memcpyopt::` tests pass).
2. **`harness/frames.py`**:
   - Decodes ARM64 looped stack probes (`sub xN, sp, #imm, lsl #12; sub sp, sp, #0x1, lsl #12; ldr xzr, [sp]; cmp sp, xN; b.ne ...`), fixing the 5× `miniz-oxide` distortion (`14.982x` fake vs `2.787x` real).

## Results Across All 12 Native `ctime-v3` Crates (`aarch64-apple-darwin`, looped-probe-corrected)

| Crate | `XBLK=0` B | `XBLK=1` B | Delta | LLVM B | Ratio |
|---|---:|---:|---:|---:|---|
| `kernels` | `2,432` | `2,432` | `+0` | `3,264` | `0.745x` |
| `regex-syntax` *(card)* | `46,384` | `46,384` | `+0` | `47,728` | `0.972x` |
| `syn` | `154,976` | `154,976` | `+0` | `203,424` | `0.762x` |
| `aho-corasick` | `27,072` | `27,072` | `+0` | `22,544` | `1.201x` |
| `regex-automata` | `135,648` | `135,648` | `+0` | `152,464` | `0.890x` |
| `gimli` | `4,112` | `4,112` | `+0` | `2,032` | `2.024x` |
| `serde-derive` | `58,752` | `58,752` | `+0` | `56,720` | `1.036x` |
| `serde-json` | `8,272` | `8,272` | `+0` | `8,128` | `1.018x` |
| **`miniz-oxide`** | **`546,768`** | **`202,544`** | **`−344,224`** | **`196,176`** | **`2.787x → 1.032x`** |
| `num-bigint` | `14,432` | `14,432` | `+0` | `13,264` | `1.088x` |
| `unicode-norm` | `352` | `352` | `+0` | `176` | `2.000x` |
| `futures-util` | `896` | `896` | `+0` | `816` | `1.098x` |
| **12-crate GEOMEAN / SUM** | **`1,000,096`** | **`655,872`** | **`−344,224`** | **`706,736`** | **`1.194x → 1.099x` / `1.415x → 0.928x`** |

Key `miniz-oxide` functions:
- `ParamsOxide::new`: **`89,360 → 48 B`** (LLVM `48 B`)
- `CompressorOxide::default`: **`89,456 → 4,480 B`** (LLVM `128 B`)
- `CompressorOxide::new`: **`89,456 → 4,480 B`** (LLVM `144 B`)
- `CompressorOxide::with_params`: **`89,456 → 4,480 B`** (LLVM `160 B`)
