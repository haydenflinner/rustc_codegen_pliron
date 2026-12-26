# x86-64: `horizontal_sample` IV strength reduction & SSE accumulator tie (`-22.65M` x2, `image 1.1415x`)

Date: 2026-12-26
Host: `big-vps` (`x86_64-unknown-linux-gnu`), exact callgrind (`--dump-instr=yes --dump-line=yes`)

## Summary

Two general, verified, default-on fixes landed on `main`, cutting `image` x86-64 from **`407.47M` (`1.1741x`)** down to **`396.15M` (`1.1415x` `x2 - x1`; `1.1338x` `x2`)** — **`-86.47M`/iter** from `482.62M` (`1.3907x`) at `d0752623`:

1. **`PLIRON_IVSTEP_DERIVED`** (`6dcc87de`, flipped default-on in `pliron-cfg/src/lib.rs`, `pliron-clif-opt/src/ivscale.rs::run_derived`):
   Exact wrapping-induction pass (linear in loops/insts) for loop parameters derived from a constant-step counter `i`:
   - **Rule A (shift-derived)**: `j: Ti` initialized to `i0 << k` and stepped on every backedge as `ishl(i + c, k)` becomes `j + (c << k)` (mod `2^W`) when every `ishl` dies.
   - **Rule B (narrowed-offset lockstep)**: `j: Tj` (`Tj.bits() < Ti.bits()`) initialized to `ireduce.Tj(i0) + B` and stepped on every backedge as `ireduce.Tj(i) + B + c` (or `ireduce.Tj(i + c) + B`) with `c` matching `i`'s step on that latch replaces the backedge def in place with `j + c` (mod `2^Tj.bits()`), even when bounds checks or cold exits also read it.
   - **Dead-root cleanup**: deletes dead `ireduce`/`iadd`/`ishl` chains and removes any counter header param whose only remaining uses are its own `iadd(i, c)` backedge cycle.
   - **Impact (`image`, `x2`)**: **`-14,269,064` (`-7,133,454`/iter)** — `horizontal_sample` **`-10,214,720`** (predicted `3 × 3,404,160 = -10,212,480`), `resize` **`-4,052,188`**.

2. **`PLIRON_X64_TWOADDR_ACCUM`** (`eec665eb`, flipped default-on in `pliron-cfg/src/lib.rs`, `vendor/cranelift-codegen/src/isa/x64/lower.{isle,/isle.rs}`, keyed in `stepcache.rs::VENDOR_KNOBS`):
   Under non-AVX 2-address SSE, `pliron_tie_accum_rhs(cur_inst, x, y)` binds `i @ (fadd/fmul ...)` directly (so it works even when Cranelift sinks `fadd` into its consumers) and fires `rule 5` (swap) / `rule 4` (keep-lhs) so a loop-header accumulator param stays in the tied destination register when the result feeds that param slot on a short backedge path and no later/reachable use reads the param before `hdr` redefines it (handles both single-use accumulators and sibling-arm-cloned `egraph` elaborations).
   - **Root cause**: `horizontal_sample` had `v1722 = fadd v1721, v2005` (`mulps` result on LHS, accumulator param `v2005` on RHS), emitting `addps %xmm1, %xmm0; movdqa %xmm0, %xmm1`; and in Cranelift's egraph, canonicalizing `fadd(prod, acc)` to `fadd(acc, prod)` caused `pliron_tie_rhs` to swap it back out when `cur_inst()` was `jump`.
   - **Impact (`image`, `x2`)**: **`-8,383,208` (`-4,191,610`/iter)** — `resize` **`-4,037,396`**, `horizontal_sample` **`-3,418,492`** (predicted `1 × 3,404,160 = -3,404,160`), `filter_symmetric_row` **`-466,560`**, `filter_symmetric_column` **`-460,800`**.

Combined gain is purely additive to the exact instruction: `-7,133,454 + -4,191,610 = -11,325,064` per iter (**`-22,652,413` x2**).

## Exact callgrind results (`big-vps`, checksums identical)

### `image`

| variant | `x1` | `x2` | `x2 - x1` | `Δ per iter` | vs LLVM (`347.04M`) |
|---|---:|---:|---:|---:|---|
| `hs_off` (`2625a973`) | `426,507,759` | `833,978,376` | `407,470,617` | — | `1.1741x` |
| `hs_iv` (`PLIRON_IVSTEP_DERIVED=1`) | `419,372,149` | `819,709,312` | `400,337,163` | `-7,133,454` | `1.1536x` |
| `hs_acc` (`PLIRON_X64_TWOADDR_ACCUM=1`) | `422,316,161` | `825,595,168` | `403,279,007` | `-4,191,610` | `1.1621x` |
| `hs_both` (both) | **`415,180,410`** | **`811,325,963`** | **`396,145,553`** | **`-11,325,064`** | **`1.1415x`** |

Checksums: `x1 = 15946090539388248694`, `x2 = 13983184774028956504` across all 8 runs.

### 6-crate flatness sweep (`x1`)

| crate | `hs_off` | `hs_both` | `delta` | `chk` |
|---|---:|---:|---:|---|
| `ripgrep` | `666,467,121` | `666,467,680` | `+559` | OK |
| `zstd` | `604,450,254` | `604,450,228` | `-26` | OK |
| `csv` | `847,017,320` | `847,084,358` | `+67,038` (`popular_csv::main`, +0.008%) | OK |
| `httparse` | `126,810,159` | `126,810,176` | `+17` | OK |
| `rayon` | `95,715,529` | `95,715,233` | `-296` | OK |
| `blake3` | `105,997,659` | `105,997,683` | `+24` | OK |

Zero hot regressions across all 7 crates.

## Cross-crate split-branch (`jmp` after `jcc`) audit & `PLIRON_PLACE_ROT` / `PLIRON_ARGTAIL` measurements

Scanning all 10 popular crates for backward `jmp` (`< 0x200` B, `>= 50k` hits) preceded by a `jcc` within 8 instructions found **`40,991,917`** total hits:
- `image`: `9.91M` (`CicpRgb` `3.84M`, `horizontal_sample` `3.40M`, `fdeflate::Compressor` `0.72M`/`0.37M`, `make_arena` `0.62M`, `png::filter::filter` `0.36M`)
- `csv`: `9.69M` (`read_record` `3.01M`, `from_utf8` `2.94M`, `Row::visit_map` `0.51M`)
- `ripgrep`: `6.10M` (`pikevm` `3.78M`/`1.62M`)
- `zstd`: `4.48M` (`MatchGenerator` `3.90M`)
- `arrow`: `4.10M` (`searcher_kind_avx2` `2.79M`)
- `rayon`: `3.25M` (`sort::recurse` `1.52M`/`0.15M`, `insertion_sort_shift_left` `1.20M`)
- `httparse`: `2.16M` (`parse_headers_iter_uninit` `0.88M`/`0.56M`)
- `tokio`: `1.30M`

Tested existing knobs on `big-vps` (exact callgrind, pre-flip dylib):
- **`PLIRON_ARGTAIL=1`**: `image` `841.25M -> 846.42M` x2 (`+5.17M` worse) — leave off.
- **`PLIRON_PLACE_ROT=1`** (currently PGO-only in `placement.rs`):
  - `rayon`: `x2 - x1` **`65,937,911 -> 65,017,406` (`-920,505`/iter, `-1.40%`)** (`sort::recurse -1.84M` x2)
  - `zstd`: `x1` **`607,003,978 -> 606,639,908` (`-364,070`)**
  - `csv`: `x1` `849,630,016 -> 849,766,093` (`+136,077`)
  - `image`: `x2` `841,250,276 -> 842,560,025` (`+1,309,749`, `+655,977`/iter): `filter_symmetric_row -311k`, `png::filter_internal -172k`, **but** `horizontal_sample +1,101,500` (exact 1 entry `jmp`/pixel on `enumerate.rs:82`) and `resize +691,200` (exact 1 entry `jmp`/output pixel). Static `W_BACK=124 / W_NOT_BACK=4` mis-rotates outer/low-trip loops, so `PLIRON_PLACE_ROT` stays PGO-only; a targeted latch-only rotation rule (e.g. rotating only a single-pred pure-step latch block before its header) remains an open cross-crate opportunity.

## Tests

- `pliron-clif-opt/tests/ivstep_derived.rs`: 3/3 passed (both shift-derived and narrowed-offset rewrites + dead-root removal + verifier; negative mismatched-entry test; negative live-shift-result test).
- `pliron-clif-opt/tests/x64_twoaddr_accum.rs`: passed on `big-vps` x86-64 Linux (bidirectional `=0` asserts `movdqa >= 1` in loop, `=1` asserts `movdqa == 0` in loop under egraph-cloned sibling exit/latch shape).
