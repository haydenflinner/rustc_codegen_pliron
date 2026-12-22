# 2026-12-22: runtime on ten popular crates

New harness `bench/popular/` (README there): one pinned driver crate per
library, a deterministic in-memory workload, `run.py` for
instructions/cycles/wall per iteration against stock rustc (interleaved,
ITERS and 2·ITERS, keyed backend path), and `irdiff.py` for exact counts
per function and source line (callgrind, aarch64-linux-musl in docker,
`counts(2K) - counts(K)`). The roster is the one the user approved, in
rank order; two slots are substitutes (zstd -> ruzstd, polars/arrow2 ->
arrow-rs, see the README).

## Numbers

macOS (M-series), 5 interleaved rounds at `de1b2aa0`, per iteration,
pliron/LLVM. Instructions are `(min X(2N) - min X(N))/N`: on this loaded
machine (load 16-34, other agents) the kernel adds 0.1-0.3% to a
process's count, so the minimum is the estimate; the median of
per-round differences agreed within 0.5% everywhere. "exact" is the
callgrind count on aarch64-linux-musl (one or two iterations).

| crate (pin) | instr | cycles | exact | where the gap is |
|---|---:|---:|---:|---|
| ripgrep (grep-searcher 0.1.18) | 1.069x | 1.070x | 1.114x | PikeVM `search_imp` +66M (−25M LLVM `memcpy` calls we inline: ~+41M net), Teddy NEON +13.6M with `vqtbl1q_u8` an out-of-line stub call |
| rayon 1.12.0 (1 worker) | 1.199x | 1.261x | 1.196x | pdqsort: `recurse` +22M, insertion sort +5M |
| blake3 1.8.9 `pure` | 1.010x | 1.034x | — | near parity (heldout's blake3-scalar is the same compressor) |
| zstd slot: ruzstd 0.9.1 | 1.223x | 1.089x | 1.265x | encoder only; the decoder is at parity (−4.5M) |
| image 0.25.10 (png) | 2.551x | 2.515x | 2.433x | scalar loops LLVM vectorizes |
| polars/arrow2 slot: arrow 60.2.0 | 1.395x | 1.001x | 1.350x | sort, f64 lane aggregates, compare kernels; memory-bound: cycles at parity |
| csv 1.4.0 | 1.093x | 0.977x | 1.102x | `csv_core::Reader::read_record` +41.8M |
| sha2 0.11.3 | 5.826x | 2.450x | 1.745x | crypto-extension intrinsics as stub calls |
| httparse 1.10.1 | 1.603x | 1.259x | 1.621x | `parse_headers_iter_uninit` (93%) |
| tokio 1.55.0 (current_thread) | 1.245x | 1.302x | 1.242x | diffuse: drop glue, `catch_unwind` closures, a 512-byte `memset` |

Geomean of the ten: instructions **1.533x**, cycles **1.311x**; without
sha2 1.321x / 1.223x. Wall time (`ms` column of `run.py`) follows cycles
with more noise.

Determinism: every crate's checksum equals LLVM's at both ITERS. rayon's
count was not deterministic with a pool fed from outside (idle workers
spin, 0.9% between identical runs); the loop runs inside
`pool.install` with one worker. tokio's current-thread runtime with a
task always ready never parks: ±0.15%, as the single-threaded crates.

## Bugs found on the way

- **image trapped** (SIGTRAP): `llvm.aarch64.neon.pmull64` (`vmull_p64`)
  and `pmull.v8i16` had no stub body and fell back to `brk #1`; crc32fast
  1.5.6's PMULL path runs behind `has_pmull()`. Fixed in `de1b2aa0`
  (stanza `pmull`, traps without the fix). Every other unknown aarch64
  intrinsic still falls back to `brk #1` at run time
  (`src/asm.rs` `llvm_intrinsic_stub`), not a compile error.
- **chrono 0.4.46 ICE** (arrow's dependency): `clifpeep::cparm` inside
  `ifconv2` corrupted a branch argument list (`BlockCall::block` unwrap in
  `ControlFlowGraph::compute`) in `tz_info::rule::TransitionRule::…`. It
  was `rangefold0` sharing the list, fixed the same day upstream in
  `f0189c46`; the 307-function chrono corpus replays clean after it.

## Genus per crate

**sha2** (exact 1.745x; macOS 5.8x because there SHA-512 also takes the
crypto path, which valgrind does not offer). `sha256h/h2/su0/su1` (and
`sha512h*` on macOS) are one-instruction asm stubs reached by `bl`:
`aarch64_sha2::compress` 3.9M -> 21.1M plus 4.1M in the stubs, the
q registers spilled around every call. SHA-512's soft path is +28%.
Fix direction: lower `llvm.aarch64.crypto.*` inline (vendored Cranelift
instructions, as `neon_pairwise` does for the pairwise ops with CLIF).

**httparse** (exact 1.621x). 93% in `parse_headers_iter_uninit`.
- `offsetnz`'s `clz`, `for (i, b) in x.to_ne_bytes().iter().copied().enumerate()`,
  stays a byte loop through a stack slot. LLVM unrolls it to a
  `tst #0xff/#0xff00/..` chain on the register.
- `vqtbl1q_u8` is a stub call (two per 16 bytes) with the vectors spilled
  around it.
- `BITMAPS` and the `movi` constants are reloaded on every trip because
  of the calls.
- Fix direction: `tbl1_v16i8` is CLIF `swizzle` (same out-of-range-is-0
  semantics, `tbl` on aarch64), which ripgrep's Teddy also wants. Also
  full unrolling of constant 8-trip byte loops over `to_ne_bytes()`.

**image** (exact 2.433x). Missing auto-vectorization of byte-wise loops:
- png `filter`/`filter_internal` and paeth `unfilter`: 11.3M -> 131.4M.
  LLVM's are 32-byte `ldp q; uhadd; sub; stp q` loops (Sub/Up/Avg/Paeth
  over zipped row slices); ours are scalar.
- `CicpRgb::cast_pixels_by_layout` (`to_rgb8`/`to_luma8`): +61M.
- Lanczos `horizontal_sample`: ~+105M net of inlining. It is f32
  multiply-add plus an f32->u8 `NumCast` with a range check, and `roundf`
  is a libm call (+6M; LLVM `frinta`).

**rayon** (exact 1.196x). 82% in `rayon::slice::sort::recurse`:
- Right tracing loop: 9 instructions vs 8 (no post-indexed
  `ldr [x], #-4`).
- `partition_in_blocks`' cyclic swap: 18-20 vs 10 per trip over 1.6M
  trips:
  - `-(x+1)` is `add; neg` where LLVM has `mvn`; the egraph has no
    `ineg(iadd x, 1) -> bnot x` rule;
  - a shared index replaces pre-indexed `ldrb [x, #1]!`;
  - the incremented IV does not coalesce (`mov; b` on the latch);
  - we count up with `add; cmp` where LLVM counts down with `subs`.
- Insertion sort's `for j in (0..i-1).rev()` with a break: 11 vs 6 per
  trip. It is not rotated (test on top, `b` back), and it indexes with
  `sub; ldr [x, x, lsl #2]` where LLVM uses a `str [x], #-4` pointer and
  a `cbnz` down-counter.

**zstd/ruzstd** (exact 1.265x). The decoder is at parity. The encoder:
- `#[cold] write_bits_64_cold` is inlined into `write_bits_64`, which then
  stays a call from `encode_sequences`/`compress_block` (+39M). LLVM
  inlines the hot wrapper and keeps the cold half out.
- `common_prefix_len`'s `chunks_exact(8)` slice equality becomes `memcmp`
  calls (+18M in musl's byte loop).
- The match generator's `next_sequence` loop.

**tokio** (exact 1.242x). No single hot spot.
- tokio's `WakeList::new()` is `[MaybeUninit::uninit(); 32]`: we zero the
  512 bytes with a `memset` on every semaphore release, `notify_waiters`
  and `close` (+5.75M). LLVM emits nothing for an undef fill.
- Drop glue is left out of line (`drop_glue` +10.7M).
- The scheduler's `catch_unwind` closures and `poll_acquire` split
  differently by inlining.

**ripgrep** (exact 1.114x):
- PikeVM `search_imp` +66M. `mem::swap(curr, next)` of `ActiveStates` is
  24 q-register loads/stores per byte on our side; LLVM spends 25M in
  `memcpy` calls instead, so ~+41M net.
- Teddy `SlimNeon::find` +13.6M, and the `tbl1` stub +3.9M.
- grep-searcher's line handling is split differently by inlining (net
  ~+3M).

**csv** (exact 1.102x). `csv_core::Reader::read_record` +41.8M (79%). In
the per-byte DFA loop and in `scan_and_copy`:
- `input[nin]` is reloaded 2-3 times;
- the invariant `self + 0x10/0x118/0x162` table bases are recomputed
  (`add; ldrb` per lookup);
- `self.line` is reloaded every byte (no noalias between `&mut self` and
  the output slice).
The serde row path is +8.7M net after inlining splits.

**arrow** (exact 1.350x, cycles at parity: memory-bound).
- `sort_to_indices` over `(u32, i64)`: +8.7M net of inlining, plus
  `Ord::cmp` (`cmp.rs:2316`) +15.6M.
- f64 `min`/`max`/`sum` lane aggregates: +12.6M; LLVM pairs the two lanes.
- `cmp::lt` + `collect_bool` and the `LIKE` `BooleanArray` builder: +20M.
- memchr's Rabin-Karp: +7.5M.

## Fix candidates, by reach

1. Inline lowering of the aarch64 stub intrinsics. `tbl1_v16i8` ->
   `swizzle` is a few lines in `lower.rs` next to `neon_pairwise`
   (httparse, ripgrep). The crypto ops need vendored instructions
   (sha2, aes).
2. Byte-loop vectorization of zipped slices (png filters, pixel casts):
   image's 2.4x.
3. Inliner: a `#[cold]` callee should not be inlined into a small hot
   wrapper (ruzstd).
4. An undef array fill should not be zeroed (tokio `WakeList`).
5. Loop shape in multi-exit loops: rotation, pointer IVs, count-down,
   and `ineg(iadd x, 1) -> bnot` (rayon, csv).
6. `roundf` -> `frinta` inline (image).
