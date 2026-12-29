# 2026-12-28 — `tourn` (`enclosure-net`) `N=64` Batch-Inference Attribution & Disassembly Handoff (`f8a1efd2`)

Complete layer-by-layer measurement, exact 28-kernel inventory, AArch64 disassembly comparison, and CLIF/IR root-cause attribution for the `tourn` (`~/code/tourn/training/burn`, `enclosure-net` `27×96×4h64`, `weights/enclosure-champion.mpk`) `N=64` deterministic no-autotune CPU inference regression on macOS AArch64 (Apple M3 Max, `origin/main` `f8a1efd2`, patched `burn d81fd7b09` / `cubecl ffcd704b8` / `cubek b5c1f785`). Measured in an isolated APFS clone (`/tmp/tourn-bench`, removed after measurement; owner's `~/code/tourn` untouched) using a single dual-backend release binary (`--no-default-features --features cpu-llvm,fusion`, `[throughput] disable_probes = true`) toggled via `CUBECL_PLIRON_CLIF=1` vs unset.

---

## Executive Verdict & Direct Answer on `matmul_entry_lhs_f32` (`0` vs `1,024 fmla`)

1. **`matmul_entry_lhs_f32` is NOT executed in `tourn` `N=64` inference (`0` of `28` compiled kernels).** With deterministic no-autotune `ConvStrategy::Direct`, all 11 convolutions in `enclosure-net` dispatch to **3 instantiations of `cubek-convolution`'s `direct_conv2d_kernel`**, and the 3 small value-head `Linear` layers (`361→128`, `128→64`, `128→1`) use `plane_composition_kernel` / `unit_composition_kernel`. (`matmul_entry_lhs_f32` belongs to `cubek-matmul` `Simple Unit` / autotuned implicit-GEMM, not deterministic `tourn` `N=64`.)
2. **Where `fmla.4s` IS and IS NOT missing:**
   - The #1 dominant kernel — **`direct_conv2d_kernel_e_f32_acc_f32_nin_16_nout_16_d1d9aded`** (`8×` trunk `Conv2d([96,96],[3,3],Same)`) — **already emits all `64` `fmla.4s`** (exact parity with LLVM's `64` `fmla.4s`). Its **`1.520×` quiet-min slowdown** (`23.74` vs `15.62 ms` per conv, `~+65 ms` across 8 layers) is caused by **Cranelift egraph lazy elaboration** creating **two live-range explosions**: (a) hoisting all 20 `load.f32x4`s ahead of all 16 `fma`s inside each inner `in_c` loop (`24 → 36` live NEON regs), and (b) lazily sinking the 3 pure horizontal-sum epilogues of `bi=0,1,2` past loops #2–#4 into the final store block (holding `48` extra `f32x4` accumulators live across later loops → **`1,416 B` spill frame** and **`8/10/12/16 = 46` stack spills/reloads per inner-loop iteration** vs LLVM's **`0/0/0/0`**).
   - **Bonus discovery for `gemm_cpu` too:** `PLIRON_A64_LOADSINK_USE=1` already sinks those intra-block loads (eliminating 100% of spills in loops #1 and #2: `8/10 → 0/0`), **but Cranelift's compile-path `egraph_pass()` (`vendor/cranelift-codegen/src/context.rs:278`) runs AFTER `a64_loadsink` and re-hoists every sunk load back above the `fma`s.** Adding `PLIRON_COMPILE_EGRAPH=0` alongside `PLIRON_A64_LOADSINK_USE=1` immediately cuts `conv96` quiet min **`23.74 → 17.98 ms` (`-24.3%`, `1.520× → 1.151×`)** and `trunk` quiet min **`351.37 → 322.87 ms` (`1.132× → 1.041×`, median `0.989×`)** — also explaining why `a64_loadsink` v2 appeared inert on `gemm_cpu` (`docs/history/2026-12-27-cubecl-targets-4-to-6.md` §4).
   - Where **`fmla.4s` IS genuinely `0` vs vectorized**:
     - **`direct_conv2d_kernel_e_f32_acc_f32_nin_1_nout_16_29db11e1`** (`inp` `Conv2d([27,96],[3,3],Same)`, **`3.024×` quiet min / `2.028×` med / `1.673×` insns**): `0` vs `4` `fmla.4s` (`81` vs `30` insns/iter — `16×` scalar `extractlane + fmadd + insertlane` updating 4 `f32x4` accumulators lane-by-lane).
     - **`plane_composition_kernel_ea_f32_el_f32_er_f32_e_f32_vo_1_09f7292d`** (head `Linear`/reduction): `0` vs `16` `fmla.4s` (`64` scalar `fmadd` + `107` lane `mov`s).
3. **Two additional surgical wins exposed by the full 28-kernel audit:**
   - **`direct_conv2d_kernel_e_f32_acc_f32_nin_1_nout_1_31e30a1f`** (`pconv` `96→49 1×1`, `1.266×` min / `1.469×` med / `1.862×` insns): `loopvec` refuses with `no stores` (`loopvec.rs:2550`) because `upd_decomp` (`loopvec.rs:1527`) only matches binary `Fadd`/`Fmul`, missing ternary `Opcode::Fma` (`llvm.fmuladd.f32`).
   - **`elemwise_fuse_2893d959` (`relu`, `76 → 269` insns, `3.54×`) and `elemwise_fuse_25986631` (`add+relu`, `128 → 308` insns, `2.41×`)**: CubeCL emits `icmp ne (zext <16 x i1> (fcmp ole x, 0) to <16 x i8>), zero` into `select`, and `vselect_fuse` (`scalarize.rs:649-692`) rejects the `i8` `ICmpOp` via `!is32(ctx, ea)`, scalarizing all 16 lanes (`16× fcmp + 16× cset + 16× fcsel + 24× umov.b + 37 stack ops`) instead of `4× fcmge.4s + 4× bit.16b`.

---

## 1. Layer-by-Layer `N=64` Timing & Hardware PMU Breakdown (`f8a1efd2`)

### 1.1 Quiet-Host Interleaved Wall Time (5 outer reps × 3 inner reps = 15 samples/side, load `6.1`)

`LS+noEG` = `PLIRON_A64_LOADSINK_USE=1 PLIRON_COMPILE_EGRAPH=0` (diagnostic probe proving the compile-path egraph re-hoist bug; not a recommended global flag since `COMPILE_EGRAPH=0` hurts non-conv kernels).

| Stage (`N=64`, `27×96×4h64`) | Count in `Net` | LLVM `min` (`med`) ms | CLIF default `min` (`med`) ms | Default `C/L` `min` (`med`) | `LS+noEG` `min` (`ratio`) ms | Dominant Kernel(s) |
|---|---:|---:|---:|---:|---:|---|
| **`full_forward`** | `1×` | `407.79` (`445.94`) | `438.13` (`526.35`) | **`1.074×` (`1.180×`)** | **`426.70` (`1.046×`)** | All 28 kernels below |
| **`trunk` (`4× ResBlock`)** | `1×` | `310.29` (`410.01`) | `351.37` (`452.85`) | **`1.132×` (`1.104×`)** | **`322.87` (`1.041×`; `0.989×` med)** | `8× conv96`, `8× gn96`, fused `relu` |
| **`conv96` (`96→96 3×3 Same`)** | `8×` | `15.62` (`25.74`) | `23.74` (`29.31`) | **`1.520×`** (`1.138×`) | **`17.98` (`1.151×`, `-24.3%`)** | `direct_conv2d_..._nin_16_nout_16_d1d9aded` |
| **`conv27` (`27→96 3×3 Same`)** | `1×` | `12.49` (`22.56`) | `37.76` (`45.75`) | **`3.024×`** (`2.028×`) | `36.46` (`2.920×`) | `direct_conv2d_..._nin_1_nout_16_29db11e1` |
| **`pconv` (`96→49 1×1`)** | `1×` | `10.26` (`12.85`) | `12.99` (`18.88`) | **`1.266×`** (`1.469×`) | `15.66` (`1.526×`) | `direct_conv2d_..._nin_1_nout_1_31e30a1f` |
| **`gn96` (`GroupNorm(8,96)`)** | `8×` | `6.09` (`9.21`) | `7.48` (`17.81`) | `1.228×` (`1.932×`) | **`5.56` (`0.914×`)** | `unit_composition_vo_4`, `elemwise_fuse_*` |
| **`vconv` (`96→1 1×1`)** | `1×` | `2.13` (`4.65`) | `1.82` (`3.06`) | `0.854×` (`0.657×`) | `1.94` (`0.913×`) | `direct_conv2d_..._nin_1_nout_1_31e30a1f` |

*Quiet-min gap accounting (`+30.3 ms` net on `full_forward`, `+41.1 ms` on `trunk`, `+93 ms` raw isolated conv sum):*
- `8× conv96`: `8 × +8.12 ms = +65.0 ms` (cut to `+18.9 ms` by `LS+noEG` alone!)
- `1× conv27`: **`+25.27 ms` (`3.024×`)**
- `1× pconv`: `+2.73 ms` (`1.266×` min, `+6.03 ms` / `1.469×` med)
- Output equivalence across all 12 stages verified (`max|Δchk| ≤ 1.2e-5` on `pconv`, `6.0e-6` on `full_forward`, `0.0` on `conv96`/`conv27`/`trunk`).

### 1.2 Per-Invocation PMU Delta (`(reps=6 − reps=1) / 5`, `/usr/bin/time -l`)

*(Note: CubeCL's 14-thread CPU worker pool spin-waits on barriers, so absolute PMU counts include spin-wait noise under load; ratios across the isolated single-op stages still match the static disassembly ratios closely.)*

| Stage | LLVM B-ins/it | CLIF B-ins/it | `C/L` insns | LLVM B-cyc/it | CLIF B-cyc/it | `C/L` cycles |
|---|---:|---:|---:|---:|---:|---:|
| `full` | `35.636` | `39.577` | `1.111×` (`+3.94B`) | `23.736` | `24.327` | `1.025×` |
| `trunk` | `33.692` | `37.878` | `1.124×` (`+4.19B`) | `23.533` | `25.048` | `1.064×` |
| `conv96` (`×8`) | `2.922` | `3.272` | **`1.120×`** (`+0.35B` × 8 = `+2.80B`) | `1.363` | `1.538` | **`1.129×`** |
| `conv27` (`×1`) | `2.161` | `3.616` | **`1.673×`** (`+1.46B`) | `1.117` | `1.663` | **`1.489×`** |
| `pconv` (`×1`) | `1.089` | `2.027` | **`1.862×`** (`+0.94B`) | `0.634` | `0.967` | **`1.524×`** |
| `vconv` (`×1`) | `0.434` | `0.657` | **`1.515×`** (`+0.22B`) | `0.331` | `0.538` | **`1.626×`** |
| `gn96` (`×8`) | `1.120` | `1.063` | `0.949×` | `0.908` | `0.806` | `0.888×` |

*`PLIRON_INSLOAD=1` probe:* No effect on `tourn` `N=64` (none of the 3 `direct_conv2d_kernel`s use contiguous `insertlane(load.f32)` chains; `conv27` uses strided `stride_oc` weight loads into `extractlane+fma+insertlane`, and `conv96` already uses `load.f32x4`).

---

## 2. Complete 28-Kernel Disassembly Census (`full_forward`, `N=64`)

Every kernel compiled during `Net::forward(N=64)` (LLVM ORC vs CLIF, `.o` bytes, AArch64 instruction counts via `llvm-objdump -d --no-show-raw-insn`):

| Kernel | Stage(s) | `.o` B (`L → C`) | Insns (`L → C`) | `fmla.4s` (`L → C`) | `fmadd` (`L → C`) | `vfp` (`L → C`) | `sfp` (`L → C`) | Stack ops (`L → C`) | Lane shuf (`L → C`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`direct_conv2d_..._nin_16_nout_16_d1d9aded`** | **`8×` trunk conv** | `4568 → 5936` (`1.30×`) | **`1038 → 1385`** | `64 → 64` | `0 → 0` | `64 → 0` | **`0 → 256`** | **`162 → 334`** | `80 → 0` |
| **`direct_conv2d_..._nin_1_nout_16_29db11e1`** | **`1×` `inp` conv** | `1360 → 1584` (`1.16×`) | **`236 → 297`** | **`4 → 0`** | **`0 → 16`** | `0 → 0` | `0 → 0` | `51 → 47` | `0 → 0` |
| **`direct_conv2d_..._nin_1_nout_1_31e30a1f`** | **`pconv` + `vconv`** | `1536 → 1152` (`0.75×`) | `280 → 190` | `0 → 0` | `1 → 1` | **`5 → 0`** | `20 → 0` | `53 → 38` | `0 → 0` |
| **`elemwise_fuse_2893d959`** | **`relu` (`<16xf32>`)** | `680 → 1440` (`2.12×`) | **`76 → 269`** | `0 → 0` | `0 → 0` | `0 → 0` | `0 → 0` | **`5 → 48`** | **`0 → 24`** |
| **`elemwise_fuse_25986631`** | **`add+relu` (`<16xf32>`)** | `888 → 1592` (`1.79×`) | **`128 → 308`** | `0 → 0` | `0 → 0` | `4 → 4` | `0 → 0` | **`15 → 54`** | **`0 → 24`** |
| **`plane_composition_..._vo_1_09f7292d`** | **head `Linear`/red** | `1184 → 1632` (`1.38×`) | **`190 → 308`** | **`16 → 0`** | **`0 → 64`** | `1 → 0` | `4 → 8` | `23 → 27` | `24 → 0` |
| `elemwise_fuse_dbbadf67` | head softmax/exp | `1448 → 2136` (`1.48×`) | `267 → 444` | `28 → 32` | `0 → 0` | `36 → 32` | `0 → 0` | `21 → 21` | `10 → 10` |
| `elemwise_fuse_9eccbb9b` | trunk fused GN+res | `1008 → 1208` (`1.20×`) | `158 → 212` | `0 → 0` | `0 → 0` | `0 → 0` | `2 → 2` | `15 → 24` | `0 → 0` |
| `elemwise_fuse_5d672b23` | trunk fused GN+relu | `848 → 1000` (`1.18×`) | `117 → 160` | `0 → 0` | `0 → 0` | `0 → 0` | `1 → 1` | `9 → 20` | `0 → 0` |
| `elemwise_fuse_65885a14` | trunk fused GN | `904 → 1040` (`1.15×`) | `131 → 169` | `0 → 0` | `0 → 0` | `0 → 0` | `2 → 2` | `13 → 22` | `0 → 0` |
| *Remaining 18 kernels* (`copy_kernel*`, `unit_composition*`, `kernel_binop*`, `zeros_array`, other `elemwise_fuse*`) | parity or smaller on CLIF (`0.76×–1.11×` `.o` bytes) | — | — | — | — | — | — | — | — |

---

## 3. Target-by-Target Disassembly & CLIF Root-Cause Attribution (for `helium-hd`)

### Target 1 (P0): `direct_conv2d_kernel_e_f32_acc_f32_nin_16_nout_16_d1d9aded` (`8×` trunk `Conv2d 96→96 3×3 Same`)

**Impact:** `1.520×` quiet min (`23.74` vs `15.62 ms`), `+2.80B` insns across 8 layers (`71%` of net delta).

**Source shape (`cubek-convolution/src/kernels/forward/direct.rs`):** `vector_size_in=16`, `vector_size_out=16`, `accumulate_components=true`, `channel_block=4` (NEON `32` regs). Unrolled `for bi in 0..4`: each block maintains `partials: [Vector<f32, 16>; 4]` (`16` `f32x4` accumulators), runs the `3×3 × in_c` loop (`in_c` stepped by `16`, `6` steps per spatial tap), then horizontally reduces `partials[0..4]` into `sum[4*bi .. 4*bi+4]`.

**Per-loop spill count across the 4 `bi` inner `in_c` loops (`(insns, stack_ops)`):**

| Variant | Total insns | Total `sp` ld/st | Loop #1 (`bi=0`) | Loop #2 (`bi=1`) | Loop #3 (`bi=2`) | Loop #4 (`bi=3`) | Sum inner spills |
|---|---:|---:|---:|---:|---:|---:|---:|
| **LLVM** | `1,038` | `98 / 64` (`162`) | `(45, 0)` | `(47, 0)` | `(49, 0)` | `(47, 0)` | **`0`** |
| **CLIF default** | `1,385` | `189 / 145` (`334`) | `(52, 8)` | `(54, 10)` | `(56, 12)` | `(61, 16)` | **`46`** |
| `PLIRON_A64_LOADSINK_USE=1` (alone) | `1,381` | `185 / 143` (`328`) | `(52, 8)` | `(54, 10)` | `(56, 12)` | `(60, 16)` | **`46`** *(undone!)* |
| **`PLIRON_A64_LOADSINK_USE=1 + PLIRON_COMPILE_EGRAPH=0`** | `1,416` | `166 / 119` (`285`) | **`(52, 0)`** | **`(52, 0)`** | `(56, 4)` | `(62, 10)` | **`14`** |

#### Exact Mechanism 1a — Egraph Intra-Block Load Clustering + Compile-Path Egraph Undoing `a64_loadsink`
Tracing `PLIRON_CLIF=direct_conv2d` step-by-step on `block53` (inner `in_c` loop) shows the exact step where interleaving broke:
```text
[1..5] after jumpthread..slotprom : LLLLLLLL FFFF LLLL FFFF LLLL FFFF LLLL FFFF  (peak 24 NEON regs <= 32)
[6]    after egraph               : LLLLLLLLLLLLLLLLLLLL FFFFFFFFFFFFFFFF        (peak 36 NEON regs >  32)
```
Because `load.f32x4 notrap` is a skeleton instruction and `fma` is pure, Cranelift's egraph elaborator emits all `20` `load.f32x4`s (`4` input + `16` weights) before elaborating all `16` `fma.f32x4`s at `brif`.

Side-by-side inner `in_c` loop (LLVM `0x808..0x8b8`, 45 insns, **0 spills** vs CLIF `0x31c..0x3e8`, 52 insns, **8 spills**):
```asm
; LLVM: loads input (q0..q3), then interleaves 1 channel (q4..q7) + 4x fmla.4s (reusing q4..q7!)
  818: ldp  q0, q1, [x23]          ; input[0..7]
  81c: ldp  q2, q3, [x23, #0x20]   ; input[8..15]
  82c: ldp  q4, q5, [x23]          ; weight[ch0][0..7]
  830: ldp  q6, q7, [x23, #0x20]   ; weight[ch0][8..15]
  834: fmla.4s v18, v7, v3
  838: fmla.4s v22, v6, v2
  83c: fmla.4s v9,  v5, v1
  840: fmla.4s v10, v4, v0
  ... (repeats 3x reusing q4..q7; 0 stack ops!)

; CLIF default: loads ALL 20 q-regs up front (0x328..0x37c), forcing accumulator spills (0x3a4..0x3e0)
  328: ldp  q27, q28, [x2]         ; input
  32c: ldp  q30, q31, [x2, #0x20]
  348..37c: 8x ldp (q3,q4,q16,q18, q21,q22,q25,q10, q11,q13,q14,q15, q17,q20,q24,q9) ; ALL 16 weight regs live!
  384..3a0: 8x fmla.4s ...
  3a4: ldr  q20, [sp, #0x420]      ; SPILL RELOAD inside inner loop!
  3a8: fmla.4s v20, v27, v21
  3ac: ldr  q17, [sp, #0x4b0]
  3b0: str  q20, [sp, #0x420]      ; SPILL STORE inside inner loop!
  3b4: fmla.4s v17, v28, v22
  3b8: str  q17, [sp, #0x4b0]
  ... (+2 more spilled accumulators at 0x3cc..0x3e0)
```
**Why `PLIRON_A64_LOADSINK_USE=1` did nothing alone:** `s_a64_loadsink` runs at the end of `pliron-clif-opt::pipeline` (`pipeline.rs:8821`), **before** Cranelift's compile-path `egraph_pass()` (`vendor/cranelift-codegen/src/context.rs:278`), which re-hoists all sunk loads back above the `fma`s! Proof: running `PLIRON_A64_LOADSINK_USE=1 PLIRON_COMPILE_EGRAPH=0` drops Loop #1 & Loop #2 spills to `0 / 0` and speeds up `conv96` quiet min by **`-24.3%`** (`23.74 → 17.98 ms`).
- **Actionable fix 1a:** Run `a64_loadsink` **after** the final compile-path egraph (or suppress redundant compile-path egraph re-elaboration when `pliron-clif-opt` already ran `egraph2`, or make `elaborate.rs` preserve load-before-use placement in load-heavy blocks). Also note in `ls_noeg` (`0x3b0..0x42c`) that sinking individual `load.f32x4`s to each `fma` broke `ldp q, q` pairing into `ldur q` — sinking a 4-load sibling group together to right before the group's first `fma` keeps `ldp q, q` paired *and* keeps peak live regs at `24`.

#### Exact Mechanism 1b — Egraph Inter-Loop Sinking of Pure Horizontal Reductions (`1,416 B` Spill Frame, Remaining `4 / 10` Spills in Loops #3–#4)
Even with `LS+noEG`, Loops #3 and #4 still spill `4` and `10` stack ops, and `PLIRON_REMARKS` reports `frame layout: spills=1416`. Tracing `fadd` block placement in `PLIRON_CLIF=direct_conv2d`:
```text
[1..5] after jumpthread..slotprom : fadd blocks = [('block11', 64), ('block23', 64), ('block35', 64), ('block47', 64)]
[6]    after egraph               : fadd blocks = [('block47', 256)]
[36]   after egraph               : fadd blocks = [('block58', 256)]
```
Because the `bi=0, 1, 2` horizontal reductions (`64` `fadd`s each, reducing `16` `f32x4` partial sums → `4` scalar channels inserted into `sum`) are pure and only consumed by the single final `output.write(sum)` store after `bi=3`, **Cranelift's egraph lazily sank all three epilogues past subsequent `3×3 × in_c` loop nests into `block58`!**
- Consequently, all **`4 × 16 = 64` `f32x4` partial-sum vectors** stay live simultaneously until after Loop #4 (`0xc14..0xc38` reloads `bi=0,1,2` partials from `[sp, #0x1a0..#0x3d0]` right after Loop #4 exits!), forcing `768+ B` of spill frame and pinning ~10 cold `bi=0,1,2` `partials` in NEON registers across Loop #4 while spilling 5 hot Loop #4 accumulators (`[sp, #0x390..#0x3d0]`).
- **Actionable fix 1b:** In `elaborate.rs`, do not sink a pure multi-input reduction chain (or any pure op whose operands are loop-exit values) **past a subsequent loop header / loop body** when sinking increases live-across-loop register pressure (here sinking `block11`'s reduction past Loop #2 turns `1` live `f32x4` into `16` live `f32x4`s across Loops #2, #3, #4!).
- **Secondary (1c):** Vectorize the `16×` 4-lane horizontal sum (`256` scalar `fadd` in `block58` vs LLVM's `64` `fadd.4s` + `zip1/zip2/uzp2/trn2`), which runs once per 16 output channels.

---

### Target 2 (P0): `direct_conv2d_kernel_e_f32_acc_f32_nin_1_nout_16_29db11e1` (`inp` `Conv2d 27→96 3×3 Same`)

**Impact:** **`3.024×` quiet min** (`37.76` vs `12.49 ms`, `+25.3 ms`), `2.028×` med, `1.673×` insns (`+1.46B` insns).

**Exact post-pipeline CLIF (`block17`, `in_c = 0..27`):**
```clif
block17(v670: i32, v671: f32x4, v672: f32x4, v673: f32x4, v674: f32x4):
    v380 = load.f32 notrap v379          ; scalar input val
    v384, v392, v400, v408 = load.f32 ... ; 4 strided weight loads (stride = stride_oc)
    ... (12 more strided weight loads for v672..v674)
    v385 = extractlane v671, 0
    v386 = fma v380, v384, v385
    v387 = insertlane v671, v386, 0
    v393 = extractlane v387, 1
    v394 = fma v380, v392, v393
    v395 = insertlane v387, v394, 1
    v401 = extractlane v395, 2
    v402 = fma v380, v400, v401
    v403 = insertlane v395, v402, 2
    v409 = extractlane v403, 3
    v410 = fma v380, v408, v409
    v411 = insertlane v403, v410, 3
    ... (repeated 4x for v671, v672, v673, v674)
    brif v675, block17(v509, v411, v443, v475, v507), block20(...)
```

**Disassembly comparison (inner `in_c` loop):**
- **LLVM (`30` insns/iter, `4× fmla.4s`)**: `ldr s4 + 3× ld1.s {v4}[1..3]` (×4 vectors) + `ld1r.4s {v7}, [x14], #4` + **`4× fmla.4s v0..v3, v4..v16, v7`** + `subs/b.ne`.
- **CLIF (`81` insns/iter, `2.70×` bigger, `0× fmla.4s`)**: `16× (mov s1, v3[k] + ldr s6 + fmadd s1, s0, s6, s1 + mov.s v3[k], v1[0])`!

**Actionable fix:** Add an `insertlane`-seeded vectorization rule in `slp.rs` (or `ldmerge.rs` / `vecsel.rs`): when an `insertlane` chain overwrites all `N` lanes (`0..N-1`) of a vector `acc` with isomorphic scalar `fma(splat_a, lane_b_k, extractlane(prev, k))` (peeling prior `insertlane(..., j != k)` so `extractlane(prev, k)` resolves to `extractlane(acc, k)`), rewrite to:
```clif
wvec = insertlane(...insertlane(scalar_to_vector(w0), w1, 1)..., w3, 3)
res  = fma(splat(v380), wvec, acc)
```
AArch64 ISLE already lowers `fma(splat(v380), wvec, acc)` to indexed `fmla.4s acc, wvec, v0[0]` (and folding `insertlane(v, load.f32, k)` → `ld1.s {v}[k]` eliminates the GPR/FPR move overhead too), cutting `block17` from `81 → ~30` insns/iter.

---

### Target 3 (P1): `direct_conv2d_kernel_e_f32_acc_f32_nin_1_nout_1_31e30a1f` (`pconv 96→49 1×1`, `vconv 96→1 1×1`)

**Impact:** `pconv` `1.266×` min / `1.469×` med / **`1.862×` insns** (`+0.94B`); `vconv` `1.515×` insns (`+0.22B`).

**Exact `PLIRON_REMARKS` refusal & CLIF (`block16`, `in_c = 0..96`):**
```text
loopvec direct_conv2d_kernel_e_f32_acc_f32_nin_1_nout_1_31e30a1f loop no stores
```
```clif
block16(v429: i32, v430: f32):
    v318 = uextend.i64 v429
    v324 = load.f32 notrap (v24 + (v310 + v318) << 2)
    v328 = load.f32 notrap (v27 + (v313 + v318) << 2)
    v331 = iadd v429, 1
    v432 = icmp ult v331, v137
    v329 = fma v324, v328, v430
    brif v432, block16(v331, v329), block17(v329)
```
**Disassembly comparison:**
- **LLVM (`12` insns / 4 elems = `3.0` insns/elem)**: `ldr q1, [x28], #16; ldr q2, [x3], #16; fmul.4s v1, v1, v2; 3× mov s, v1[1..3]; 4× ordered fadd s0; adds x9, #4; b.ne`.
- **CLIF (`8` insns / 1 elem = `8.0` insns/elem, `2.67×` more)**: scalar `add; ldr s1; add; ldr s2; add w28, #1; fmadd s0, s1, s2, s0; cmp; b.lo`.

**Exact root cause (`pliron-clif-opt/src/loopvec.rs`):**
- `loopvec.rs` already supports ordered `f32` reductions (`Reduc { ordered: true }`), but `upd_decomp` (`loopvec.rs:1527`) only matches `InstructionData::Binary { opcode: Opcode::Fadd | Opcode::Fmul, .. }` and falls through on `InstructionData::Ternary { opcode: Opcode::Fma, args }`!
- Note `kernel.pliron` line 369 emitted `llvm.fmuladd.f32` (whose LangRef explicitly permits `fmul.4s` + ordered `fadd`, as LLVM emitted; for strict `Opcode::Fma`, a 4-wide vector load + 4× ordered `fmadd` or `fmul.4s` when lowered from `fmuladd` is exact).

---

### Target 4 (P1): `elemwise_fuse_2893d959` (`relu`) & `elemwise_fuse_25986631` (`add+relu`) `<16 x f32>` Scalarization

**Impact:** `elemwise_fuse_2893d959` `76 → 269` insns (**`3.54×`**, `5 → 48` stack ops, `0 → 24` `umov.b`, `16× fcmp + cset + fcsel`); `elemwise_fuse_25986631` `128 → 308` insns (**`2.41×`**, `15 → 54` stack ops, `0 → 24` `umov.b`). Fires on every `<16 x f32>` `relu` / `add+relu` in Burn!

**Exact pliron IR (`elemwise_fuse_2893d959/kernel.pliron:156-164`):**
```llvm
v486 = llvm.fcmp <> v481 <OLE> v485 : llvm.vector <Fixed x 16 x i1>;
v487 = llvm.zext <nneg=false> v486 to llvm.vector <Fixed x 16 x i8>;
v488 = llvm.zero : llvm.vector <Fixed x 16 x i8>;
v489 = llvm.icmp v487 <NE> v488 : llvm.vector <Fixed x 16 x i1>;
v494 = llvm.select v489 ? v493 : v481 : llvm.vector <Fixed x 16 x fp32>;
```
**Exact root cause (`pliron-clif-lower/src/scalarize.rs:649-692`):**
- `vselect_fuse` sees `SelectOp` with condition `v489 = ICmpOp(v487: <16 x i8>, NE, zero)`. It enters the `ICmpOp` branch with `ea = i8`, hits `!is32(ctx, ea)` at line 691, and skips the select!
- LLVM's `InstCombine` folds `icmp ne (zext <16 x i1> v486 to <16 x i8>), 0` → `v486` (`fcmp ole`), lowering directly to `4× fcmge.4s + 4× bit.16b` (zero spills, zero `umov.b`).
- **Actionable fix (~10 lines in `scalarize.rs::vselect_fuse` or `pliron-ir-opt::instcombine`):** Peel `icmp ne (zext <N x i1> inner to <N x iK>), zero` → `inner` (and `icmp eq ..., zero` → swap `x`/`y` + `inner`) before matching `FCmpOp`/`ICmpOp` in `vselect_fuse`.

---

### Target 5 (P2): `plane_composition_kernel_ea_f32_el_f32_er_f32_e_f32_vo_1_09f7292d` (Head `Linear` / Reduction)

**Impact:** `190 → 308` insns (`1.62×`), **`0` vs `16` `fmla.4s`**, **`64` scalar `fmadd` + `107` lane `mov`s**.

**Exact pliron IR (`kernel.pliron:160-214`):** CubeCL loads `<16 x f32>` vectors `v2018`, `v2014` and emits two interleaved even/odd scalar `llvm.fmuladd.f32(extract(v2018, k), extract(v2014, k), acc)` chains across `k = 0..15` (repeated `4×` = `64` scalar `fmadd`s). LLVM's SLP vectorizer packs the interleaved chains via `zip1.2d` / `zip2.2d` + **`16× fmla.4s`** (`108`-insn loop vs CLIF's `224`-insn loop with `9` stack spills).

---

## 4. Recommended Fix Priority Order for `helium-hd`

1. **Target 1a + 1b (`direct_conv2d_nin_16_nout_16`)**: Make `a64_loadsink` survive compile-path egraph (also unblocks `gemm_cpu` `a64_loadsink`!) + prevent egraph from sinking pure loop-exit horizontal reductions past subsequent loops (`elaborate.rs`). Expected impact: **`conv96` `-25% to -35%` (`1.52× → ~1.00×`)**, closing **`>60%` of the entire `tourn` `N=64` gap** and `trunk` to parity (`≤1.00×`).
2. **Target 4 (`scalarize.rs::vselect_fuse` `zext i1→i8 + icmp ne 0` peel)**: ~10-line fix; cuts Burn `<16 x f32>` `relu` / `add+relu` kernels by `2.4×–3.5×` insns and eliminates all `24× umov.b` + `37` stack ops across every ResBlock.
3. **Target 2 (`direct_conv2d_nin_1_nout_16` `insertlane(v, fma(..., extractlane(v, k)), k)` SLP pack)**: Cuts `conv27` inner loop `81 → ~30` insns/iter (`3.02× → ~1.00×`, saving `~25 ms` on `N=64`).
4. **Target 3 (`loopvec.rs::upd_decomp` ternary `Opcode::Fma` ordered reduction)**: Vectorizes unit-stride dot-product loops (`pconv` `1.86×` insns / `1.47×` med → `~1.00×`).
5. **Target 5 (`plane_composition_kernel` interleaved even/odd `fmuladd` SLP)**: Lower impact on `tourn` `N=64` (small head `Linear`s), higher value for wider reductions.
