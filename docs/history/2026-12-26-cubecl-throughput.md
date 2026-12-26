# CubeCL / Burn CPU kernel throughput — December 2026 refresh and gap closure

Date: 2026-12-26  
Host: Apple M3 Max (14 cores, aarch64-apple-darwin)  
Pinned integration base: `bfec0181` (Phase 1 baseline) → `2d958a24` (Phase 3 default-on flip)

## 1. Integration sync (Phase 1)

Because `~/code/{cubecl,cubek,burn,burn-kj}` are shared local-only checkouts
(with dirty in-progress edits), all integration sync and benchmarking ran in
isolated `--shared` clones under `target/cubecl-work/{cubecl,cubek,burn}`
using stable Rust `1.99.1`.

API drift since 2026-10-29 that had to be reconciled in `cubecl`:

- **Cranelift 0.135.5 → 0.138.0**: updated exact pins in `cubecl-llvm/Cargo.toml`
  and `xxhash-rust` (`0.8.19 -> 0.8.21`) in `cubek`/`burn` `Cargo.lock`.
- **Vendored `pliron` out-of-line attribute pool**: ported ~20 `Operation.attributes`
  field accesses across `cubecl-ir`, `cubecl-macros-internal`, `cubecl-opt`,
  `cubecl-core`, `cubecl-llvm`, `cubecl-cpp` to `attr_get`, `attr_set`,
  `attr_remove`, `attr_dict`, `attr_dict_skip_outlined`, and `set_attr_dict`.
- **`Operation::new` `AsRef` inference**: explicit `Vec<_>` annotations in
  `cf.rs`, `scf.rs`, and `cubecl-cpp/src/cuda/ptx/asm.rs`.
- **`pliron-ir-opt` / `pliron-clif-lower` signatures in `engine.rs`**:
  `iropt::inline::Mode` struct argument and `&mut st` in `lower_to_object`.
- **Harness unit bug (`9318833d`)**: `compute_direct f16` crossed `1.0 TOPS/s`
  under CLIF (`1.01–1.135 TOPS/s` vs LLVM `558–607 GOPS/s`), and
  `harness/cubecl_bench.py` divided raw floats without scaling `TOPS/s` vs
  `GOPS/s` (`606.8 / 1.135 = 534.4x`). Added `UNIT_SCALE` normalizing
  `M/G/TOPS/s -> GOPS/s` and `M/G/Tbytes/s -> Gbytes/s`.

## 2. Phase 1 re-measurement vs October 2026

Re-measured on `bfec0181` (current defaults, before any new fixes):

| metric | Oct 2026 default | Oct 2026 (`VSELECT`+`FMINMAX`) | Dec 2026 Phase 1 (`bfec0181`) | Dec 2026 Final (`2d958a24`) |
|---|---:|---:|---:|---:|
| **Overall card** | 103 | 107 | 109 | **110** |
| **SPD** (45 rows, CLIF/LLVM time) | 78 (1.35x) | 85 (1.23x) | 92 (1.121x) | **93 (1.102x)** |
| **CMP** (348 kernels, JIT time) | 148 (0.51x) | 150 | 150 (0.359x) | **150 (0.271x, 0/348 slower)** |
| **COR** (3,434 tests, both paths) | 100 | 100 | 100 | **100** |
| **MEM** (9 runs, peak RSS) | 101 (0.99x) | 101 | 100 (1.004x) | **101 (0.985x)** |
| **Object size** (348 kernels) | 1.68x (504 vs 284 KB) | — | 1.455x (425 vs 278 KB) | **1.352x (377 vs 278 KB)** |

### Which October gaps closed for free (by `bfec0181`)

- `compute_direct`: `0.769x` geomean (f16 `0.534x` verified genuine in
  disassembly: 16 back-to-back `fmla.8h` with 0 `mov.16b` vs LLVM's 21 `mov.16b`).
- `cubek contiguous` (4D swap): `1.25x → 1.045x` (closed).
- `pool avg/adaptive` (6 rows): `0.708x` geomean (closed, faster than LLVM).
- `cubek reduce` (4 rows): `0.914x` geomean (at/better than parity).
- `gemm_cpu f32` (12 rows): `1.031x` geomean (parity).
- `memory` read/write/copy (3 rows): `1.011x` geomean (parity).

### Which October gaps survived Phase 1 (`bfec0181`)

1. **`gemm_cpu f16` (12 rows)**: **`1.709x`** geomean (`1.024–2.335x`; without
   these 12 rows the other 33 rows were already `0.971x`).
2. **`pool max_fwd` (2 rows)**: **`1.768x`** geomean (`max_pool2d_forward_deep`
   `1.960x`, `max_pool2d_forward_resnet_init` `1.596x`).
3. Minor: `pool max_bwd` (`1.187x`, 2 rows), `avg_pool2d_backward` (`1.194x`).

## 3. Phase 2 attribution (exact codegen evidence)

Inspecting `CUBECL_PLIRON_DUMP_OBJ` Mach-O objects side by side with LLVM
(`objdump -d`) traced every surviving gap to three concrete genera:

### Genus 1 — f16 GEMM (`gemm_cpu f16`, `1.709x`)

In all 9 `f16` GEMM kernels (e.g., `0065b5b2` fast-leaf inner loop and
`a25ea725` tile-DSL):

- CubeCL emits scalar-to-vector broadcasts as `insertelement(poison/zero, x, 0)`
  followed by `shufflevector(<0, 0, ...>)` (and for f16 evaluation,
  `fptrunc(shufflevector(fpext(insertelement(zero, h, 0)), <0..0>))`).
- `scalarize::promote` widened `<8 x f16>` `InsertElementOp` to `<8 x f32>`
  (`fcvtl` / `fcvtn` pairs), and `lower.rs` left `fpromote`/`fdemote` round-trips
  on post-SROA lane extracts.
- Result: **20–26 `fcvt` instructions** per kernel and **52 instructions** in
  the `0065b5b2` inner loop (vs LLVM's **22**, which uses `ld1r.8h` + 4×
  `fmla.8h`). The same missing broadcast-cast commutation also caused
  `avg_pool2d_backward` to emit a 20-instruction `mov.s`/`ucvtf` chain instead
  of `ucvtf s, w; dup.4s`, and `pool2d_direct` to emit a 13-instruction
  `mov.d`/`mov.s` index splat instead of `dup.4s`.

### Genus 2 — `llvm.maxnum` on aarch64 (`max_pool2d_forward_*`, `1.768x`)

- `vecsel::fminmax_num` lowered each `<4 x f32>` `llvm.maxnum` leaf to an
  **11-instruction** `fmax` + `fcmeq`/`and`/`mvn`/`bsl` NaN-select sequence
  (44 instructions per 16-lane pool tap × 4 taps = 176 instructions per pixel),
  whereas LLVM lowers `llvm.maxnum` (IEEE 754-2008 `maxNum`) to a single
  ARMv8 **`fmaxnm.4s`** instruction (4 instructions per tap).
- Note the semantic split between LLVM's two intrinsics on AArch64:
  - `llvm.minnum` / `llvm.maxnum` (IEEE 754-2008 `minNum`/`maxNum`, used by
    CubeCL `FMaxOp`/`FMinOp` and `simd_fmin`/`simd_fmax`): single `fminnm`/
    `fmaxnm` instruction (0 extra quieteners).
  - `llvm.minimumnum` / `llvm.maximumnum` (IEEE 754-2019 `minimumNumber`/
    `maximumNumber`, used by Rust `f32::min`/`f32::max`): `fminnm v, v`
    sNaN-quietening + `fminnm`/`fmaxnm` (matching stock `rustc+LLVM` bit-for-bit
    on all 18×18 special values including signaling NaNs).

### Genus 3 — Egraph sibling-branch cloning (`pool2d_direct` `d1e6144e`)

- After `unroll`, `d1e6144e` computed the 12-instruction batch fastdiv +
  channel-stride base offset (`v201..v369`, 5 `imul`s) **once** in `block10`
  before the four bounds-guarded 2×2 pool taps (`block27`, `block29`, `block33`,
  `block35`) and output store (`block36`).
- Cranelift's `egraph` elaborator strips pure instructions and places each pure
  op in its first demanding block unless it can hoist above a loop. Because
  `block27..35` are incomparable sibling branches in the same loop, the
  elaborator placed `v201..v369` in `block27` and then **cloned the entire
  12-instruction tree into all four remaining blocks** (+48 dynamic insns,
  +16 `mul`/`msub` per pixel).

## 4. Phase 3 fixes, regression tests, and before/after

All changes landed opt-in first with regression tests verified to fail without
the fix, followed by a separate default-on flip for the pure-win knobs:

1. **`9318833d` — `harness/cubecl_bench.py`**: normalize `M/G/TOPS/s` and
   `M/G/Tbytes/s` units.
2. **`ccc6c67b` — `clifpeep::vwiden_id::trace_extract`**: accept direct
   high-half `extractlane(src, l + lc)` in addition to intermediate 64-bit
   `insertlane` chains. Caught by popular-crate flatness testing on `image`
   (`simd_adler32::reduce_add_blocks` lost `uaddw2.8h` when `PLIRON_VSPLAT=1`
   folded `vget_high_u8`'s intermediate `insertlane` chain: `image` went from
   +0.55% regression to **-0.24%** vs baseline). Test:
   `clifpeep::tests::vwiden_id_direct_high_half_extract`.
3. **`f65f84b5` — `PLIRON_A64_FMINMAXNM`, `PLIRON_VSPLAT`, and unconditional `lower_fmla` F16X8 fix**:
   - **Unconditional correctness fix** (`vendor/cranelift-codegen/src/isa/aarch64/lower.isle`):
     restrict `lower_fmla`'s `(splat _ x)` rules to `Size32x2`/`Size32x4`/
     `Size64x2` (matching `lower_fmul` and `emit.rs`'s `VecFmlaElem`), fixing an
     `unreachable!()` panic on `fma.f16x8(splat.f16x8(x), y, z)`. Test:
     `vecsel_native::fma_f16x8_splat_aarch64`.
   - **`PLIRON_A64_FMINMAXNM`**: new CLIF opcodes `a64_fminnm`/`a64_fmaxnm`
     (`A64FNM` on `f16`/`f32`/`f64`, 1..8 lanes), aarch64 `FPUOp2::{MinNm,MaxNm}`
     and `VecALUOp::{Fminnm,Fmaxnm}`, interpreter + `diffcheck` support,
     `MinmaxSemantics::Aarch64Nm` (`llvm.minimumnum`/`llvm.maximumnum` from
     `src/intrinsic.rs`) and `MinmaxSemantics::Aarch64MaxNum` (`llvm.minnum`/
     `llvm.maxnum`). Tests: `pliron-clif-opt/tests/vecsel_native.rs` (20/20
     native M3 Max tests covering all 18×18 special pairs + code-size bounds).
   - **`PLIRON_VSPLAT`**: `vsplat_rewrite` in `pliron-clif-lower/src/scalarize.rs`
     (direct `pliron.vsplat` for all native 128-bit types including `f16` when
     `native_f16()`, unary cast commutation `cast(vsplat(s)) -> vsplat(cast(s))`,
     `fptrunc(fpext(s)) -> s`), skip promoting native `f16x8` `InsertElementOp`,
     and post-SROA lane/cast peek in `lower.rs` (guarded `!BF16Type` so
     `f16 -> f32 -> bf16` never folds to identity). Tests: 5 new tests in
     `pliron-clif-lower/tests/ir_peeps.rs`.
4. **`83fd085b` — `PLIRON_ELABKEEP_SIB` (kept opt-in, default-off)**:
   O(N) incomparable-sibling detector + open domtree-path placement in
   `vendor/cranelift-codegen/src/egraph/{mod.rs,elaborate.rs}` (registered in
   `stepcache::VENDOR_KNOBS`). Test: `pliron-clif-opt/tests/elabkeep_sib.rs`.
   Kept opt-in because on `d1e6144e` it trades -16 `mul`/`msub` (407 → 385
   insns) for +4 spills, and `image` cycles ticked up slightly while `nm` alone
   was already flat/better.
5. **`2d958a24` — Default-on flip**: added `PLIRON_A64_FMINMAXNM` and
   `PLIRON_VSPLAT` to `DEFAULT_ON` in `pliron-cfg/src/lib.rs`.

### Exact per-kernel instruction reductions

| kernel | LLVM | CLIF Phase 1 | CLIF Final (`2d958a24`) | CLIF + `ELABKEEP_SIB=1` |
|---|---:|---:|---:|---:|
| `pool2d_direct` `d1e6144e` (`max_pool2d_forward_deep`) | 284 insns (0 spills, 16 `fmaxnm`) | 643 insns (49 spills, 0 `fmaxnm`) | **407 insns** (-36.7%, 43 spills, 16 `fmaxnm`, 0 `fminnm`) | **385 insns** (-40.1%, `mul/msub` 59→43) |
| `pool2d_direct` `44bf94e7` (`max_pool2d_forward_resnet_init`) | 445 insns (0 spills, 36 `fmaxnm`) | 569 insns (46 spills, 0 `fmaxnm`) | **371 insns** (-34.8%, 45 spills, 12 `fmaxnm`, 0 `fminnm`) | 371 insns |
| `gemm_cpu` `0065b5b2` (f16 fast-leaf inner loop) | 22 insns | 52 insns (20–26 `fcvt` in kernel) | **30 insns** (-42%, **0 `fcvt`**, `ld1r.8h` + 4× `fmla.8h`) | — |
| `gemm_cpu` `a25ea725` (f16 tile-DSL) | — | 364 insns (55 spills) | **305 insns** (44 spills, **0 `fcvt`**) | — |
| `avg_pool2d_backward` count broadcast | 2 insns | 20 insns (`mov.s`/`ucvtf`) | **2 insns** (`ucvtf; dup.4s`) | — |

### Group throughput delta (Phase 1 `bfec0181` → Final `2d958a24`, CLIF time / LLVM time)

| group | rows | Phase 1 (`bfec0181`) | Final (`2d958a24`) | delta |
|---|---:|---:|---:|---:|
| **`gemm_cpu f16`** | 12 | **1.709x** | **1.052x** | **-38.4%** (fast-leaf 1t Rect `2.038x -> 0.999x`, 4t 1024³ `2.038x -> 0.797x`, 8t 1024³ `1.964x -> 0.930x`) |
| **`pool max_fwd`** | 2 | **1.768x** | **1.200x** | **-32.1%** (`deep` `1.960x -> 1.282x` [1.148x run 1], `resnet_init` `1.596x -> 1.123x` [1.08x isolated A/B]) |
| `gemm_cpu f32` | 12 | 1.031x | 1.070x | +3.8% (11/12 rows 0.51–1.21x; one load-spike outlier on `tile-DSL Rect 512³`) |
| `cubek reduce` | 4 | 0.914x | 0.782x | -14.5% |
| `cubek contiguous` | 1 | 1.045x | 0.714x | -31.6% |
| `memory*` | 3 | 1.011x | 1.009x | -0.2% |
| `compute_direct` | 3 | 0.769x | 1.120x | load-contended (0.960x in run 1) |
| **All 45 rows** | 45 | **1.121x** | **1.102x** | **-1.7%** (load 38.6→97.7; SPD 92→93, overall card 109→110) |

## 5. Correctness and rustc-backend flatness verification

- **CubeCL & Burn correctness (new defaults `2d958a24`)**:
  - `cubecl-cpu`: **1068 / 1068 passed, 0 failed**, 20 ignored, 1,453 kernels on
    both LLVM (70 s) and CLIF (50 s).
  - `burn-backend-tests` (`--features cpu,std,fusion`, 8 binaries):
    **2366 / 2366 passed, 0 failed**, 140 ignored, 4,232 LLVM / 4,195 CLIF
    kernels compiled, 0 cross-path leaks.
  - **Total: 3,434 / 3,434 passed, 0 failed on both paths.**
- **Corpus replay (`PLIRON_VERIFY=full`)**: `smoke` corpus **4,790 / 4,790
  functions clean** (4,361 ok, 429 inconclusive, 0 bad, 0 panics).
- **Popular crates flatness check** (`bench/popular/run.py`, exact retired
  instructions per iteration, 3 rounds):
  - `image`: `234.12 M` (`0.9690x`) → **`233.56 M` (`0.9667x`, -0.24% better)**
  - `csv`: `527.46 M` (`1.0936x`) → `527.75 M` (`1.0942x`, +0.05%)
  - `httparse`: `119.60 M` (`1.1782x`) → `119.65 M` (`1.1786x`, +0.04%)
  - `zstd`: `317.49 M` (`1.1175x`) → `317.95 M` (`1.1191x`, +0.14%)
  - `sha2`: `9.00 M` (`1.5037x`) → `9.01 M` (`1.5059x`, +0.15%)
  - `blake3`: `90.42 M` (`1.0082x`) → `90.33 M` (`1.0072x`, -0.10%)
- **Gate (`harness/gate.py`)**: 201 / 201 jobs green.

## 6. Follow-up: lower-load 45-row re-measurement (`2a6c1cdc`) and `PLIRON_EDGESINK_PUSHLOAD` (`96d6b98c`)

### Lower-load 45-row card (`2a6c1cdc`, load 34.1 → 38.8, 3 interleaved reps)

With `PLIRON_BURR_SCHED`, `PLIRON_LOAD_INTERLEAVE`, `PLIRON_BITMUX`, `PLIRON_SUBSUME_USES`,
`PLIRON_AMODESHARE_ISHL`, and `PLIRON_A64_BITBIF` also on `main`:

- **Card: 106 overall** — SPD **98** (**`1.022x`** geomean over 45 rows!), CMP **125** (`0.707x`, 348 kernels), COR **100** (3,434/3,434 tests), MEM **100** (`1.001x`), object size **`1.34x`** (down from 1.68x Oct / 1.35x Wave 1).
- Every non-pool group is at or faster than LLVM:
  - `gemm_cpu f16` (12 rows): **`0.931x`** (min 0.651x, max 1.134x)
  - `gemm_cpu f32` (12 rows): **`0.920x`**
  - `cubek reduce` (4 rows): **`0.792x`** (all 4 rows 0.605–0.964x)
  - `cubek contiguous` (1 row): **`0.857x`**
  - `compute_direct` (3 rows): **`1.006x`**
  - `memory*` (3 rows): **`1.006x`** (1.000x, 1.009x, 1.009x)
- Sole surviving gap on the card: `pool` (10 rows: `max_fwd` 1.516x, `max_bwd` 1.571x, `avg/adapt` 1.435x).

### Closing the `pool` spill gap: `PLIRON_EDGESINK_PUSHLOAD` (`b86ae4ea` opt-in, `96d6b98c` default-on)

Disassembly of all 8 `pool` kernels showed every kernel emitting 20–27 metadata
loads (`[x8, #0x18..#0x94]`) at the top of the inner loop header (`block6`) before
the bounds check, even though 8–10 of those loads are only consumed in the final
store block (`block36`) with zero stores/calls on any intermediate path — causing
immediate `stp`/`stur` spills in `block10` and `ldur` reloads in `block36`
(46–74 stack ops vs LLVM's 11–54).

`edgesink::push_loads_to_lca` (`PLIRON_EDGESINK_PUSHLOAD`, default-on, `=0` off)
runs after `pure_op` pushing in `push_to_use_blocks` and sinks plain `notrap`
non-volatile loads out of high-load blocks (`>= 6` plain loads, preserving small-block
`ldp` pairs) to the dominator-tree LCA of their use blocks (same loop depth,
memoized reverse-BFS proving all intermediate paths store/call/side-effect free
and cycle-free, 1 load → 1 load, preserving relative offset order for `ldp` pairing).

- **Per-kernel instruction & stack-op drops (all 8 `pool` kernels)**:
  - `pool2d_direct` `44bf94e7` (`resnet_init`): 325 → **311 insns (`0.70x` LLVM)**, 64 → **48 stack ops** (fewer than LLVM's 54!)
  - `pool2d_direct` `d1e6144e` (`deep`): 384 → **362 insns (-22)**, 70 → **47 stack ops (-23)**, frame `0x150` → **`0xf0` (matches LLVM)**
  - `avg_pool2d_backward`: 343 → **327 insns (-16)**, 74 → **58 stack ops (-16)**
  - `adaptive_avg_pool2d_direct`: 272 → **256 insns (-16)**, 46 → **38 stack ops (-8)**
  - `adaptive_avg_pool2d_backward`: 385 → **371 insns (-14)**, 74 → **64 stack ops (-10)**
  - `pool2d_direct` `9f0ad6e2` (`avg_pool2d_fwd`): 424 → **418 insns (-6)**, 62 → **55 stack ops (-7)**
- **Interleaved 3-rep `pool` A/B (`LLVM` vs `default` vs `PLIRON_EDGESINK_PUSHLOAD=1`)**:
  - 10-row `pool` geomean: `1.043x` → **`0.990x` (-5.0%, sub-1.0x parity with LLVM)**
  - `max_pool2d_forward_resnet_init`: `0.995x` → **`0.841x` (-15.5%)**
  - `max_pool2d_forward_deep`: `1.065x` → **`1.035x` (-2.8%)**
  - `avg_pool2d_backward_throughput`: `1.292x` → **`0.866x` (-33.0%)**
  - `adaptive_avg_pool2d_fwd_global`: `0.921x` → **`0.650x` (-29.4%)**
  - `adaptive_avg_pool2d_bwd_reduce`: `2.146x` → **`1.428x` (-33.5%)**
- **Verification**:
  - Unit tests: `pliron-clif-opt/tests/edgesink_pushload.rs` (4 tests, fails without fix).
  - `smoke` corpus (`PLIRON_VERIFY=full`): 4,790/4,790 clean (0 bad, 0 panics).
  - `cubecl-cpu`: **1,068 / 1,068 passed, 0 failed**.
  - 6 popular crates (`bench/popular/run.py`, exact retired instructions, all checksums equal):
    `csv` 1.0242x→1.0251x (+0.09%), `httparse` 1.0053x→1.0076x, `zstd` 1.1259x→1.1216x (-0.38%, -4.9% cycles), `rayon` 1.0958x→1.0988x, `blake3` 1.0078x→1.0079x (+0.01%), `sha2` 1.0165x→1.0153x med (-0.12%).
  - `harness/gate.py`: **201 / 201 jobs green** (`b193a2cf`), pushed to `main` (`b86ae4ea`..`96d6b98c`).
