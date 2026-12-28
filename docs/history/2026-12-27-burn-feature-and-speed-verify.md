# Burn `cpu-pliron` Feature Wiring & Latest-Master Speed Verification (`6b36cf88`)

**Date:** 2026-12-27
**Host:** Apple M3 Max (aarch64, macOS, 36 GB RAM)
**Pinned revisions:**
- `rustc_codegen_pliron`: `6b36cf88` (includes `1d762e9a` `PLIRON_VSELECT_MASK` + `PLIRON_SLP_FPROMOTE`, `f2148ecd` pure-Rust `jitload`, `6cc0a140` `pliron 0.20.0`, `20bc3884` `PLIRON_A64_FMLA16`, `afff5c67` `OMIT_EH` + `A64_LEAF_NOFP`)
- `burn`: `d81fd7b09` + [`docs/cubecl-burn/latest/burn.patch`](../cubecl-burn/latest/burn.patch)
- `cubecl`: `ffcd704b8` + [`docs/cubecl-burn/latest/cubecl.patch`](../cubecl-burn/latest/cubecl.patch)
- `cubek`: `b5c1f785` + [`docs/cubecl-burn/latest/cubek.patch`](../cubecl-burn/latest/cubek.patch)

## 1. User-Facing Zero-LLVM Feature Wiring (`cpu-pliron`)

Previously, building Burn with `features = ["cpu"]` pulled `llvm-sys` and `tracel-llvm-bundler` transitively because `cubecl/default` forwarded `cubecl-cpu?/default` (which enabled `llvm`). Building zero-LLVM required disabling default features across the graph.

### Feature Topology (Zero `.rs` Edits, 100% Backward Compatible)

| Crate | Zero-LLVM feature | Dual LLVM + CLIF feature | Notes |
|---|---|---|---|
| `cubecl-cpu` | `--no-default-features --features pliron` | `default` (`["pliron", "llvm"]`) | Keeps `cargo test -p cubecl-cpu` dual-mode for A/B testing |
| `cubecl` | `cpu` (`["cubecl-cpu", "cubecl-cpu/pliron"]`) | `cpu-llvm` (`["cpu", "cubecl-cpu/llvm"]`) | `default` no longer forwards `cubecl-cpu?/default` (only `std` / `persistence`); all 14 `#[cfg(feature = "cpu")]` in `cubecl/src/` work unchanged |
| `throughput` (example) | `cpu-pliron` (`["cubecl/cpu"]`) | `cpu` (`["cubecl/cpu-llvm"]`) | Keeps `harness/cubecl_bench.py` A/B benchmarking intact |
| `burn-backend`, `burn-cubecl`, `burn-dispatch`, `burn-tensor`, `burn-core` | `cpu` (`cubecl-cpu` on `burn-backend`) | `cpu-llvm` (`cubecl-cpu-llvm` on `burn-backend`) | All existing `#[cfg(feature = "cpu")]` in Burn work with zero `.rs` edits |
| `burn-cpu` | `default` (zero LLVM) | `llvm` | Matches `cubecl/cpu` |
| **`burn` (top-level user crate)** | **`cpu-pliron`** | **`cpu`** (alias `cpu-llvm`) | `burn = { features = ["cpu-pliron"] }` works with `default-features = true`, zero env vars, zero LLVM crates/symbols; `features = ["cpu"]` remains 100% backward compatible |
| `burn-backend-tests` | `cpu` (alias `cpu-pliron`) | `cpu-llvm` | Zero-LLVM by default; `cpu-llvm` for LLVM control comparisons |

### Verification Matrix

All 11 `cargo tree -i llvm-sys` (and `tracel-llvm-bundler`) checks resolved as expected:

| Command | `llvm-sys` in graph? | Verified |
|---|---|---|
| `burn --features cpu-pliron` (default features ON) | **No** | `cargo tree` empty |
| `burn --features cpu-pliron,fusion,train,vision,linalg,signal` (default features ON) | **No** | `cargo tree` empty (also `tracel-llvm-bundler` empty) |
| `burn --features cpu` (default features ON) | Yes (`v231.0.1`) | Backward-compatible dual mode |
| `burn-cpu` (default features ON) | **No** | `55 MB` test binary, `0` LLVM symbols in `nm -u`, macOS system libs only in `otool -L` |
| `burn-cpu --features llvm` | Yes (`v231.0.1`) | Dual mode |
| `burn-backend-tests --features cpu-pliron,fusion` (default features ON) | **No** | Built & ran `--test execution_mode` **without** `CUBECL_PLIRON_CLIF=1`: **7/7 passed**, `0` LLVM symbols in `nm -u`, system libs only in `otool -L`, `CUBECL_PLIRON_LOG=1` confirmed 100% `path=clif` with `9–30 µs` Mach-O `jitload` |
| `burn-backend-tests --features cpu-llvm,fusion` | Yes (`v231.0.1`) | Dual mode |
| `cubecl-cpu --no-default-features --features pliron` | **No** | `cargo tree` empty |
| `cubecl-cpu` (default) | Yes (`v231.0.1`) | Dual mode |
| `throughput --no-default-features --features cpu-pliron` | **No** | `cargo tree` empty |
| `throughput --no-default-features --features cpu` | Yes (`v231.0.1`) | Dual mode |

Additional check: `cargo check --release -p burn --features cpu-pliron,fusion,optim,autodiff` passed cleanly with zero errors.
Note: `burn-cpu`'s own unit test `should_support_dtypes` currently fails on line 58 (`assert!(!B::supports_dtype(&device, DType::BF16))`) on both LLVM and pliron because upstream `cubecl-cpu/src/runtime.rs:56` now registers `ElemType::Float(FloatKind::BF16)` while `burn-cpu/src/lib.rs:58` still carries the pre-BF16 assertion (upstream Burn drift, unrelated to pliron).

---

## 2. Speed Verification on Latest Upstream Master (`6b36cf88` vs `01e5a53a`)

Measured via `harness/cubecl_bench.py --cubecl ~/code/cubecl-latest --reps 3 --cubek-samples 5` (3 interleaved LLVM/CLIF repetitions, load `18.4 → 9.5`) and scored by `harness/cubecl_card.py`.

### Parity Card Progression (Latest Upstream `cubecl ffcd704b8` + `cubek b5c1f785`)

| Snapshot | SPD (36 rows) | SPD (30 non-f16/bf16-tile-GEMM rows) | CMP (405 kernels) | COR | MEM (9 runs) | Overall | Obj Size |
|---|---:|---:|---:|---:|---:|---:|---:|
| Dec 26 pre-`FMLA16`/`jit_obj` | 83 (`1.274×`) | — | 150 (`0.328×`) | 100 | 101 (`0.993×`) | **106** | `1.371×` |
| Dec 27 `01e5a53a` (pre-`VSELECT_MASK`/`jitload`) | 86 (`1.211×`) | — (`0.993×` on 25 steady) | 150 (`0.277×`) | 100 | 101 (`0.988×`) | **107** | `1.085×` |
| **Dec 27 `6b36cf88` (`+VSELECT_MASK +SLP_FPROMOTE +jitload +pliron 0.20`)** | **90 (`1.142×`)** | **98 (`1.023×`)** | **150 (`0.273×`)** | **100** | **102 (`0.976×`)** | **109** | **`1.082×`** |

### Headline Findings

1. **`PLIRON_VSELECT_MASK` (`1d762e9a`) completely closed Genus 1 (`checked_io` whole-tensor `reduce`):**
   - `reduce: Sum, a whole tensor (1x16777216)` f32: **`3.492× → 1.024×`** (`166.0 → 703.7 1/s`, **4.24× faster**; down from `9.345×` originally).
   - `reduce: Sum, a whole tensor (1x16777216)` f16: **`4.924× → 0.822×`** (`161.3 → 1,249.6 1/s`, **7.75× faster**, now **1.22× faster than LLVM**).
   - **All 10 `cubek reduce` rows geomean: `0.950×` (5% faster than LLVM overall).**
2. **Honest finding on Genus 2 (`tile-DSL` `CpuGemm` f16/bf16, 6 rows):**
   - `PLIRON_SLP_FPROMOTE` (`1d762e9a`) did **not** move the 6 latest-upstream `tile-DSL` `CpuGemm` f16/bf16 rows:
     - `f16`: `1.917×`, `1.931×`, `2.005×` (vs `1.917×`, `1.927×`, `1.994×` at `01e5a53a`)
     - `bf16`: `1.973×`, `1.991×`, `2.048×` (vs `1.955×`, `1.971×`, `2.079×` at `01e5a53a`)
   - All 3 `f32` `CpuGemm` rows remain at parity (`1.021×–1.045×`, geomean `1.035×`).
   - Across the **30 non-f16/bf16-tile-GEMM rows**, geomean is **`1.023×`** (overall card equivalent **113**). Those 6 f16/bf16 `tile-DSL` rows are now the **sole** major remaining throughput gap on latest upstream master.
3. **JIT compile latency (`CMP 150`) hit `0 / 405` slower kernels:**
   - Per-kernel total geomean: **`0.273×` (3.67× faster than LLVM)**; median **`1.53 ms` vs `6.51 ms`** (4.25× faster); sum **`0.914 s` vs `2.927 s`**.
   - **Kernels where CLIF is slower than LLVM: `0 / 405`** (down from `1/405` at `01e5a53a` and `11/348` in October).
   - Pure-Rust `jitload` load latency: **`20.0 µs` median** vs `62.5 µs` ORC (and `~242 µs` pre-`lower_to_jit_object`).
   - Cold first-kernel compile: **`0.550×` geomean** (`32.96 ms` vs `57.75 ms` median, 1.82× faster).
4. **Memory (`MEM 102`, `0.976×` geomean — lower on 9/9 runs):**
   - `compute_direct` (compile-dominated): **`62.3 MiB` CLIF vs `70.3 MiB` LLVM (`0.887×`, -11.3%)**.
   - `cubecl-cpu f32 tests` (1 thread, 325 kernels): **`1,110.4 MiB` vs `1,167.4 MiB` (`0.951×`, -57 MiB)** — skipping LLVM ORC session initialization saves ~57 MiB even inside a dual-capable binary.
5. **Object size: `1.082×` geomean** (`368.2 KB` vs `324.6 KB`, median `752 B` vs `720 B`, **`167/405 = 41.2%`** strictly `<=` LLVM).

### Full 36-Row Throughput Comparison (`01e5a53a` → `6b36cf88`, `< 1.0` = CLIF Faster)

| Group | Row | `01e5a53a` | `6b36cf88` | LLVM Rate | CLIF Rate |
|---|---|---:|---:|---:|---:|
| `compute_direct` | `f32` | `1.069×` | **`0.993×`** | `769.7 GOPS/s` | `774.9 GOPS/s` |
| `compute_direct` | `f16` | `0.983×` | **`1.000×`** | `1,539.4 GOPS/s` | `1,539.4 GOPS/s` |
| `compute_direct` | `bf16` | `1.069×` | `1.013×` | `769.7 GOPS/s` | `759.5 GOPS/s` |
| `memory` | `copy 1 GiB` | `1.015×` | `1.020×` | `217.6 GB/s` | `213.4 GB/s` |
| `memory` | `read 512 MiB` | `1.008×` | **`1.000×`** | `124.6 GB/s` | `124.5 GB/s` |
| `memory` | `write 512 MiB` | `0.891×` | `1.019×` | `124.9 GB/s` | `122.6 GB/s` |
| `reduce` (10 rows, **gm `0.950×`**) | `axis=2 f32` | `1.006×` | **`0.931×`** | `73.1 1/s` | `78.5 1/s` |
| `reduce` | `many short rows f32` | `0.531×` | **`0.907×`** | `657.5 1/s` | `724.6 1/s` |
| `reduce` | `few long rows f32` | `0.977×` | `1.008×` | `1,898.7 1/s` | `1,884.1 1/s` |
| `reduce` | `strided rows f32` | `0.939×` | `1.110×` | `156.5 1/s` | `141.0 1/s` |
| `reduce` | **`whole tensor 1x16M f32`** | `3.492×` | **`1.024×`** | `720.5 1/s` | `703.7 1/s` |
| `reduce` | `axis=2 f16` | `1.019×` | `1.041×` | `80.9 1/s` | `77.7 1/s` |
| `reduce` | `many short rows f16` | `1.003×` | **`0.946×`** | `1,466.0 1/s` | `1,548.9 1/s` |
| `reduce` | `few long rows f16` | `0.998×` | **`0.763×`** | `4,480.1 1/s` | `5,870.8 1/s` |
| `reduce` | `strided rows f16` | `0.548×` | **`1.000×`** | `292.1 1/s` | `292.1 1/s` |
| `reduce` | **`whole tensor 1x16M f16`** | `4.924×` | **`0.822×`** | `1,027.2 1/s` | `1,249.6 1/s` |
| `gemm_cpu` (`f32` gm `1.035×`) | `Square 1024³ f32` | `1.086×` | `1.040×` | `27.27 1/s` | `26.23 1/s` |
| `gemm_cpu` | `Rect 512³ f32` | `1.041×` | `1.045×` | `488.8 1/s` | `467.5 1/s` |
| `gemm_cpu` | `Square 1536³ f32` | `1.017×` | `1.021×` | `17.52 1/s` | `17.15 1/s` |
| `gemm_cpu` (`f16/bf16` gm `1.977×`) | `Square 1024³ f16` | `1.927×` | `1.917×` | `49.02 1/s` | `25.56 1/s` |
| `gemm_cpu` | `Square 1024³ bf16` | `1.955×` | `1.973×` | `49.73 1/s` | `25.21 1/s` |
| `gemm_cpu` | `Rect 512³ f16` | `1.917×` | `1.931×` | `771.0 1/s` | `399.2 1/s` |
| `gemm_cpu` | `Rect 512³ bf16` | `1.971×` | `1.991×` | `772.2 1/s` | `387.9 1/s` |
| `gemm_cpu` | `Square 1536³ f16` | `1.994×` | `2.005×` | `27.74 1/s` | `13.83 1/s` |
| `gemm_cpu` | `Square 1536³ bf16` | `2.079×` | `2.048×` | `27.48 1/s` | `13.42 1/s` |
| `contiguous` (1 row) | `4D swap (1,2)+(2,3)` | `1.089×` | `1.201×` | `78.27 1/s` | `65.17 1/s` |
| `pool` (10 rows, gm `1.090×`) | `max_pool2d_forward_resnet_init` | `0.994×` | **`0.976×`** | `24.65 1/s` | `25.26 1/s` |
| `pool` | `max_pool2d_backward_resnet_init` | `1.055×` | `1.021×` | `45.97 1/s` | `45.02 1/s` |
| `pool` | `max_pool2d_forward_deep` | `0.909×` | `1.113×` | `132.1 1/s` | `118.8 1/s` |
| `pool` | `max_pool2d_backward_deep` | `1.115×` | `1.037×` | `267.5 1/s` | `258.1 1/s` |
| `pool` | `avg_pool2d_forward` | `1.025×` | **`0.931×`** | `177.1 1/s` | `190.2 1/s` |
| `pool` | `avg_pool2d_backward` | `1.122×` | `1.072×` | `156.5 1/s` | `146.0 1/s` |
| `pool` | `adaptive_avg_pool2d_fwd_global` | `1.099×` | **`0.920×`** | `63.36 1/s` | `68.89 1/s` |
| `pool` | `adaptive_avg_pool2d_bwd_global` | `1.333×` | `1.406×` | `126.9 1/s` | `90.23 1/s` |
| `pool` | `adaptive_avg_pool2d_fwd_reduce` | `1.358×` | `1.405×` | `566.3 1/s` | `402.9 1/s` |
| `pool` | `adaptive_avg_pool2d_bwd_reduce` | `1.130×` | `1.130×` | `737.5 1/s` | `652.7 1/s` |

## 3. Clean-Sweep Re-Verification at `84d0614f` (`PLIRON_ALIGN16_LOCAL_A64` Default-On)

Measured on `84d0614f` with zero env flags (`harness/cubecl_bench.py --cubecl ~/code/cubecl-latest --reps 3 --cubek-samples 5 --tag align16-default`, load `31.1 → 19.4`):

| Metric | `01e5a53a` | `6b36cf88` | **`84d0614f` (default-on)** |
|---|---:|---:|---:|
| **Overall card** | `107` | `109` | **`111`** |
| **SPD (36 rows)** | `86` (`1.211×`) | `90` (`1.142×`) | **`97` (`1.044×`)** |
| — `gemm_cpu` (all 9 rows) | `1.59×` | `1.594×` | **`0.981×`** (`f16`: `0.870×`/`0.923×`/`0.924×`; `bf16`: `0.994×`/`1.019×`/`1.014×`; `f32`: `1.021×–1.051×`) |
| — `reduce` (all 10 rows) | `1.19×` | `0.950×` | **`0.989×`** (`whole tensor f16`: `0.939×`, `f32`: `1.044×`; `many short rows f16`: `0.621×`) |
| — `memory` (3 rows) | `0.970×` | `1.013×` | **`0.993×`** |
| — `compute_direct` (3 rows) | `1.039×` | `1.002×` | `1.048×` |
| — `contiguous` (1 row) | `1.089×` | `1.201×` | `1.050×` |
| — `pool` (10 rows) | `1.106×` | `1.090×` | `1.184×` (`max_pool2d` resnet `0.972×`/`0.988×`; `adaptive_avg` `1.11×–1.50×`) |
| **CMP (405 kernels)** | `150` (`0.277×`) | `150` (`0.273×`) | **`150` (`0.280×`, 3.57× faster; `18.0 µs` `jitload` vs `64.0 µs` ORC; cold `0.537×`)** |
| **MEM (9 runs)** | `101` (`0.988×`) | `102` (`0.976×`) | **`103` (`0.965×`, lower on 9/9 runs; `compute_direct` `0.879×`, `reduce` `0.911×`)** |
| **Object size (405 kernels)** | `1.085×` | `1.082×` | **`1.078×`** (`364.7 vs 324.6 KB`, `169/405 = 41.7%` `<=` LLVM) |
| **Correctness (`COR 100`)** | 4,433 pass | — | **`cubecl-cpu` 1,503/1,503 + zero-LLVM `burn-backend-tests --features cpu-pliron,fusion` 2,930/2,930** non-upstream (`0` pliron-only failures, `1` shared upstream `graph_capture`, `8` ignored, `10,163` CLIF kernels, `0` LLVM kernels, `18.2 min` wall time) |

## 4. Canonical How-To Guide

Added the canonical end-user guide to [`docs/cubecl-burn.md#how-to-use-pliron-with-burn-today`](../cubecl-burn.md#how-to-use-pliron-with-burn-today) covering both zero-LLVM CPU kernel JIT (stable Rust, `burn = { features = ["cpu-pliron"] }`) and full zero-LLVM double integration (`nightly-2026-12-19` + keyed `-Zcodegen-backend`), and linked the maintainer switch-case report ([`2026-12-27-burn-e2e-report.md`](2026-12-27-burn-e2e-report.md)) directly to it.
