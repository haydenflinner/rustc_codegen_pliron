# 2026-12-20 — `wasmbench` `k_matmul_prep` (`PLIRON_BITCAST_FOLD`) & `wpeep` Double-`i32.and`

Baseline measured at `9de07af0` (`target/debug/librustc_codegen_pliron.dylib`,
`2026-12-20` debug build, `wasm-bench` vs LLVM 23.1.8 `98,561 B`):
`111,239 B` (`1.129×`).

## 1. Root Cause in `k_matmul_prep` (`1,255 B` vs LLVM `237 B`)

A normalized symbol diff showed `k_matmul_prep` was inflated `+1,018 B` by **3
identical `i32.const 1; br_if 0`** constant-true branches guarding ~153 lines
each (~459 of 565 lines, ~81% of the function) of dead `RawVec` zero-fill loops
(`vec![0.0; N]` -> `SpecFromElem` checks `0.0f64.to_bits() == 0`).

Final CLIF showed:
```
v10 = f64const 0.0
v11 = bitcast.i64 v10
v12 = iconst.i64 0
v13 = icmp eq v11, v12
brif v13, block17, block16
```
`jumpthread::eval` did not constant-fold scalar `bitcast` of `f32const`/
`f64const` to integer bits, so all 3 dead `alloc_zeroed = false` arms survived
the entire CLIF pipeline (and loop unrolling).

## 2. Changes

- **Default-off `PLIRON_BITCAST_FOLD=1`** (`pliron-clif-opt/src/jumpthread.rs`):
  constant-folds scalar `InstructionData::LoadNoOffset { opcode: Opcode::Bitcast }`
  of `f32const`/`f64const` to exact `u64::from(imm.bits())` / `imm.bits()`
  (preserves `-0.0` sign bit and NaN payloads). Reads
  `pliron_cfg::env_is("PLIRON_BITCAST_FOLD", "1")` directly (not `LazyLock`)
  so `stepcache` records the env read per function.
  - Regression tests: `pliron-clif-opt/tests/bitcast_fold.rs` (`3/3` passed,
    differentially checked via `clif-check` interpreter).
- **`wpeep` double-`i32.and` mask-subset fold** (`pliron-wasm/src/lib.rs`):
  folds `i32.const M1; i32.and; i32.const M2; i32.and` to keep the tighter mask
  when `(M1 & M2) == M2` or `(M1 & M2) == M1` (with `prel` guard). Eliminates
  all `15` `and 255; and 1` sites and `1` `and 1; and 1` site in
  `wasmbench.wasm`.
  - Unit tests: `cargo test -p pliron-wasm --lib` (`97/97` passed).

## 3. Results (`wasmbench.wasm`, `bench/wasm/run.mjs --perturb=8`)

| build | `wasmbench.wasm` | vs LLVM (`98,561 B`) | `k_matmul_prep` | geomean (`--perturb=8`) |
|---|---:|---:|---:|---:|
| `9de07af0` baseline | `111,239 B` | `1.129×` | `1,255 B` | `0.930×` |
| + `wpeep` double-`i32.and` | `111,176 B` (`−63 B`) | `1.128×` | — | `0.934×` |
| + `PLIRON_BITCAST_FOLD=1` | **`110,290 B` (`−949 B`)** | **`1.119×`** | **`357 B` (`−898 B`)** | **`0.932×`** |

`i32.const 1; br_if` sites dropped `5 -> 2` (remaining: `sieve::u128work` and
`dlmalloc::add_segment`, both ~20 B); `and 255; and 1` dropped `15 -> 0`.

Note: during measurement, using `LazyLock<bool>` inside `jumpthread::eval`
caused `stepcache` to miss recording `PLIRON_BITCAST_FOLD` on subsequent
functions (`111,176 B` vs `110,290 B` with `PLIRON_STEPCACHE=0`). Switching to
direct `pliron_cfg::env_is(...)` fixed it (`110,290 B` with default
`PLIRON_STEPCACHE=1`).
