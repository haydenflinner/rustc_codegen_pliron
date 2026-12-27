# 2026-12-26: CubeCL October Integration (`pliron/kernel-jit`) Re-Measurement on Current `main` (`ccb5ede1`)

Purely evidentiary re-measurement of the October `~/code/cubecl` + `~/code/cubek` (`pliron/kernel-jit`) integration against current `rustc_codegen_pliron` `main` (`ccb5ede1`, post-campaign + ~80 commits past the morning `2a6c1cdc` measurement). **Neither `~/code/cubecl` nor `~/code/cubek` was modified**; all API-drift checks, builds, tests, and benchmarks ran in isolated `--shared` clones (`target/cubecl-recheck`, removed after measurement).

---

## 1. Vendored API Drift Report (Unmodified October `pliron/kernel-jit` vs `ccb5ede1`)

Pointing unmodified `~/code/cubecl` (`pliron/kernel-jit` at `f51ee9cee` + Nov 29 `VERIFY-ADAPT` dirty edits) at current `main` (`ccb5ede1`) fails immediately at Cargo resolution / compilation across five concrete sites (all already captured mechanically in [`docs/cubecl-burn/cubecl.patch`](../cubecl-burn/cubecl.patch) and [`docs/cubecl-burn/cubek.patch`](../cubecl-burn/cubek.patch)):

1. **Cranelift version split (`crates/cubecl-llvm/Cargo.toml`)**: pins `cranelift-codegen = "=0.135.5"` while `pliron-clif-lower` / `vendor/` are on `0.138.0` (`regalloc2 0.15.4`, `object 0.40.0`, `wasmtime-internal-core 51.0.0`). Cargo splits the crate graph into two Cranelift versions (`0.135.5` + `0.138.0`). Fix: bump pins to `=0.138.0` (and `cargo update -p xxhash-rust` from `0.8.19 -> 0.8.21` in `cubek`).
2. **Vendored `pliron` out-of-line attribute pool**: ~20 `Operation.attributes` field accesses across `cubecl-ir`, `cubecl-macros-internal`, `cubecl-opt`, `cubecl-core`, `cubecl-llvm`, `cubecl-cpp` need `attr_get` / `attr_set` / `attr_remove` / `attr_dict` / `attr_dict_skip_outlined` / `set_attr_dict`.
3. **`Operation::new` `impl AsRef` inference**: explicit `Vec<_>` annotations in `cubecl-ir/src/dialect/{cf,scf}.rs` and `cubecl-cpp/src/cuda/ptx/asm.rs`.
4. **`pliron-ir-opt` / `pliron-clif-lower` call signatures (`crates/cubecl-llvm/src/cpu/jit/engine.rs`)**: `iropt::inline::run` takes `iropt::inline::Mode { small, small_limit, hot }`; `lower::lower_to_object` takes `lower::CtxSlot::Ref(ctx)` and `&mut st`.
5. **No additional API drift since morning (`96d6b98c -> ccb5ede1`)**: applying `docs/cubecl-burn/cubecl.patch` onto `902ef3388` + `cargo update -p xxhash-rust` in `cubek` builds `throughput`, `cubecl-cpu` (7 test binaries), and all 4 `cubek` benchmarks (`reduce`, `gemm_cpu`, `contiguous`, `pool`) cleanly on stable `1.99.1` with zero code edits.

---

## 2. Fresh CubeCL Parity Card (`ccb5ede1`, Apple M3 Max, 3 interleaved reps)

Measured with `harness/cubecl_bench.py --reps 3 --cubek-samples 5 --tag ccb5ede1` and `harness/cubecl_tests.py --suite cubecl-cpu` (`load average 75.0 -> 75.8`):

| Metric | Oct 2026 default | Oct 2026 (`VSELECT`+`FMINMAX`) | Morning `2a6c1cdc` (load 34–39) | **Current `ccb5ede1` (load 75–76)** |
|---|---:|---:|---:|---:|
| **Overall card** | 103 | 107 | 106 | **111** |
| **SPD** (45 rows, LLVM/CLIF rate) | 78 (`1.35x`) | 85 (`1.23x`) | 98 (`1.022x`) | **97 (`1.045x`; `1.004x` ex-1 spike)** |
| **CMP** (348 kernels, JIT time) | 148 (`0.51x`) | 150 | 125 (`0.707x`) | **150 (`0.282x`, 3.55× faster, 1/348 slower)** |
| **COR** (correctness) | 100 | 100 | 100 | **100 (`cubecl-cpu` 1,068/1,068 fresh; 0 fail)** |
| **MEM** (9 runs, peak RSS) | 101 (`0.99x`) | 101 | 100 (`1.001x`) | **100 (`1.001x`)** |
| **Object size** (348 kernels) | `1.68x` (504/284 KB) | — | `1.34x` | **`1.326x` (367.7 vs 277.8 KB)** |

- **`cubecl-cpu` correctness (`ccb5ede1`, 7 test binaries)**: **1,068 passed, 0 failed, 20 ignored** on both paths (1,453 kernels, 0 cross-path leaks; CLIF **`39 s`** vs LLVM `53 s`, 26% faster end-to-end). Zero regressions from ~80 commits since morning.
- **Total JIT wall time across 348 kernels**: CLIF **`1.12 s`** vs LLVM **`3.70 s`** (**3.30×** sum speedup, **`0.282x`** per-kernel geomean, only 1 of 348 kernels slower than LLVM).

---

## 3. Group Throughput Evolution: October 2026 → `ccb5ede1` (45 Rows)

Ratios are `CLIF time / LLVM time` (`< 1.000x` means CLIF is faster than LLVM):

| Group | Rows | Oct 2026 default | Morning `2a6c1cdc` (load 34–39) | **`ccb5ede1` (load 75–76)** | Verdict |
|---|---:|---:|---:|---:|---|
| **`pool` (all 10)** | 10 | `1.20–2.96x` | `1.48x` *(pre-`PUSHLOAD`)* | **`0.964x`** | **CLOSED — below LLVM parity!** (`max_bwd 0.730x`, `avg/adapt 0.954x`, `max_fwd 1.309x`) |
| **`compute_direct`** | 3 | `0.90–1.03x` | `1.006x` | **`0.959x`** | **Below parity** (`f32 0.605x`, `bf16 1.174x`, `f16 1.239x`) |
| **`reduce`** | 4 | `0.91–1.09x` | `0.792x` | **`0.973x`** | **Below parity** (`0.907–1.172x`) |
| **`gemm_cpu f32`** | 12 | `0.96–1.21x` | `0.920x` | **`1.025x`** | **At parity** (`tile-DSL` `0.324x / 0.976x / 1.249x`, `8t Square` `0.999x / 1.030x`) |
| **`gemm_cpu f16`** | 12 | `1.21–2.04x` | `0.931x` | **`1.155x` (`0.996x` ex-spike)** | **CLOSED — at/below parity** (11/12 rows `0.771–1.214x`, geomean `0.996x`; single 8-thread Rect 512³ load-75 spike `5.842x`) |
| **`memory*`** | 3 | `0.99–1.01x` | `1.006x` | `1.071x` | Bandwidth-bound (`read 0.976x`, `write 1.038x`, `copy 1.214x`) |
| **`contiguous`** | 1 | `1.25x` | `0.857x` | `1.403x` | Load-sensitive + real spill gap (see §4) |
| **All 45 rows** | **45** | **`1.35x` (`1.23x` +VF)** | **`1.022x`** | **`1.045x` (`1.004x` ex-spike)** | **October gap effectively closed** |

---

## 4. Load-Independent Mach-O Disassembly Audit (`ccb5ede1`, 113 Kernels) & Attack Queue for `helium-hd`

Because host load was `75–120` during wall-time benchmarking, we dumped every compiled Mach-O object (`CUBECL_PLIRON_DUMP_OBJ`) for both paths across `compute_direct`, `gemm_cpu`, `pool`, `reduce`, and `contiguous` on `ccb5ede1` and counted exact AArch64 instructions, stack spills (`[sp`/`[x29` load/store), `fcvt` instructions, and calls (`bl`/`blr`) via `llvm-objdump -d`:

| Suite | Kernels | LLVM total insns | CLIF total insns | Ratio | Top real compute-kernel outliers |
|---|---:|---:|---:|---:|---|
| `reduce` | 27 | 3,425 | 3,757 | **`1.097x`** | None — all worst rows are calibration probes |
| `pool` | 20 | 3,492 | 4,212 | **`1.206x`** | `adaptive_avg_pool2d_direct` (`258` vs `170` = `1.52x`, `38` vs `11` spills); `avg_pool2d_backward` (`331` vs `245` = `1.35x`, `60` vs `30` spills) |
| `gemm_cpu` | 36 | 4,763 | 6,003 | **`1.260x`** | None — all 8 worst rows are tiny calibration probes (`launch_overhead`, `memory_write_throughput`); GEMM kernels themselves are at/near parity |
| `contiguous` | 13 | 1,709 | 2,641 | `1.545x` | `copy_perpendicular_t_f32_n_16` (`1,213` vs `642` = **`1.89x`**, **`329` vs `115` spills**) |
| `compute_direct` | 17 | 2,728 | 7,504 | `2.751x` | `bf16` `n=4..32` (`3.02–5.14x`, `2,123` vs `596` on `n=32`); `f16` `n=8..32` (`2.16–2.86x`, `693` vs `242` on `n=32`, **`126` `fcvt`**, `100` vs `41` spills) |

### Prioritized Attack Queue for `helium-hd`

The October headline gaps (`gemm_cpu f16` `2.04x`, `pool max_fwd` `2.96x`, `reduce`) are **closed** on `ccb5ede1` (`pool` all-10 **`0.964x`**, `reduce` **`0.973x`**, `gemm_cpu f16` **`0.996x`** ex-spike, `gemm_cpu f32` **`1.025x`**). The four concrete remaining AArch64 codegen gaps visible in exact disassembly are:

1. **`compute_direct` `bf16` (`3.02–5.14x` static insns, `1.174x` wall)**: software `bf16` widen/round chains (`n=4`: `689` vs `134`; `n=32`: `2,123` vs `596`) are not vectorized/packed tightly.
2. **`compute_direct` `f16` `n=8..32` (`2.16–2.86x` static insns, `1.239x` wall)**: `compute_direct_throughput_i_f16_n_32` still emits **`126` `fcvt`** instructions and `100` stack ops (vs LLVM's `41`) despite `NATIVE_F16` — wide `f16` vector lanes (`n >= 8`) are still paying convert/spill overhead.
3. **`copy_perpendicular_t_f32_n_16` (`cubek contiguous`, `1.89x` static insns, `329` vs `115` spills)**: severe 16-lane transpose register pressure (+214 extra stack ops).
4. **Residual `pool` spill tail**: `adaptive_avg_pool2d_direct` (`38` vs `11` spills, `1.52x` insns) and `avg_pool2d_backward` (`60` vs `30` spills, `1.35x` insns) — minor since `pool` geomean is already `0.964x` below LLVM.

*(Separate note for `neon-arrow`'s newer upstream CubeCL port, observed read-only in `../neon-arrow/target/parity/cubecl-measure.json` at 21:34: upstream `cubek` adds `bf16`/`f16` `tile-DSL` GEMM regressions (`1.97–3.67x`) and a 1D whole-tensor `reduce` `1x16777216` (`6.7–9.3x`) that do not exist in the October integration.)*
