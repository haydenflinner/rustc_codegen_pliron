# 2026-12-21 — `wasmbench` `PLIRON_TAILMERGE_STORE` & `wpeep` Dead Low-Bit Masks

Baseline measured at `bc329adb` (`target/debug/librustc_codegen_pliron.dylib`,
`2026-12-21` debug build, `wasm-bench` vs LLVM 23.1.8 `98,561 B`):
`110,290 B` (`1.119×`).

## 1. Changes

- **Default-off `PLIRON_TAILMERGE_STORE=1`** (`pliron-clif-opt/src/tailmerge.rs`,
  `tailmerge_late` in `pliron-clif-opt/src/pipeline.rs`):
  allows `tailmerge` to merge small (≤8 insts) identical `store; jump exit`
  blocks whose successor returns (`!can_trap && !is_call && !other_side_effects`,
  defs local to the block), and runs a late pass before `tailmergep` when
  enabled. Reads `pliron_cfg::env_is("PLIRON_TAILMERGE_STORE", "1")` directly
  so `stepcache` records the env read per function.
  - Regression tests: `pliron-clif-opt/tests/tailmerge_store.rs` (`2/2` passed,
    differentially checked via `clif-check` interpreter).
- **`wpeep` dead low-bit mask folds** (`pliron-wasm/src/lib.rs`):
  - `v & 0xff; i32.store8` → `i32.store8`, `v & 0xffff; i32.store16` →
    `i32.store16` (preserving `align`/`offset`, `prel`-guarded).
  - Modular quintuple: `((a op (b & M)) & M)` → `((a op b) & M)` for
    `M ∈ {0xff, 0xffff}` and `op ∈ {add, sub, mul, and, or, xor}`
    (`prel`-guarded).
  - Unit tests: `cargo test -p pliron-wasm --lib` (`97/97` passed).

## 2. Results (`wasmbench.wasm`, `bench/wasm/run.mjs --perturb=8`)

| build | `wasmbench.wasm` | vs LLVM (`98,561 B`) | geomean (`--perturb=8`) |
|---|---:|---:|---:|
| `bc329adb` baseline | `110,290 B` | `1.119×` | `0.932×` |
| + `PLIRON_TAILMERGE_STORE=1` | `109,963 B` (`−327 B`) | `1.116×` | `0.933×` |
| + `wpeep` dead low-bit masks | **`109,905 B` (`−385 B`)** | **`1.115×`** | — |

Per-function `PLIRON_TAILMERGE_STORE=1` deltas (`110,290 -> 109,963 B`):
- `grisu::format_exact_opt`: `1,948 -> 1,835 B` (**−113 B**; `sret-None` `12 -> 2`)
- `grisu::format_shortest_opt`: `2,496 -> 2,438 B` (**−58 B**; `sret-None` `8 -> 1`)
- `dragon::div_2pow10`: `923 -> 878 B` (**−45 B**)
- `wasmbench::tokenize::run`: `1,032 -> 991 B` (**−41 B**; runtime flat `−31.3%` vs `−31.4%`)
- `RawVecInner::finish_grow`: `197 -> 171 B` (**−26 B**)
- `RawVecInner::grow_amortized` (×2): **−15 B**
- `core::fmt::write` / `write_formatted_parts`: **−14 B**
- `slice_index_fail`: **−9 B**
- `ipnsort` / `heapsort`: **−8 B**
- `dlmalloc::{dispose,free}`: `+2 B`

Session trajectory on `wasmbench.wasm`: `112,482 -> 109,905 B` (**−2,577 B**,
`1.142× -> 1.115×` LLVM) while holding 16-kernel geomean around **`0.932×`**.

## 3. Next Pivot

The remaining `+11,344 B` gap in `wasmbench.wasm` is now dominated by higher-level
inlining/outlining decisions (`grisu` `round_and_weed`, `bignum`, `dragon`,
`core::fmt`, `hashmap`, `strwork`) rather than peephole/folding bugs. After
verifying and flipping `PLIRON_TAILMERGE_STORE`, pivot to the
`PLIRON_BCHECK_SCEV` profitability gate.
