# 2026-12-19: `fft_f64` parity, `petgraph_alloc`/`lz4_roundtrip` attribution, placement empty-header fix, `jumpthread` CSR cleanup

## Summary

- **`fft_f64` (`rustfft = "=6.4.1"`, AArch64, 5 rounds)**: **`50.34 -> 25.95 ms` (`1.829x -> 0.996x–1.009x` wall, `1.744x -> 0.996x` ins, `1.785x -> 0.999x–1.009x` cyc, OK)**.
  - **`appbench-ext` 5-workload geomean**: `wall 1.232x -> 1.088x`, `ins 1.273x -> 1.137x`, `cyc 1.204x -> 1.078x`.
- **`petgraph_alloc` attribution**: `PLIRON_XCGU_LEAF=256` cuts `1.429x -> 1.288x` wall (`1.357x -> 1.235x` ins, `1.371x -> 1.220x` cyc) by letting `Edges::next` inline into `dijkstra::with_dynamic_goal` (and `1.336x / 1.261x` at `160`).
- **`lz4_roundtrip` attribution**: `decompress_safe::decompress` has a duplicate `store notrap v180, v142+8` introduced `after sameargs` with no later `dse`, plus an unelided `ubfx` bounds check (`w28 + 2 < 17` after `w4 != 0xf0`) and 208 B of spills.
- **Placement (`b6900217`)**: `layout_cost` (`PLIRON_PLACE_ROT=1`) now skips `empty[b]` blocks and checks `res[header]` (plus skips empty-head rotations); added opt-in `PLIRON_PLACE_IMPUTE=1` for single missing successor counts.
- **`jumpthread` (`5c0b3077`)**: replaced per-query `FxHashSet`/`FxHashMap` in `users`, `reach_avoid`, and `region` with flat CSR `Users`, dense `Vec<u64>` bitset, and generation-stamped `SecondaryMap<Block, u32>`.

## 1. `fft_f64` breakdown (`13c9598f`)

Baseline `NeonRadix4<f64, f64>::perform_fft_immut` had 4 gaps vs LLVM's 82-instruction inner loop:

| Stage | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` | Loop insns |
|---|---:|---:|---:|---:|---:|---:|
| Baseline (`d86627b3`) | 27.52 | 50.34 | `1.829x` | `1.744x` | `1.785x` | ~150+ |
| `+ PLIRON_VEC_FMA=1` | 27.21 | 37.22 | `1.368x` | `1.354x` | `1.340x` | 117 |
| `+ VecFmulElem` / `lower_fmla` `splat(extractlane)` / `insertlane` swap & overwrite | 26.97 | 29.32 | `1.087x` | `1.072x` | `1.089x` | 86 (compute body 49 vs LLVM 63) |
| `+ PLIRON_IVSR_INV=1` | 26.79 | 26.68 | **`0.996x`** | **`0.996x`** | **`0.999x`** | 76 (vs LLVM 82) |

Details:
- `src/simd.rs`: `PLIRON_VEC_FMA=1` keeps `f32`/`f64` `simd_fma` and `relaxed_fma` as vector `llvm.fma` when `!st.borrow().target.is_wasm()` (`pliron-wasm`'s `P::Fma` is scalar-only).
- `vendor/cranelift-codegen/src/isa/aarch64/{inst.isle,inst/mod.rs,inst/emit.rs,lower.isle}`:
  - Added `Inst::VecFmulElem` (`FMUL (by element)` for `.2s`/`.4s`/`.2d`, non-destructive `rd = rn * rm[idx]`) and `lower_fmul` rules for `splat`, `splat(extractlane)` (`$F32X4`/`$F64X2`), and single-lane broadcast `shuffle`.
  - Extended `lower_fmla` to match `splat(extractlane(vec, n))` directly (`$F32X4`/`$F64X2`).
  - Added `insertlane` rules on `$F64X2`: lane swap `v[1], v[0]` lowers to `ext.16b v, v, #8`, and double-overwrite drops the zero-vector `mov.16b` init (`mov.d v[1], v[0]`).
- `pliron-clif-opt/src/ivsr.rs`: `PLIRON_IVSR_INV=1` extends `ivsr` to multi-term loop-invariant bases and power-of-two strides with a 16-byte offset pair (restricted to memory-address `iadd`s).
- Tests: `pliron-clif-opt/tests/aarch64_vec_fft.rs` (4/4), `--test ivsr` (9/9).

## 2. `petgraph_alloc` findings (open follow-ups)

- `PLIRON_XCGU_LEAF` sweep (all `PLIRON_VEC_FMA=1 PLIRON_IVSR_INV=1`, `chk: OK`):
  - Default (`128`): `1.429x` wall / `1.357x` ins / `1.371x` cyc (`Edges::next` and `NodeIndices::next` both `reject (external (no body in this CGU))`).
  - `160`: `1.336x` wall / `1.261x` ins / `1.346x` cyc.
  - `192`: `1.338x` wall / `1.240x` ins / `1.238x` cyc.
  - `224`: `1.354x` wall / `1.258x` ins / `1.343x` cyc.
  - `256`: `1.288x` wall / `1.235x` ins / `1.220x` cyc (`Edges::next` disappears from `dijkstra`).
  - `PLIRON_XCGU_SIZE=500 PLIRON_INLINE_GROWTH=4000`: `1.287x` wall / `1.220x` ins / `1.240x` cyc (`dijkstra` `BinaryHeap::push` hit `growth=1280`, `grown=1144`).
- Disassembly of `dijkstra::with_dynamic_goal` (`XCGU_SIZE=500`):
  - `foldhash` hashing of `u32` `NodeIndex` emits a 13-insn 128-bit shift plus a dead duplicate `umulh x14, x11, x12; umulh x11, x11, x12`.
  - `BinaryHeap::sift_up` emits `mul x7, x0, x27` (`x27 = 8` hoisted) plus three consecutive `cmp w24, w7` (`b.eq`, `b.lo`, `b.hi` with `b.eq`/`b.hi` sharing a target).
  - `with_dfs` (`toposort`) still calls `NodeIndices::next`, `IntoNeighbors::neighbors`, and `Visitable::reset_map` (`[sp]=124` vs LLVM `[sp]=40`).

## 3. `lz4_roundtrip` findings (open follow-ups)

- `lz4_flex::block::decompress_safe::decompress` (`4640 B`, `1151 ins`, `[sp]=149`, `spills=208`):
  - Fast-path 16-byte copy emits `ldur x6; str x6; ldur x6; str x6; str x6` — duplicate `store notrap v180, v142+8` first appears `after sameargs` with no `dse` pass after line 6658.
  - `ubfx x28, x19, #4, #4; add w4, w28, #2; cmp w4, #17; b.hs` is unelided despite `and w4, w19, #0xf0; cmp w4, #0xf0; b.eq` earlier in the block.
  - `compress_internal` sizes are already close to LLVM (`HashTable4K`: `2048 vs 1984 B`, `HashTable4KU16`: `2016 vs 1984 B`).

## 4. Open queue

- Flip `PLIRON_VEC_FMA` and `PLIRON_IVSR_INV` default-on in `pliron-cfg/src/lib.rs` once `big-vps` x86-64 8-app check confirms no regressions.
- Measure `PLIRON_PLACE_ROT=1` (with empty-header fix) and `PLIRON_PLACE_IMPUTE=1` on `big-vps` x86-64 `callgrind` (`pulldown-cmark`, `rust-json`, `rust-html-rewriter`, `regex`).
- Follow up on `petgraph_alloc` (`foldhash` duplicate `umulh`, `sift_up` triple `cmp` / hoisted `x27=8`, `XCGU_LEAF`) and `lz4_roundtrip` (duplicate store after `sameargs`, `ubfx` range check).
- Execute bulk arena conversion once `origin/haydenflinner/big-ideas-investigation`'s `d67bd99e` (`docs/arena-conversion-guide.md`, `arena_scratch_lint.rs`) merges onto `main`.
