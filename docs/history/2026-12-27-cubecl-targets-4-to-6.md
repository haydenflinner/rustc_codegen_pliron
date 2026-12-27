# 2026-12-27: `FEAT_BF16` Gating & CubeCL Targets #4–#6 (`pool`, `gemm_cpu`)

Follow-up to [`2026-12-27-cubecl-targets-1-to-4.md`](2026-12-27-cubecl-targets-1-to-4.md) and [`2026-12-27-cubecl-size-and-spd-residual.md`](2026-12-27-cubecl-size-and-spd-residual.md), measured on Apple M3 Max (`FEAT_BF16=1`, `FEAT_FP16=1`) in isolated `--shared` clones (`target/cubecl-hd` at CubeCL `902ef338` + `docs/cubecl-burn/cubecl.patch` + `has_bf16` detection in `clif_isa()`, removed after measurement). All new optimization transforms land default-off per `AGENTS.md` Rule 2; the `FEAT_BF16` guard is unconditional correctness.

## 1. Unconditional `FEAT_BF16` Correctness Guard

ARMv8.6-A `bfcvt`/`bfcvtn`/`bfcvtn2` would `SIGILL` on hardware without `FEAT_BF16`:
- Added `has_bf16` boolean ISA flag (default `false`) in `vendor/cranelift-codegen-meta/src/isa/arm64.rs`, `use_bf16` ISLE constructor in `vendor/cranelift-codegen/src/isa/aarch64/{inst.isle,lower/isle.rs}`, and `("bf16", "has_bf16")` rustc target-feature mapping in `src/lib.rs`.
- Guarded `a64_bfcvt`, `fvdemote_bf16`, and `fvdemote_bf16_pair` lowering rules with `(if-let true (use_bf16))` in `vendor/cranelift-codegen/src/isa/aarch64/lower.isle`.
- Required `has_bf16` in `fn_has_bf16` in `pliron-clif-lower/src/lower.rs` (unconditional correctness guard matching `fn_has_fp16`).
- Verified on `compute_direct` with `has_bf16=true` (`247` `bfcvt*` insns, `414.04 GOPS/s` bf16, `834.09` f16, `408.14` f32).
- Testing `CUBECL_DISABLE_BF16=1 PLIRON_A64_BF16=1` caught an unguarded `fvdemote_bf16` emission at `pliron-clif-lower/src/lower.rs:9295` (`<4 x f32> -> <4 x bf16>` when `pliron-ir-opt/src/types.rs:306` mapped `<4 x bf16>` to `f16x4`). Added an unconditional software fallback using `f32x4_to_bf16_bits` + `unarrow` + low-64-bit `bitcast` when `!self.fn_has_bf16`.
- **Re-verified on `d2e0a4cc`** (`CUBECL_THROUGHPUT_CACHE=off`):
  - `CUBECL_DISABLE_BF16=1 PLIRON_A64_BF16=1`: `exit=0`, `6/6` bf16 kernels compiled, **`0` `bfcvt*` emitted**, **`453.31 GOPS/s`** (software fallback verified end-to-end).
  - `has_bf16=true PLIRON_A64_BF16=1`: `exit=0`, `6/6` bf16 kernels compiled, **`247` `bfcvt*` emitted**, **`446.26 GOPS/s`**.
  - Unit test `bf16_aarch64::rejects_bf16_without_has_bf16` verifies Cranelift rejects all three `bfcvt*` ops with `has_bf16=false`.

## 2. Target #4 (`adaptive_avg_pool2d_direct` & `avg_pool2d_backward`)

Extended `div_guarded_nonzero` (`vendor/cranelift-codegen/src/machinst/lower.rs`, under existing `PLIRON_A64_DIV_NONZERO`) with bounded definition-local `def_nonzero` proving `umax(x, nz)`, `bor(x, nz)`, `smax(x, >0)`, `uextend/sextend(nz)`, and `select(cond, x, y)` clamps (such as `select(x >u 0, x, 1)` and `select(x >s 0, x, 1)`) nonzero. Negative test verifies `select(x >s -1, x, 1)` keeps its trap.

| Kernel | LLVM | Old CLIF | New `base` | Spills (LLVM / base) | Traps |
|---|---:|---:|---:|---:|---:|
| `adaptive_avg_pool2d_direct_e_f32_ea_f32_n_32_66330937` | 170 | 258 | **244** | `11 / 38` | `0` |
| `avg_pool2d_backward_kernel_e_f32_n_32_9e29be59` | 245 | 331 | **331** | `30 / 60` | `0`* |

*\*`llvm-objdump` prints 4 `udf #0xc11f` entries after `ret`; those are inline constant-pool words, not traps.*

- **Remaining gap attribution (`adaptive_avg_pool2d_direct`)**: `PLIRON_A64_LOADSINK_USE=1` (v1, plain threshold `>= 4` insts) added `+4` insns (`244 → 248`) by splitting `ldp` pairs; raised plain-load threshold to `>= 8` insts / `>= 4` loads in v2. Side-by-side disassembly against LLVM shows why `base` still has `38` vs `11` spills: LLVM emits 7 `ldp`s (`0x130..0x148`) and no frame pointer, while CLIF emits `11` extra dynamic-indexed `strides[rank-k]` loads (`0xbc..0xe8`) holding extra live GPRs across the outer loop (`w19..w28` are needed on both sides of `b.hs 0x25c`).

## 3. Target #5 (`PLIRON_ELABKEEP_SIB=mul`, `pool2d_direct` forward)

Added mode `3` (`"mul"`) to `PLIRON_ELABKEEP_SIB` (`vendor/cranelift-codegen/src/egraph/{elaborate.rs,mod.rs}`): counts only `Fdiv | Udiv | Sdiv | Sqrt` (weight 2) and `Imul | Umulhi | Smulhi | Fmul | Fma` (weight 1), keeping a sibling-shared subtree when `sub_cost >= 2`.

| Kernel | LLVM | `base` | `sib_mul` | `all` (`sib_mul`+`madd_1use`+`loadsink`) |
|---|---:|---:|---:|---:|
| `pool2d_direct_e_f32_n_16_cb5104b9` (`max_fwd_deep`) | `283i/36sp/30m` | `351i/46sp/57m` | **`316i/41sp/41m`** (−35i, −5sp, −16m) | **`322i/41sp/37m`** (−20m) |
| `pool2d_direct_e_f32_n_64_91ba6a1e` (`avg_fwd`) | `373i/44sp/24m` | `398i/49sp/49m` | **`368i/43sp/33m`** (−30i, −6sp, −16m) | **`365i/36sp/29m`** (−33i, −13sp, −20m) |
| `pool2d_direct_e_f32_n_16_2cc55cb9` (`resnet_init`) | `444i/54sp/28m` | `298i/44sp/37m` | `298i/44sp/37m` | `307i/45sp/36m` |

On `avg_pool2d_forward_throughput`, `sib_mul` alone is already smaller with fewer spills than LLVM (`368i/43sp` vs `373i/44sp`).

## 4. Target #6 (`cpu_gemm_kernel` Square 1024–1536 inner K-loop)

- **(6a) `PLIRON_A64_FMLA16=1`** (with `has_fp16`): added `OperandVisitorImpl::reg_limit_use(rm, 16)` (`OperandConstraint::Limit(16)`, `vendor/cranelift-codegen/src/machinst/reg.rs`), constrained `VecFmlaElem::rm` to `v0..v15` for `Size16x4 | Size16x8` (`inst/mod.rs`), added ARMv8.2-A FP16 indexed encoding (`H:L:M = idx[2:0]`, `M` in bit 20, `inst/emit.rs`), and added `lower_fmla` rules for `Size16x4`/`Size16x8` (`splat` and `splat(extractlane)`). On `f16 3c3021ae`, all 3 `add x, x0, x, lsl #1` + `ld1r.8h` sequences became `ldr h, [x0, w, uxtw #1]` + `fmla.8h v, v, v3[0]`. Hoisting all 3 `ldr h` ahead of the first `fmla` added `+6` spills (shared root cause with 6b).
- **(6c) `PLIRON_A64_MADD_1USE=1`**: guards `iadd_imul_right`, `iadd_imul_left`, `isub_imul`, and `umaddl`/`smaddl` with `value_direct_use_count(m) <= 1` (`lower/isle.rs`, `lower.isle`). Matched LLVM's exact `mul` count on all 18 `cpu_gemm_kernel`s (e.g. `f16 3c3021ae` `26m → 19m` vs LLVM `18m`, `f16 ee32b7cd` `24m → 19m` vs `19m`, `f32 e2bf55b8` `28m → 21m` vs `19m`, `f32 389fd933` `24m → 19m` vs `19m`, `f32 5010d2f3` `18m → 14m` vs `14m`) and cut `matmul_entry_lhs_f16` from `252m → 220m` (−32 muls). *(Note: on several `f32` kernels, keeping the extra `k*stride` register live across the inner loop added `1–5` spills, so this stays opt-in pending runtime A/B.)*
- **(6b) `PLIRON_A64_LOADSINK_USE=1`** (`pliron-clif-opt/src/clifpeep.rs::a64_sink_loads_to_first_use`): v1 stopped at the hoisted `splat(load)` immediately above all 24 `fmla`s (`f32 e2bf55b8` and `f16 3c3021ae` kept all 3 `ldr`s clustered before `fmla` #1). v2 sinks single-use `(load, splat)` pairs together down to the `splat`'s first same-block use within the same effect-free epoch; verified to cut inner-loop `q`-register spills in `aarch64_loadsink_use::gemm_24fma_f32_sinking_cuts_spills`. Re-verified on `d2e0a4cc` `gemm_cpu` and `pool`: v2 still left `gemm_cpu`'s 3 scalar A-loads clustered ahead of `fmla` #1 and still split `ldp` pairs in `adaptive_avg_pool2d_direct` (`244 → 248i`), so it stays default-off pending CLIF inspection.

## 5. Verification, Runtime A/B & Flip Decisions (`d2e0a4cc`)

### Interleaved `pool` runtime A/B (3 rounds, 5 samples, ms median vs LLVM)

| Row | LLVM | `base` | `sib_mul` | `sib_madd` |
|---|---:|---:|---:|---:|
| `adaptive_avg_pool2d_bwd_global` | 12.01ms | 12.63ms (`1.052x`) | **11.99ms (`0.998x`)** | 13.02ms (`1.084x`) |
| `adaptive_avg_pool2d_bwd_reduce` | 1.30ms | 1.52ms (`1.172x`) | 1.49ms (`1.145x`) | 1.56ms (`1.200x`) |
| `adaptive_avg_pool2d_fwd_global` | 22.14ms | 21.33ms (`0.963x`) | 21.28ms (`0.961x`) | 20.97ms (`0.947x`) |
| `adaptive_avg_pool2d_fwd_reduce` | 2.37ms | 2.43ms (`1.023x`) | 2.60ms (`1.098x`) | 2.42ms (`1.020x`) |
| `avg_pool2d_backward_throughput` | 6.80ms | 6.63ms (`0.975x`) | 6.56ms (`0.964x`) | 6.53ms (`0.960x`) |
| `avg_pool2d_forward_throughput` | 7.01ms | 7.20ms (`1.028x`) | **6.14ms (`0.876x`)** | 6.70ms (`0.956x`) |
| `max_pool2d_backward_deep` | 4.44ms | 4.55ms (`1.023x`) | 4.90ms (`1.102x`) | 4.78ms (`1.075x`) |
| `max_pool2d_backward_resnet_init` | 26.43ms | 26.54ms (`1.004x`) | 26.94ms (`1.019x`) | 27.54ms (`1.042x`) |
| `max_pool2d_forward_deep` | 10.18ms | 10.21ms (`1.003x`) | **9.62ms (`0.946x`)** | 9.84ms (`0.967x`) |
| `max_pool2d_forward_resnet_init` | 47.83ms | 52.25ms (`1.092x`) | **49.61ms (`1.037x`)** | 49.89ms (`1.043x`) |
| **GEOMEAN** | **1.000x** | **1.032x** | **1.012x** | **1.027x** |

### Interleaved `gemm_cpu` runtime A/B (3 rounds, 3 samples, `Square 1024/1536`, ms median vs LLVM)

- **Overall 20-row GEOMEAN**: `base 1.263x`, **`fmla16 1.259x`**, `madd 1.273x`, `all 1.263x`.
- `CpuGemm` rows are already near parity (`tile-DSL` `f16` `0.648x`/`1.016x`, `f32` `0.937x`/`0.968x`), and **`PLIRON_A64_FMLA16=1`** improved **6/8 `f16` `CpuGemm` rows** (`1t 1536³` `0.981x → 0.970x`, `4t 1536³` `1.008x → 0.998x`, `8t 1536³` `1.096x → 1.030x`, `4t 1024³` `1.010x → 1.006x`, `8t 1024³` `1.034x → 0.976x`, `tile-DSL 1024³` `1.016x → 0.990x`).
- **Separate large gap uncovered**: the 4 `Simple Unit (max tile)` rows are **`3.41x–3.97x`** slower than LLVM (`matmul_entry_lhs_f16`: `14,775i/2,394sp` vs LLVM `2,944i/591sp`; `matmul_entry_lhs_f32`: `23,115i` vs `10,625i`).

### Popular-10 exact callgrind (`aarch64-unknown-linux-musl`, `--iters 1`)

| Crate | LLVM | `base` | `sib_mul` | `madd_1use` | `sib_mul − base` | `madd_1use − base` |
|---|---:|---:|---:|---:|---:|---:|
| `image` | 254.33M | 237.76M | 238.48M | 237.80M | **`+0.72M`** (`+0.30%`) | `+0.04M` |
| `zstd` | 496.71M | 479.32M | 479.32M | 479.32M | `0` | `0` |
| `ripgrep` | 593.91M | 586.37M | 586.37M | 588.31M | `0` | **`+1.94M`** (`+0.33%`) |
| `csv` | 1090.29M | 1104.02M | 1104.02M | 1104.02M | `0` | `0` |
| `arrow` | 866.96M | 868.31M | 868.30M | — | `-0.01M` | — |
| `rayon` | 78.93M | 83.40M | 83.80M | 83.40M | **`+0.40M`** (`+0.48%`) | `0` |
| `sha2` | 30.14M | 35.09M | 35.09M | 35.09M | `0` | `0` |
| `blake3` | 122.16M | 144.04M | 144.04M | 144.04M | `0` | `0` |
| `httparse` | 100.42M | 101.98M | 101.98M | 101.98M | `0` | `0` |
| `tokio` | 275.11M | 275.58M | 275.58M | 275.58M | `0` | `0` |

### Flip decisions

- **FLIPPED DEFAULT-ON**: `PLIRON_A64_FMLA16` (`has_fp16`-gated, zero non-`f16` impact, `6/8` `f16` `CpuGemm` rows faster, `gemm_cpu` `1.263x → 1.259x`, all 8 lanes verified). Off switch: `PLIRON_A64_FMLA16=0`.
- **HELD DEFAULT-OFF**:
  - `PLIRON_ELABKEEP_SIB=mul`: big CubeCL `pool` win (`1.032x → 1.012x`, `avg_fwd` `0.876x`), but `+0.72M` on `image::resize` (`Fmul`!) and `+0.40M` on `rayon`. Worth testing an integer-only variant (exclude `Fmul`) or `sub_cost >= 3` before flipping.
  - `PLIRON_A64_MADD_1USE`: regressed `pool` (`1.027x` vs `1.012x`), `gemm_cpu` (`1.273x` vs `1.263x`), and `ripgrep` (`+1.94M`).
  - `PLIRON_A64_LOADSINK_USE`: v2 did not fire on `gemm_cpu`'s 3 scalar A-loads and split `ldp` pairs on `adaptive_avg_pool2d_direct`.

## 6. New / Updated Unit Tests

- `pliron-clif-opt/tests/bf16_aarch64.rs` — sets `has_bf16=true` on positive tests + adds `rejects_bf16_without_has_bf16`.
- `pliron-clif-opt/tests/elabkeep_sib_mul.rs` — `PLIRON_ELABKEEP_SIB=mul` keeps 2-`imul` and `udiv` subtrees.
- `pliron-clif-opt/tests/aarch64_madd_1use.rs` — multi-use `imul` stays `1 mul + adds`; single-use still folds to `madd`.
- `pliron-clif-opt/tests/aarch64_fmla16_elem.rs` — all 8 lanes of `fmla.8h`, `fmla.4h`, and `fmls.8h` decoded for exact H:L:M and `rm < 16`.
- `pliron-clif-opt/tests/a64_div_nonzero.rs` — `select(x >u 0, x, 1)` and `select(x >s 0, x, 1)` skip trap; negative `select(x >s -1, x, 1)` keeps trap.
- `pliron-clif-opt/tests/aarch64_loadsink_use.rs` — plain-load sinking, store-barrier negative tests, `(load, splat)` pair sinking, and 24-FMA `f32` in-loop `q`-spill reduction.
