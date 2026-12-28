# 2026-12-28 — Linux x86-64 CubeCL Parity Card (`7f2d9cdc`) & Real-Application Burn Benchmark (`tourn` / `enclosure-net`)

This note records two end-to-end evaluations on latest upstream Burn/CubeCL (`burn d81fd7b09`, `cubecl ffcd704b8`, `cubek b5c1f785`):
1. **Linux x86-64 CubeCL parity card (`7f2d9cdc`)** on `big-vps` (Intel Core i7-7700 AVX2/FMA/F16C, NixOS), re-verified after `PLIRON_ALIGN16_SPILLVEC_X64` default-on (`c1d624f6`) and the AVX2 `bf16` width-contract fix (`7f2d9cdc`).
2. **Real-application Burn benchmark (`~/code/tourn` — `enclosure-net`)** on macOS AArch64 (Apple M3 Max, `53cdd0a3`), measuring native CPU inference, Gumbel MCTS, CPU training (`ResNet + GroupNorm + HL-Gauss 64-bin + Muon + AdamW`), WebAssembly `+simd128` browser inference, host compile time, binary size, and numerical correctness.

---

## 1. Linux x86-64 CubeCL Parity Card (`7f2d9cdc`, Intel Core i7-7700 AVX2/FMA/F16C)

Measured via `harness/cubecl_bench.py --reps 3 --cubek-samples 5 --tag x64-7f2d9cdc` (3 interleaved reps, host load `16.5 → 15.8`, native Linux `os.wait4` RSS) and scored with `harness/cubecl_card.py` (with `COR 100` from the 4,435-test Linux x86-64 zero-LLVM E2E pass in [`2026-12-27-burn-x64-and-jitload.md`](2026-12-27-burn-x64-and-jitload.md)).

### Card Summary

| Metric | Value (`CLIF / LLVM`) | Card Rating | Notes |
|---|---:|---:|---|
| **Overall (with `COR 100`)** | — | **109** | `112` without `COR` weight (`SPD 91`, `CMP 150`, `COR 100`, `MEM 102`) |
| **SPD (36 rows, geomean)** | **`1.136×`** | **91** | **`0.468×`** on `gemm_cpu` (all 9 rows), `1.472×` across the 33 non-`bf16` rows |
| **CMP (405 kernels, geomean)** | **`0.244×` (4.10× faster)** | **150** | Median `4.68 ms` vs `18.37 ms`; total `2.30 s` vs `8.81 s`; `2/405` slower; **cold start `0.277×`** (`6.17 vs 27.03 ms`); **ELF `jitload` `31.0 µs` vs `116.0 µs` ORC** |
| **COR (Linux x86-64 E2E)** | `1.000×` | **100** | `1,505/1,505` `cubecl-cpu` + `2,930/2,930` `burn-backend-tests` non-upstream |
| **MEM (9 runs, peak RSS)** | **`0.976×`** | **102** | **Lower RSS than LLVM on 9/9 runs** (`compute_direct` `86.3 vs 98.7 MiB` = `0.875×`; `cubecl-cpu f32 tests` `1,126.9 vs 1,180.3 MiB` = `0.955×`) |
| **Object size (405 kernels)** | **`0.795×` (-20.5% smaller)** | *(unrated)* | Total `625.5 KB` vs `861.1 KB`; median `1,208 B` vs `1,552 B`; **`288/405 = 71.1%` strictly `<=` LLVM** |

### Group & Highlight Breakdown (`< 1.0` = CLIF Faster)

| Group (rows) | Geomean | Highlights & Honest Diagnosis |
|---|---:|---|
| **`gemm_cpu` (9)** | **`0.468×`** | **`bf16` architectural win (`14.5×–16.9×` faster than LLVM!)**: `Rect 512³` **`0.059×`** (`56.73 vs 3.37 1/s`), `Square 1024³` **`0.062×`** (`3.47 vs 0.22 1/s`), `Square 1536³` **`0.069×`** (`2.07 vs 0.14 1/s`) — zero panics after `7f2d9cdc`, inline shift/mask `bf16` widening + AVX2 FMA vs LLVM scalar `__truncsfbf2`/`__extendbfsf2` libcalls. `f16`: `Rect 512³` **`0.913×`**, `Square 1024³` `1.186×`, `Square 1536³` `1.535×`. `f32`: `1.153×–1.655×`. |
| **`memory` copy/read/write (3)** | **`1.011×`** | `write` **`0.993×`**, `read` `1.009×`, `copy` `1.031×`. |
| **`contiguous` (1)** | `1.241×` | `12.99 vs 16.13 1/s`. |
| **`pool` (10)** | `1.296×` | `avg_pool2d_bwd` **`0.918×`**, `adaptive_avg_fwd_reduce` **`0.937×`**, `adaptive_avg_{fwd,bwd}_global` `1.017×`/`1.024×`, `max_pool2d_fwd_resnet` `1.034×`. **Open x86-64 gap #3**: `max_pool2d_backward` (`3.277×` resnet_init, `2.198×` deep — 256-bit `i32x8` `vselect`). |
| **`reduce` (10)** | `1.678×` | `few long rows [f16]` **`0.749×`**, `axis=2 [f16]` **`0.776×`**, `few long rows [f32]` `1.016×`. **Open x86-64 gap #1**: `PLIRON_VSELECT_MASK` is currently AArch64-only, so `checked_io` whole-tensor `1×16M` stays scalar (`3.169×` f32, `7.013×` f16; `many short rows` `1.707×`/`2.207×`). |
| **`compute_direct` (3)** | `3.130×` | **Open x86-64 gap #2**: `f32` `3.513×` (`124.4 vs 436.9 GOPS/s`), `f16` `3.337×` (`122.7 vs 409.6 GOPS/s`), `bf16` `2.614×` (`132.7 vs 346.8 GOPS/s`). |

**Honest platform verdict:** Linux x86-64 already wins decisively on JIT latency (`4.10×`), cold start (`3.62×`), object size (`0.795×`, smaller than LLVM!), peak RSS (`0.976×`, 9/9 lower), and AVX2 `bf16` GEMM (`14.5×–16.9×` faster — a genuine structural advantage over LLVM's scalar libcall lowering), while three clearly isolated AVX2 codegen genera (`compute_direct`, x86-64 `PLIRON_VSELECT_MASK`, and 256-bit `i32x8` `max_pool2d_backward`) remain before Linux x86-64 reaches macOS AArch64's uniform throughput parity.

---

## 2. Real-Application Benchmark: `~/code/tourn` (`enclosure-net`)

Evaluated in a clean APFS clone (`/tmp/tourn-bench`; owner's `~/code/tourn` tree verified 100% untouched) pointed at patched `burn d81fd7b09` (`53cdd0a3`), Apple M3 Max (aarch64, macOS, 36 GB RAM), `nightly-2026-12-19`, `CARGO_PROFILE_RELEASE_LTO=false`. Model: real trained checkpoint `weights/enclosure-champion.mpk` (`27×96×4h64`: `27` input planes on `19×19` board, `96` channels, `4` `ResBlock`s with `3×3` `Conv2d` + `GroupNorm(8,96)`, `17,690` policy logits + 64-bin HL-Gauss value head).

### 2.1 Correctness Verdict: PASS (All 4 Execution Modes)

| Workload | Reference (`cpu-llvm` / LLVM WASM) | `cpu-pliron` | Double (`pliron` host + `cpu-pliron`) | Verdict |
|---|---|---|---|---|
| **Native inference** (`N=8`, `141,520` logits + `8` values) | `val_0_3 = [0.680453, -0.198277, -0.473699, -0.353701]` | `logits max\|d\| = 4.58e-5`, `mean\|d\| = 1.26e-6`, `value max\|d\| = 1.07e-6` | Identical to `cpu-pliron` (`0.0` diff) | **Exact within f32 noise** |
| **Native Gumbel MCTS** (`192` sims × 3 plies, seed `1234`) | `moves = 174->120, 186->221, 186->240` | `moves = 174->120, 186->221, 186->240` (`root_val` Δ `< 1e-5`) | `moves = 174->120, 186->221, 186->240` (bit-identical to `cpu-pliron`) | **100% identical moves** |
| **Native training** (`batch=32`, 6 steps fwd + CE + HL-Gauss VCE + bwd + `Muon` + `AdamW`) | Step 0 `loss=42.570557`, Step 7 `loss=48.408623`, `ce=22.438692`, `mse=0.793559` | Step 0 `42.570557`, Step 7 `48.408623`, `ce=22.438692`, `mse=0.793559` (`max\|d\| < 1.5e-5` across all steps) | Same (`< 1.5e-5` across all steps) | **Exact within f32 noise** |
| **WASM MCTS (`enclosure-wasm`, `burn/flex`, `wasm32 +simd128`)** | `mv1=[-6,0,-3,-3]`, `mv2=[6,0,3,2]`, `ev=-0.1131993755698204` | `mv1=[-6,0,-3,-3]`, `mv2=[6,0,3,2]`, `ev=-0.1131993755698204` | — | **Bit-for-bit identical (16/16 digits)** |

### 2.2 Host Compile Time & Binary Size (Clean Cold Release Build, `-j 3`, `nightly-2026-12-19`)

| Build Configuration | Host Compiler | Kernel JIT | Clean Build Wall Time | vs Stock LLVM | Binary Size | C/C++ LLVM Symbols (`nm -g`) |
|---|---|---|---:|---:|---:|---:|
| Native `cpu-llvm,train,fusion,autotune` | stock `rustc+LLVM` | LLVM ORC | `733.0 s` | `1.000×` | `249 MB` | `783+` (`libLLVM*.a`) |
| Native `cpu-pliron,train,fusion,autotune` | stock `rustc+LLVM` | pure-Rust CLIF + `jitload` | **`706.3 s`** | **`0.964×` (-3.6%)** | **`189 MB` (-60 MB)** | **0** |
| **Native double integration (`cpu-pliron` + pliron host)** | **`rustc_codegen_pliron`** | **pure-Rust CLIF + `jitload`** | **`692.3 s`** | **`0.944×` (-5.6% faster)** | **`212 MB` (-37 MB)** | **0** |
| WASM `enclosure-wasm` (`+simd128`) | stock `rustc+LLVM` | `burn/flex` (prebuilt `std`) | `82.4 s` | `1.000×` | `2.7 MB` `.wasm` | — |
| WASM `enclosure-wasm` (`+simd128`) | `rustc_codegen_pliron` + `pliron-wasm-ld` | `burn/flex` (`-Zbuild-std=std,panic_abort`) | `99.9 s` | `1.212×` *(incl. full `std` rebuild)* | `2.9 MB` `.wasm` (`1.07×`) | — |

### 2.3 Native CPU Inference, MCTS, and Training (Deterministic No-Autotune, 3 Interleaved Reps, Load `6 → 15`)

Disabling `autotune` ensures both `cpu-llvm` and `cpu-pliron` execute the exact same `conv2d`/`matmul`/`reduce` algorithms (eliminating the 2–4× algorithm-selection variance observed when `autotune` races candidates on a loaded host). Each rep ran in an isolated temp directory with `[throughput] disable_probes = true` under `/usr/bin/time -l` hardware PMU counters.

| Metric | `cpu-llvm` (median) | `cpu-pliron` (median) | Ratio (`pliron / llvm`) |
|---|---:|---:|---:|
| **Inference: cold first forward (`N=8`)** | `429.6 ms` | **`313.4 ms`** | **`0.729×` (1.37× faster)** |
| **Inference: total JIT compile time (44 kernels)** | `601.6 ms` (`11.10 ms` med) | **`365.5 ms` (`7.21 ms` med)** | **`0.608×` (1.65× faster)** |
| **Inference: peak RSS** | `325.6 MiB` | **`295.3 MiB`** | **`0.907×` (-30.3 MiB)** |
| **Inference: `N=1` (`ms/fwd`)** | `221.0 ms` (`4.53 pos/s`) | **`221.7 ms` (`4.51 pos/s`)** | **`1.004×` (parity)** |
| **Inference: `N=8` (`ms/fwd`)** | `334.5 ms` (`23.9 pos/s`) | `357.7 ms` (`22.4 pos/s`) | `1.069×` |
| **Inference: `N=24` (`ms/fwd`)** | `386.9 ms` (`62.0 pos/s`) | `401.6 ms` (`59.8 pos/s`) | `1.038×` |
| **Inference: `N=64` (`ms/fwd`)** | `511.2 ms` (`125.2 pos/s`) | `665.3 ms` (`96.2 pos/s`) | `1.302×` |
| **Gumbel MCTS (192 sims × 3 plies)** | `4.027 s` (`47.67 sims/s`) | `4.410 s` (`43.54 sims/s`) | `1.095×` time (`0.913×` sims/s) |
| **Inference PMU (total retired insns / cycles)** | `1,146.0B` / `879.5B` | `1,281.8B` / `957.3B` | `1.119×` insns / `1.088×` cycles |
| **Training: cold step 0 (`batch=32`, compile + first step)** | `2,197.8 ms` | **`2,101.6 ms`** | **`0.956×` (4.4% faster)** |
| **Training: total JIT compile time (142 kernels)** | `1,892.8 ms` (`9.43 ms` med) | **`1,033.6 ms` (`6.18 ms` med)** | **`0.546×` (1.83× faster)** |
| **Training: peak RSS** | `612.2 MiB` | **`567.9 MiB`** | **`0.928×` (-44.3 MiB)** |
| **Training: steady-state (`batch=32`, 6 timed steps)** | `0.512 steps/s` (`16.39 samp/s`) | `0.479 steps/s` (`15.32 samp/s`) | **`0.935×` steps/s** (`1.070×` step time, **`1.038×` cycles**, `1.091×` insns) |

*Autotune-enabled observation:* See **§2.5 Appendix: Autotune-Enabled Behavior** below for the full autotune-on table, time-to-first-good-kernel JIT breakdown, and variance diagnosis. The deterministic no-autotune table above isolates the true codegen delta without autotune candidate-selection lottery noise.

### 2.4 WebAssembly Browser Inference (`enclosure-wasm`, `burn/flex`, `wasm32 +simd128`, 5 Interleaved Node.js V8 Reps)

| Metric | LLVM WASM (median) | Pliron WASM (median) | Ratio (`pliron / llvm`) |
|---|---:|---:|---:|
| Module init (`initMs`) | `14.97 ms` | `16.48 ms` | `1.101×` |
| Weights decode (`loadMs`, 3.0 MB `.mpk`) | `4.44 ms` | `5.91 ms` | `1.331×` |
| Move 1 (`bot_move(64)`) | `2,549.7 ms` | `2,912.4 ms` | `1.142×` |
| Move 2 (`bot_move(64)`) | `2,609.8 ms` | `2,942.9 ms` | `1.128×` |
| **Total MCTS (`128` sims)** | **`5,209.9 ms` (`24.57 sims/s`)** | **`5,856.1 ms` (`21.86 sims/s`)** | **`1.124×` time (`0.890×` sims/s)** |
| `.wasm` size | `2.7 MB` | `2.9 MB` | `1.07×` |
| Output equivalence | `[-6,0,-3,-3]`, `[6,0,3,2]`, `-0.1131993755698204` | **Bit-for-bit identical** | **Exact** |

### 2.5 Appendix: Autotune-Enabled Behavior (Default Burn User Experience)

With Burn's default `autotune` feature enabled (`CUBECL_AUTOTUNE_LEVEL=minimal`, 3 interleaved reps, isolated per-rep cache directories so autotune explores from scratch on every run), CubeCL compiles **`4.6×` more kernels during inference (`~204` vs `44`)** and **`2.8×` more kernels during training (`~402` vs `142`)** to benchmark candidate algorithms per tensor shape:

| Metric (Autotune-Enabled, Fresh Cache) | `cpu-llvm` | `cpu-pliron` | `double` (`pliron` host + `cpu-pliron`) | `pliron / llvm` |
|---|---:|---:|---:|---:|
| **Infer JIT exploration (`~205` candidate kernels)** | `3,785.7 ms` (`15.85 ms` med) | **`2,489.4 ms` (`10.04 ms` med)** | `3,142.2 ms` (`12.69 ms` med) | **`0.658×` (1.52× faster, −1.30 s)** |
| **Train JIT exploration (`~402` candidate kernels)** | `6,580.3 ms` (`15.51 ms` med) | **`4,012.3 ms` (`9.10 ms` med)** | `4,357.1 ms` (`9.69 ms` med) | **`0.610×` (1.64× faster, −2.57 s)** |
| **Cold first forward (`N=8`, 3-rep med / quiet 1T PMU)** | `7,509 ms` / `8,798 ms` | **`7,389 ms` / `5,949 ms`** | `7,648 ms` / `7,740 ms` | **`0.984×` / `0.676×` (1.48× faster quiet)** |
| **Cold train step 0 (`batch=32`, 3-rep med)** | `31,090 ms` | `31,590 ms` (`min 28,974`) | `31,168 ms` (`min 27,475`) | `1.016×` |
| **Infer steady medians (`N=1 / 8 / 24 / 64`, ms/fwd)** | `906 / 1,036 / 1,463 / 1,601` | **`795 / 869 / 1,102 / 1,355`** | `783 / 901 / 1,252 / 1,594` | **`0.878× / 0.838× / 0.753× / 0.846×`** |
| **MCTS steady median (192 sims, sims/s)** | `15.21` (best `25.90`) | **`16.08` (best `30.74`)** | `13.24` (best `16.16`) | **`1.057×` (best `1.187×`)** |
| **Train steady median (`batch=32`, steps/s)** | `0.355` (best `0.444`) | **`0.419` (best `0.526`)** | `0.194` (best `0.340`; 1T PMU `0.375` vs `0.294`) | **`1.182×` (best `1.185×`)** |
| **Peak RSS (1-thread PMU, infer / train)** | `792.0 / 1,103.5 MiB` | **`728.0 / 1,009.1 MiB`** | **`732.2 / 1,031.7 MiB`** | **`0.919× / 0.914×` (−64 / −94 MiB)** |

**Key user-facing takeaways on autotune:**
1. **Faster time-to-first-good-kernel:** Because autotune multiplies compiled kernel count by `2.8×–4.6×`, Pliron's `1.52×–1.64×` faster JIT directly shaves **`1.30 s`** off inference autotune exploration (`2.49 s` vs `3.79 s`, accounting for `~34–50%` of `cold_first_fwd_n8`, which dropped `8.80 s → 5.95 s` in the clean 1-thread run) and **`2.57 s`** off training autotune exploration (`4.01 s` vs `6.58 s`), while cutting autotune-bloated peak RSS by **`64–94 MiB`** (`8–9%`).
2. **Autotune variance dominates small steady-state deltas on CPU:** Under `autotune`, `conv2d` candidate selection has a `2–4×` spread between fast (`direct`/`im2col`) and slow (`implicit_gemm`) kernels, so transient CPU load during warmup dominates run-to-run variance on both backends (explaining why `no-autotune` deterministic runs were `2–3×` faster than `autotune`-enabled runs on both LLVM and Pliron, e.g., `N=64` `511–665 ms` without autotune vs `1,355–1,601 ms` with autotune). Across all 3 interleaved autotune-enabled reps, `cpu-pliron` beat `cpu-llvm` on every steady-state median (`0.75×–0.88×` inference, `1.06×` MCTS, `1.18×` training).
