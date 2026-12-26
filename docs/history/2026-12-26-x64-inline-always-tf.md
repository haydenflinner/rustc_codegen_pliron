# `PLIRON_INLINE_ALWAYS_TF`: fixing x86-64 `core_arch` SIMD inlining (2026-12-26)

## Root cause

In `blake3` (x86-64 baseline), `blake3::avx2::hash8` compiled to `98,044 B` with `1,154` `callq`s and `20` out-of-line `_mm256_*` symbols (`273.90M` exact callgrind instructions vs LLVM's `29.08M`, **`9.42x`**).

Two interacting gates in `pliron-ir-opt/src/inline.rs` caused this:

1. **Real `core::core_arch` wrappers are `#[inline]`, not `#[inline(always)]`.** In `Mode::ALWAYS_ONLY` (`inline-always`), line 3473 skipped all non-`always_inline` callees, so `#[inline(always)]` non-feature wrappers like `blake3::avx2::round` (`target_features = 0`) never even saw their `_mm256_*` calls (`target_features = 0x60f`).
2. **Raw-op caller cap (`PLIRON_INLINE_CALLER_MAX = 20_000`).** Left un-inlined, `round` carried `n = 2,821` raw IR ops of `alloca` + `sret` + `memcpy` scaffolding. `hash8` (`target_features = 0x60f`) inlined `round` #1..#6 up to `size = 18,889`, then hit `reject (cap)` on `round` #7 and (in the normal `inline` pass, at `size = 19,998`) on **2,292** tiny `n = 8..49` `_mm256_*` leaf wrappers (`total_cap = 2,294`).

A preliminary `PLIRON_REMARKS` scan across the 4 SIMD crates showed:
- `blake3`: `total_tf = 294`, **`total_cap = 2,294`** (all in `hash8`).
- `ripgrep`: `simd_tf = 146` (`from_teddy` closures without `#[target_feature]`), `simd_cap = 0` (91 non-SIMD `CAP` hits in `encoding_rs::VariantDecoder::decode_to_utf8_raw`).
- `sha2`: `total_tf = 22` (runtime dispatch + `load_block` closures), `total_cap = 0`.
- `httparse`: `total_tf = 10` (runtime dispatch), `total_cap = 0`.

## Fix (`PLIRON_INLINE_ALWAYS_TF`, default-on; `=0` off)

- Opt-in commit: `inline: opt-in PLIRON_INLINE_ALWAYS_TF to inline core_arch SIMD wrappers past raw caller cap`.
- Test: `pliron-ir-opt/src/inline.rs::always_tf_inlines_wrapped_simd_leaves_past_cap` (models the real `core_arch` shape: `#[inline]` + `tf::AVX2` leaf, `#[inline(always)]` + `tf=0` wrapper, `tf::AVX2` caller with `cap=10`, and a baseline caller; fails when `=0`, passes `(0, 1)` when `=1`, proving `tf::inline_ok` is never weakened).
- Mechanism:
  1. In `Mode::ALWAYS_ONLY`, `#[inline]`/`#[inline(always)]` known-feature wrappers (`is_tf_intr`: `f.target_features != 0 && (f.target_features & tf::OTHER) == 0`) enter the scan so baseline wrappers calling them are marked `tf_blocked` (propagated through `always_inline` `tf=0` chains). Non-`always_inline`, non-`tf_leaf` callees are still skipped in `ALWAYS_ONLY`.
  2. When a `caller_tf != 0` caller considers a `tf_leaf` (`is_tf_intr && (always_inline || inline_hint) && ci.ncalls == 0 && !ci.eh && ci.n <= 80`) or (in `ALWAYS_ONLY`) a `tf_wrap` (`always_inline && f.target_features == 0 && tf_blocked.contains(cs)`), `eff_cap = cap.saturating_mul(16)`.
  3. Accepted `tf_leaf` sites charge `size += 1` instead of their pre-SROA scaffolding op count. `tf::inline_ok` is never relaxed.

## x86-64 exact callgrind verification (`big-vps`, `ALWAYS_TF=0` vs `=1`, same dylib)

| Crate | `ALWAYS_TF=0` | `ALWAYS_TF=1` | Delta | Checksum |
|---|---:|---:|---:|---|
| **`blake3`** | `273.90M` (`9.42x`) | **`35.22M` (`1.21x`)** | **`-238.68M` (-87.1%)** | OK |
| **`ripgrep`** | `631.51M` | **`630.79M`** | **`-0.72M`** | OK |
| `sha2` | `107.77M` | `107.79M` | `+0.02M` | OK |
| `httparse` | `170.54M` | `170.54M` | `0` | OK |
| `rayon` | `79.68M` | `79.68M` | `0` | OK |
| `image` | `516.85M` | `516.85M` | `0` | OK |
| `tokio` | `297.54M` | `297.54M` | `-1` | OK |
| `zstd` | `375.83M` | `375.83M` | `0` | OK |
| `arrow` | `218.18M` | `218.18M` | `-13` | OK |
| `csv` | `506.94M` | `506.94M` | `0` | OK |

Note: `image` measured `487.27M` in the earlier `target/x64pop` build vs `516.85M` in the fresh `cargo build --release` A/B; on the exact same dylib `ALWAYS_TF=0` and `ALWAYS_TF=1` were bit-for-bit identical (`516,849,671 == 516,849,671`).

`blake3::avx2::hash8` before vs after:
- Out-of-line `_mm256_` symbols: `20 -> 0`
- `hash8` code size: `98,044 B -> 10,302 B` (`9.5x` smaller)
- `hash8` `callq` count: `1,154 -> 13`
- `reject (cap)` remarks: `2,294 -> 8` (4 remaining sites: `Range::into_iter`, `Range::next`, `split_at_mut`, `_mm_prefetch` at `size = 22,046` / `51,348` because `sroa` hasn't run yet between `inline-always` and `inline`)

## Open follow-ups

1. **`blake3` remaining `+6.14M` (`35.22M` vs LLVM `29.08M`)**: 4 non-`tf_leaf` sites hit `cap` inside `hash8` (`+0.32M` vs `PLIRON_INLINE_CALLER_MAX=200000`'s `34.90M`); the rest is codegen inside `hash8` (not yet attributed).
2. **`image` `horizontal_sample` (`+82M` on x86-64)**: the indirect GOT calls at `0xe17d8`/`0xe17e0` resolve to `ceilf`/`floorf` (outside the inner pixel loop), while `roundf` is a direct `callq roundf` 4x inside the inner pixel loop. Stock LLVM also emits out-of-line `ceilf`/`floorf`/`roundf` on baseline x86-64 SSE2 (`0x56`/`0x59`/`0x48` bytes), so the `+82M` delta needs a line-level `callgrind` diff against LLVM.
