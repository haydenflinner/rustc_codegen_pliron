# 2026-12-27: `FEAT_BF16` Gating & CubeCL Targets #4–#6 (`pool`, `gemm_cpu`)

Follow-up to [`2026-12-27-cubecl-targets-1-to-4.md`](2026-12-27-cubecl-targets-1-to-4.md) and [`2026-12-27-cubecl-size-and-spd-residual.md`](2026-12-27-cubecl-size-and-spd-residual.md), measured on Apple M3 Max (`FEAT_BF16=1`, `FEAT_FP16=1`) in isolated `--shared` clones (`target/cubecl-hd` at CubeCL `902ef338` + `docs/cubecl-burn/cubecl.patch` + `has_bf16` detection in `clif_isa()`, removed after measurement). All new optimization transforms land default-off per `AGENTS.md` Rule 2; the `FEAT_BF16` guard is unconditional correctness.

## 1. Unconditional `FEAT_BF16` Correctness Guard

ARMv8.6-A `bfcvt`/`bfcvtn`/`bfcvtn2` would `SIGILL` on hardware without `FEAT_BF16`:
- Added `has_bf16` boolean ISA flag (default `false`) in `vendor/cranelift-codegen-meta/src/isa/arm64.rs`, `use_bf16` ISLE constructor in `vendor/cranelift-codegen/src/isa/aarch64/{inst.isle,lower/isle.rs}`, and `("bf16", "has_bf16")` rustc target-feature mapping in `src/lib.rs`.
- Guarded `a64_bfcvt`, `fvdemote_bf16`, and `fvdemote_bf16_pair` lowering rules with `(if-let true (use_bf16))` in `vendor/cranelift-codegen/src/isa/aarch64/lower.isle`.
- Required `has_bf16` in `fn_has_bf16` in `pliron-clif-lower/src/lower.rs` (unconditional correctness guard matching `fn_has_fp16`).
- Verified on `compute_direct` with `has_bf16=true` (`247` `bfcvt*` insns, `414.04 GOPS/s` bf16, `834.09` f16, `408.14` f32).
- Testing `CUBECL_DISABLE_BF16=1 PLIRON_A64_BF16=1` caught an unguarded `fvdemote_bf16` emission at `pliron-clif-lower/src/lower.rs:9295` (`<4 x f32> -> <4 x bf16>` when `pliron-ir-opt/src/types.rs:306` mapped `<4 x bf16>` to `f16x4`). Added an unconditional software fallback using `f32x4_to_bf16_bits` + `unarrow` + low-64-bit `bitcast` when `!self.fn_has_bf16`. *(Note: re-running `compute_direct` with `CUBECL_DISABLE_BF16=1` after this fallback was prevented by host `earlyoom` under `15.9/16.4 GiB` swap from unrelated processes; unit test `bf16_aarch64::rejects_bf16_without_has_bf16` verifies Cranelift rejects all three `bfcvt*` ops with `has_bf16=false`.)*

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
- **(6b) `PLIRON_A64_LOADSINK_USE=1`** (`pliron-clif-opt/src/clifpeep.rs::a64_sink_loads_to_first_use`): v1 stopped at the hoisted `splat(load)` immediately above all 24 `fmla`s (`f32 e2bf55b8` and `f16 3c3021ae` kept all 3 `ldr`s clustered before `fmla` #1). v2 sinks single-use `(load, splat)` pairs together down to the `splat`'s first same-block use within the same effect-free epoch; verified to cut inner-loop `q`-register spills in `aarch64_loadsink_use::gemm_24fma_f32_sinking_cuts_spills`. *(Re-measuring `gemm_cpu` with v2 was blocked by host `earlyoom` under `15.9/16.4 GiB` swap.)*

## 5. New / Updated Unit Tests

- `pliron-clif-opt/tests/bf16_aarch64.rs` — sets `has_bf16=true` on positive tests + adds `rejects_bf16_without_has_bf16`.
- `pliron-clif-opt/tests/elabkeep_sib_mul.rs` — `PLIRON_ELABKEEP_SIB=mul` keeps 2-`imul` and `udiv` subtrees.
- `pliron-clif-opt/tests/aarch64_madd_1use.rs` — multi-use `imul` stays `1 mul + adds`; single-use still folds to `madd`.
- `pliron-clif-opt/tests/aarch64_fmla16_elem.rs` — all 8 lanes of `fmla.8h`, `fmla.4h`, and `fmls.8h` decoded for exact H:L:M and `rm < 16`.
- `pliron-clif-opt/tests/a64_div_nonzero.rs` — `select(x >u 0, x, 1)` and `select(x >s 0, x, 1)` skip trap; negative `select(x >s -1, x, 1)` keeps trap.
- `pliron-clif-opt/tests/aarch64_loadsink_use.rs` — plain-load sinking, store-barrier negative tests, `(load, splat)` pair sinking, and 24-FMA `f32` in-loop `q`-spill reduction.
