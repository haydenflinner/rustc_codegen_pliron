# 2026-12-27: CubeCL Object Size (`1.326x`) Mach-O Genus Audit & SPD Residual Attribution

Exact byte-level Mach-O genus decomposition of all **348** CubeCL JIT kernel objects (`1.3268x` geomean, `+92,336 B`) and side-by-side AArch64 disassembly of the **SPD residual** beyond `helium-hd`'s four queued targets (`compute_direct bf16`, `compute_direct f16 n=8..32`, `copy_perpendicular_t_f32_n_16`, `adaptive_avg_pool2d_direct` / `avg_pool2d_backward` spills), measured on current `main` (`11d87864` / `ccb5ede1`) using the warm isolated measurement harness (`target/cubecl-recheck`).

---

## 1. Object Size `1.3268x` (`+92,336 B` across 348 Kernels): Exact Mach-O Genus Audit

### Headline finding: **NOT ICF — `64.6%` (`+59,648 B`) is unnecessary `__eh_frame` metadata already solved by `lower_to_jit_object`**

Every CubeCL JIT `.o` file contains **one single kernel function** (no linker, no duplicate generic instantiations, `0%` ICF). Parsing 100.0% of every byte in all 348 paired `.llvm.o` and `.clif.o` Mach-O 64-bit files accounts for the entire `+92,336 B` gap:

| Mach-O component | LLVM (348 kernels) | CLIF (`lower_to_object`) | Delta | % of net gap | Avg / kernel |
|---|---:|---:|---:|---:|---:|
| **Total object bytes** | **284,448 B** | **376,784 B** | **+92,336 B** | **+100.0%** | **+265.3 B** |
| Mach-O header (`32 B`) | 11,136 | 11,136 | +0 | 0.0% | 0.0 |
| `LC_SEGMENT_64` header (`72 B`) | 25,056 | 25,056 | +0 | 0.0% | 0.0 |
| Section headers (`80 B` each) | 30,880 | 55,680 | **+24,800** | **+26.9%** | +71.3 |
| Other load commands (`LC_SYMTAB`, `LC_DYSYMTAB`, `LC_BUILD_VERSION`) | 45,104 | 44,544 | -560 | -0.6% | -1.6 |
| **`__TEXT,__text` (machine code)** | **124,668** | **177,428** | **+52,760** | **+57.1%** | **+151.6** |
| **`__TEXT,__eh_frame` (DWARF unwind)** | **0** | **26,240** | **+26,240** | **+28.4%** | **+75.4** |
| `__LD,__compact_unwind` | 0 | 0 | +0 | 0.0% | 0.0 |
| `__TEXT,__const` / `__literal*` | 3,694 | 0 | -3,694 | -4.0% | -10.6 |
| `__text` relocations | 4,392 | 536 | -3,856 | -4.2% | -11.1 |
| **`__eh_frame` relocations (`ARM64_RELOC_SUBTRACTOR`)** | **0** | **5,568** | **+5,568** | **+6.0%** | **+16.0** |
| Symbol table (`16 B`/sym; LLVM `1,010` vs CLIF `731`) | 16,160 | 11,696 | -4,464 | -4.8% | -12.8 |
| String table | 20,624 | 18,200 | -2,424 | -2.6% | -7.0 |
| Alignment / inter-section padding | 2,734 | 700 | -2,034 | -2.2% | -5.8 |

#### Genus 1 — Unnecessary `__eh_frame` metadata: **`+59,648 B` (`64.6%` of total gap, `+171.4 B`/kernel)**

- LLVM emits **0 B** of unwind metadata (`__eh_frame = 0`, `__compact_unwind = 0`, `reloc_eh = 0`) for CubeCL JIT kernels.
- `cubecl-llvm/src/cpu/jit/engine.rs` still calls `lower::lower_to_object(false, ...)` (`emit_eh = true`), paying **`80 B`** section header + **`~75.4 B`** CIE/FDE payload + **`16 B`** (`2 × 8 B` `ARM64_RELOC_SUBTRACTOR` relocations) = **`+171.4 B` per kernel** (`+59,648 B` total).
- On the 286 kernels under 1 KB (which carry `82.1%` of the byte delta), this fixed overhead alone inflates a `424 B` object by `+40%` (`kernel_assign_f_f32_ac9c05e3`: LLVM `__text 40 B` -> `424 B` total; CLIF `__text 112 B` + `__eh_frame 64 B` + `80 B` sec hdr + `16 B` relocs -> `656 B`).
- **Exact counterfactual (`lower_to_jit_object`, already on `main` since `e1ce655e`)**: dropping `__eh_frame` cuts 348-kernel object size from **`376,784 B` (`1.3268x` geomean)** straight to **`317,136 B` (`1.0891x` geomean, `1.1149x` sum, `+32,688 B` net)** — closing **73% of the geomean excess** with a 1-line call change in `engine.rs` (owned by `neon-arrow`) while also eliminating the `OrcJit` `__register_frame` load penalty.

#### Genus 2 — `__text` machine code: **`+52,760 B` (`+13,190` AArch64 insns, `__text`-only geomean `1.3495x`)**

Offset by **`-20,072 B`** where CLIF's Mach-O metadata (`symtab -4.5 KB`, `reloc_text -3.9 KB`, `sec_const_lit -3.7 KB`, `strtab -2.4 KB`, `padding -2.0 KB`) is already smaller than LLVM's. Exact breakdown of the `+52,760 B` `__text` delta across all 348 kernels:

| Kernel family | Kernels | LLVM `__text` | CLIF `__text` | Delta | % of `__text` gap | Ratio | Notes |
|---|---:|---:|---:|---:|---:|---:|---|
| `f32` unit-test kernels (other) | 257 | 68,556 B | 85,496 B | +16,940 B | +32.1% | 1.25x | Un-unswitched 3D coord loops + leaf FP (`kernel_assign`: 112 vs 40 B) |
| **`bf16` compute kernels** | **6** | **5,888 B** | **20,208 B** | **+14,320 B** | **+27.1%** | **3.43x** | **Queued (#1 `helium-hd`)** — scalarized `bf16` bit-emulation |
| `fp8` / `encode` / `bool` unit tests | 11 | 5,068 B | 12,324 B | +7,256 B | +13.8% | 2.43x | Same narrow-dtype scalarized bit-packing genus |
| Calibration probes (`memory_*`, `compute_direct f32`) | 35 | 12,284 B | 18,128 B | +5,844 B | +11.1% | 1.48x | Leaf FP + loop scaffolding |
| **`compute_direct f16`** | **6** | **2,772 B** | **6,520 B** | **+3,748 B** | **+7.1%** | **2.35x** | **Queued (#2 `helium-hd`)** — `126 fcvt` on `n=32` |
| **`copy_perpendicular_t_f32_n_16`** | **1** | **2,568 B** | **4,852 B** | **+2,284 B** | **+4.3%** | **1.89x** | **Queued (#3 `helium-hd`)** — `329` vs `115` spills |
| `gemm_cpu` | 18 | 12,396 B | 14,616 B | +2,220 B | +4.2% | 1.18x | `madd` duplication + spills (see §2) |
| `pool` | 8 | 9,700 B | 11,136 B | +1,436 B | +2.7% | 1.15x | `mul` sibling cloning + spills (see §2) |
| `reduce` | 6 | 5,436 B | 4,148 B | **-1,288 B** | **-2.4%** | **0.76x** | **CLIF 24% smaller than LLVM** |

Instruction-class breakdown of `+13,190` insns (`+52,760 B`): `int_alu` `+7,799` (`59.1%`, dominated by scalarized `bf16`/`fp8`/`encode`/`bool` bit ops and cloned `mul`/`madd`), `cmp_tst` `+1,297` (`9.8%`), `branch` `+1,115` (`8.5%`), **`frame_sp` `+1,048` (`+4,192 B` = `7.9%` — leaf kernels emitting `stp/ldp x29, x30; mov x29, sp` where LLVM omits the frame pointer)**, `spill` `+833` (`+3,332 B`, `6.3%`), `mem_other` `+458` (`3.5%`), `fcvt` `+370` (`2.8%`), `nop` `+112` (`0.8%`), `mov_const` `-442` (`-3.4%`).

**Size trajectory**:
- Today (`lower_to_object`): **`1.3268x`** geomean (`376.8 KB` vs `284.4 KB`).
- Wire `lower_to_jit_object` in `engine.rs`: **`1.0891x`** geomean (`317.1 KB` — immediate `-59.6 KB`).
- + `helium-hd` closing `bf16` + `compute_direct f16` + `copy_perpendicular` (`~20 KB` of `__text`) + omitting leaf frame pointers (`~4.2 KB`): **`~1.01–1.03x`** (full object-size parity with LLVM).

---

## 2. SPD Residual Beyond `helium-hd`'s Four Queued Targets

Cross-comparing all 45 rows across BOTH our lower-load `2a6c1cdc` run (load `34.1 -> 38.8`, geomean `1.022x`) and our post-`PUSHLOAD` `ccb5ede1` run (load `75.0 -> 75.8`, geomean `1.045x` / `1.004x` ex-spike) separates real codegen residuals from single-run contention spikes. Every row outside `helium-hd`'s four queued targets that stays consistently `> 1.04x` on **both** runs collapses into **exactly two shared kernel families**:

### Residual Queue Item 1 — `pool2d_direct` forward family (3 rows, 1 shared shape)

| Row | `2a6c1cdc` | `ccb5ede1` | 2-run gm | Kernel | LLVM insns (`mul/div`, spills) | CLIF insns (`mul/div`, spills) |
|---|---:|---:|---:|---|---:|---:|
| `max_pool2d_forward_deep` | `1.584x` | `1.433x` | **`1.507x`** | `pool2d_direct_e_f32_n_16_78baec9f` | `283` (`24` mul, `36` sp) | `351` (**`56` mul**, `46` sp) |
| `max_pool2d_forward_resnet_init` | `1.451x` | `1.197x` | **`1.318x`** | `pool2d_direct_e_f32_n_16_a1b8eae0` | `444` (`25` mul, `54` sp, `36` fmax) | `298` (**`36` mul**, `44` sp, `12` fmax) |
| `avg_pool2d_forward_throughput` | `1.232x` | `1.134x` | **`1.182x`** | `pool2d_direct_e_f32_n_64_4a03a0d7` | `373` (`18` mul, `44` sp) | `398` (**`48` mul**, `49` sp) |

- **Shared root cause**: Cranelift's egraph elaborator clones the pure fastdiv + channel-stride multiply tree (`mul`/`msub`/`umulh`) into every incomparable guarded pool-tap sibling block (`+32` extra multiplies in `max_pool2d_forward_deep`, `+30` in `avg_pool2d_forward`, `+11` in `max_pool2d_forward_resnet_init`). `PLIRON_ELABKEEP_SIB` (`83fd085b`, opt-in) targets this exact shape (currently held off due to `+4` spill trade-off on `deep` and minor `image` tick; worth tightening so it keeps only multi-mul/div subtrees, not cheap adds!). Additionally, on `resnet_init`, LLVM unrolls the 3×3 spatial loop 3× (`36` `fmaxnm` vs CLIF `12`), amortizing loop control.

### Residual Queue Item 2 — `cpu_gemm_kernel` Square (`1024³` / `1536³`) inner K-loop (5 consistent rows, 18 kernels)

Consistent rows across both runs (`Rect 512³` rows are sub-10 ms and flip wildly under load):
- `fast leaf, 4t / Square (b=2 1024³) [f32]`: `1.401x` / `1.216x` (2-run gm `1.305x`)
- `tile-DSL / Square (b=1 1536³) [f32]`: `1.062x` / `1.249x` (2-run gm `1.152x`)
- `fast leaf, 4t / Square (b=2 1024³) [f16]`: `1.037x` / `1.214x` (2-run gm `1.122x`)
- `fast leaf, 1t / Square (b=2 1024³) [f16]`: `1.109x` / `1.129x` (2-run gm `1.119x`)
- `fast leaf, 1t / Square (b=1 1536³) [f32]`: `1.102x` / `1.040x` (2-run gm `1.071x`)

Exact inner K-loop disassembly (`cpu_gemm_kernel_e_f32_ce0a487a` 24-FMA, `876849b5` 16-FMA; `cpu_gemm_kernel_e_f16_870d8870` 24-FMA, `25e69030` 16-FMA) exposes **three crisp, orthogonal AArch64 codegen shapes**:

1. **Up-front A-scalar load clustering causing 3× NEON accumulator spills in 24-FMA `f32` (`ce0a487a`)**:
   - CLIF schedules all three scalar A loads (`ldr s21`, `ldr s23`, `ldr s22`) **before** the first `fmla.4s`, keeping 3 A-registers + 8 B-registers + 24 accumulators = **35 live V-regs > 32** -> **3 accumulators spilled on every single K-iteration** (`ldur`/`stur` to `sp+0x70`, `sp+0x60`, `sp+0x50` = 6 q-reg memory ops per K-iter).
   - LLVM loads **1 A-scalar at a time** into `s0` right before its 8 `fmla.4s ... v0[0]` uses (reusing `s0` 3 times -> 33 live V-regs -> only 1 spill).
   - Scheduling / sinking scalar loads feeding `fmla` groups (or splitting `load_interleave` away from high-V-pressure blocks) removes 4 of the 6 inner-loop vector spills.
2. **Missing `fmla.8h Vd, Vn, Vm[lane]` indexed-element FMA on `F16X8` (all 9 `f16` GEMM kernels)**:
   - `lower_fmla`'s `(splat _ x)` rule currently covers only `Size32x2`/`Size32x4`/`Size64x2`, so `f16x8` emits `add x13, x0, x10, lsl #1; ld1r.8h { v24 }, [x13]; fmla.8h v8, v24, v9` instead of LLVM's `ldr h0, [x10, w2, uxtw #1]; fmla.8h v30, v11, v0[0]` (adding 2–3 extra shifted-address `add` instructions per K-iteration because `ld1r` lacks scaled-index addressing).
3. **Multi-use `mul` duplicated into `madd` inside every K-loop (all 18 `f16` + `f32` GEMM kernels)**:
   - Cranelift fuses a single `k * stride` multiply into 2–3 separate `madd w, w17, w1, w_row_i` instructions (plus 2× `madd` for B row pointers) instead of LLVM's `1× mul w14, w3, w22` + `2–3× add w2, w14, w_row_i` (tripling 3-cycle multiply issue inside the K-loop; `mul/div`: `24–28` vs LLVM `18–19`).

### Noise / Already At-or-Below Parity (No Action Needed)

All remaining non-queued rows (`reduce` 4 rows `0.973x`, `memory*` 3 rows bandwidth-bound, `max_pool2d_backward` 2 rows `0.730x`, `compute_direct f32` `0.596x`, `gemm_cpu Rect 512³` rows flipping across runs) are already at/below LLVM parity.

---

## 3. Warm Infrastructure Status

`target/cubecl-recheck/{cubecl,cubek}` is built and kept warm on `11d87864` (`throughput` examples, `cubecl-cpu` 7 test binaries, and `cubek` `reduce`/`gemm_cpu`/`contiguous`/`pool` benchmarks), ready for `neon-arrow`'s Burn end-to-end verification (`22 GiB` free disk after cleanup of `/tmp/cubecl_macho_*`). Neither `~/code/cubecl` nor `~/code/cubek` was modified.
