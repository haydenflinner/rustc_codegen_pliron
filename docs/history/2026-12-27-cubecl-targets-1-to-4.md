# 2026-12-27: CubeCL AArch64 Targets #1–#3 (bf16, f16, copy_perpendicular) & Target #4 Notes

Disassembly-verified fixes for Targets #1–#3 from [`2026-12-26-cubecl-main-recheck.md`](2026-12-26-cubecl-main-recheck.md), measured on Apple M3 Max (`FEAT_BF16=1`, `FEAT_FP16=1`) in isolated `--shared` clones (`target/cubecl-hd`, removed after measurement). All new passes/lowering gates land default-off per `AGENTS.md` Rule 2; the two ARMv8.0-baseline ISLE rules (`ishl(uwiden_low/high, 16) -> shll/shll2` and `insertlane(extractlane) -> ins v.T[dst], v.T[src]`) are unconditional.

## Summary of Results (Exact Mach-O Code Instructions & Spills)

### Targets #1 (`bf16`) and #2 (`f16`) — `compute_direct` (17 kernels)

Flags tested: `PLIRON_A64_BF16=1 PLIRON_A64_SCALAR_F16=1 PLIRON_VCONST_INSERT=1` (inline `vconst` pool words excluded from `new` code-insn count). CubeCL's built-in `verify(...)` passed on `f32`, `f16`, and `bf16`.

| Kernel | LLVM | Old CLIF | New CLIF | Ratio (old → new) | Spills (LLVM / old / new) | `fcvt`/`bfcvt` (LLVM / old / new) |
|---|---:|---:|---:|---:|---:|---:|
| `bf16 n=4` | 134 | 689 | **194** | `5.14x →` **`1.45x`** (−71.8%) | `3 / 13 →` **`7`** | `16 / 0 →` **`14`** |
| `bf16 n=8` | 185 | 570 | **248** | `3.08x →` **`1.34x`** (−56.5%) | `3 / 13 →` **`11`** | `30 / 0 →` **`29`** |
| `bf16 n=16` | 323 | 1,070 | **433** | `3.31x →` **`1.34x`** (−59.5%) | `14 / 26 →` **`15`** | `61 / 0 →` **`59`** |
| `bf16 n=32` | 596 | 2,123 | **830** | `3.56x →` **`1.39x`** (−60.9%) | `81 / 103 →` **`76`** | `114 / 0 →` **`119`** |
| `bf16 n=1` | 107 | 216 | **155** | `2.02x →` **`1.45x`** | `3 / 9 → 10` | `13 / 0 → 9` |
| `bf16 n=2` | 127 | 384 | **264** | `3.02x →` **`2.08x`** | `7 / 10 → 7` | `14 / 0 → 17` |
| `f16 n=1` | 59 | 98 | **77** | `1.66x →` **`1.31x`** | `1 / 4 → 4` | `0 / 22 →` **`1`** |
| `f16 n=2` | 80 | 135 | **95** | `1.69x →` **`1.19x`** | `3 / 4 → 4` | `0 / 41 →` **`1`** |
| `f16 n=4` | 83 | 155 | **131** | `1.87x →` **`1.58x`** | `1 / 4 → 4` | `0 / 28 →` **`3`** |
| `f16 n=8` | 92 | 199 | **133** | `2.16x →` **`1.45x`** | `1 / 7 →` **`4`** | `0 / 30 →` **`1`** |
| `f16 n=16` | 137 | 350 | **226** | `2.55x →` **`1.65x`** | `9 / 28 →` **`4`** | `0 / 62 →` **`1`** |
| `f16 n=32` | 242 | 693 | **401** | `2.86x →` **`1.66x`** | `41 / 100 →` **`32`** | `0 / 126 →` **`1`** |
| `f32 n=4` | 83 | 119 | **97** | `1.43x →` **`1.17x`** | `1 / 4 → 4` | `0` |
| `f32 n=8` | 124 | 190 | **149** | `1.53x →` **`1.20x`** | `5 / 11 →` **`4`** | `0` |
| `f32 n=16` | 219 | 338 | **260** | `1.54x →` **`1.19x`** | `39 / 38 →` **`33`** | `0` |
| **17-kernel total** | **2,728** | **7,504** | **3,868** | **`2.75x → 1.42x`** (**−48.5%**) | — | — |

- **Target #1 (`bf16`) mechanism**:
  1. `pliron-ir-opt/src/types.rs` only mapped `n == 8` `BF16Type` vectors to `I16X8`, so `<4 x bf16>` returned `None` and was fully scalarized (`689` vs `134`). Under `PLIRON_A64_BF16=1`, `<4 x bf16>` lowers as a native `f16x4` leaf (`shll.4s` / `bfcvtn.4h`).
  2. All `bf16` widths emitted 18 instructions per 4 lanes in the inner loop (`ushll+shl` = 2, redundant double `fcmeq+and+mvn` = 4, software RNE + NaN = 8, `sqxtun+sqxtun2` = 2) and ~10 instructions per scalar `f32 -> bf16` in the prologue, with `0` `bfcvt*` instructions. Added `a64_bfcvt` (`bfcvt h, s`, `0x1E63_4000`), `fvdemote_bf16` (`bfcvtn v.4h, v.4s`, `0x0EA1_6800`), `fvdemote_bf16_pair` (`bfcvtn` + `bfcvtn2`, `0x4EA1_6800`), `fvpromote_bf16` (`shll v.4s, v.4h, #16`), and unconditional `ishl(uwiden_low/high, 16) -> shll/shll2`.
  - **Safety note**: `PLIRON_A64_BF16` emits ARMv8.6-A `bfcvt*` instructions and must stay opt-in until plumbed through a target `FEAT_BF16` flag (e.g. `is_aarch64_feature_detected!("bf16")` in CubeCL `engine.rs`).
- **Target #2 (`f16`) mechanism**:
  1. The `f16` inner loop was already native `fmla.8h` with zero spills and zero `fcvt`s (52 vs LLVM 50 insns on `n=32`).
  2. All `126` `fcvt`s on `n=32` were in the setup because scalar `f16` arithmetic/compare/fma in `lower.rs` always widened through `h2f`/`f2h` despite `has_fp16`. `PLIRON_A64_SCALAR_F16=1` emits native scalar `$F16` ops when `isa_flags.has_fp16()` is true (`fcvt` `126 → 1`).
  3. All `192` `mov.h`s and most of the `100` spills came from constant seed vectors `s0..s3` built by scalar `iconst -> bitcast.f16 -> bitcast.i16 -> insertlane` chains. `PLIRON_VCONST_INSERT=1` (`clifpeep::vconst_insert`, peeking through `bitcast`) folds them to `vconst` loads (`f16 n=32` spills `100 → 32` vs LLVM `41`; `f16 n=16` spills `28 → 4` vs LLVM `9`; `f32 n=16` spills `38 → 33` vs LLVM `39`).

### Target #3 (`copy_perpendicular_t_f32_n_16`) — `cubek contiguous`

Flags tested: `PLIRON_VOVERWRITE_DEAD=1 PLIRON_VCONST_INSERT=1` plus the unconditional AArch64 ISLE `insertlane(extractlane)` rule.

| Kernel | LLVM | Old CLIF | New CLIF | Ratio (old → new) | Spills (LLVM / old / new) |
|---|---:|---:|---:|---:|---:|
| `copy_perpendicular_t_f32_n_16` | 642 | 1,213 | **819** | `1.89x →` **`1.28x`** (−32.5%) | `115 / 329 →` **`108`** (−67.2%) |
| `memory_read_throughput_i_f32_n_16` (4x) | 93–98 | 126–132 | **122–128** | −4 to −9 insns | `9 / 16–17 → 16–17` |

- **Mechanism**: All 16 `accumulators` (`64` `f32x4` vectors) are initialized to `Vector::empty()` outside the `for block` loop and overwritten across all 4 lanes `{0..3}` inside the loop, keeping all 64 loop-carried phis live across the loop (spilling all 32 NEON registers plus 64 `ldr q`/`str q` reload/re-spill pairs). `PLIRON_VOVERWRITE_DEAD=1` (`clifpeep::voverwrite_dead`) severs the innermost dead base of any single-use full-width `insertlane` chain to a fresh `vconst 0`. In parallel, `lower.isle` lowers `insertlane(vec, extractlane(src, src_lane), dst_lane)` directly to `ins v.T[dst], v.T[src]` (eliminating intermediate `mov s_tmp, v[j]` transfers).

### Target #4 (`adaptive_avg_pool2d_direct` & `avg_pool2d_backward`) — Notes

Measured unchanged (0 regressions from Targets #1–#3):
- `adaptive_avg_pool2d_direct_e_f32_ea_f32_n_32`: `258` vs LLVM `170` (`1.52x`), `38` vs `11` spills. Mechanism: all `FastDivmod` fields are loaded up front at the top of the outer loop into `x19..x28`, forcing 5 extra callee-saved `stp`/`ldp` pairs and spilling `x1..x6`, plus 4 redundant `cbz` div-by-zero traps on `max(x, 1)`.
- `avg_pool2d_backward_kernel_e_f32_n_32`: `331` vs LLVM `245` (`1.35x`), `60` vs `30` spills (same up-front `FastDivmod` load clustering).

## Prior Follow-Up Notes (`task_d49678a0b380` / `task_3c292766c5bc`)

- **`merge_blocks` dead-caller audit (post-`f36d23ba`)**: 0 default-on callers remain (`irunroll.rs:1854` removed; `sccp.rs` behind `PLIRON_IR_SCCP=1`; `inline.rs:5229`/`cgupool.rs:2305` behind `PLIRON_INLINE_CLEAN=1`; `inline.rs:5213` behind `PLIRON_INLINE_SIMP=1/2/3`; `cgupool.rs:2964` behind `PLIRON_IR_SCCP=1 && PLIRON_H2S=1`).
- **`popular-zstd` ~1.38M bistable flip**: resolved as a 100% deterministic `argv[0]`/`CARGO_TARGET_DIR` path-string-length layout artifact in `popular-zstd` (reproduced on byte-identical binaries `6ab0b94b690f`/`4d7cd9aeb051`).
- **`sha2` delta from `f36d23ba`**: `+0.21M` (`+0.19%`) from skipping `clean_fn` after `irunroll` (vs `image -33.62M / -7.53%`, `zstd -1.33M`, `ripgrep -15k`).
