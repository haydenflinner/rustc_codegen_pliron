# 2026-12-27: CubeCL `lower_to_jit_object` Switch, `__eh_frame` Non-JIT Audit & AArch64 Leaf Frame-Pointer Quantification

Live verification of switching CubeCL's integration shim (`crates/cubecl-llvm/src/cpu/jit/engine.rs`) from `lower::lower_to_object(false, false, ...)` to `lower::lower_to_jit_object(false, ...)`, built against `main` (`bac48fe1`) in the warm isolated harness (`target/cubecl-recheck`), plus root-cause answers on non-JIT `__eh_frame` gating and AArch64 leaf frame-pointer omission.

---

## 1. Live `lower_to_jit_object` Re-Measurement (Full 45-Row / 348-Kernel Card + `cubecl-cpu` 1,068 Tests)

### Headline: **Card 113 overall (`SPD 102`, `CMP 150`, `COR 100`, `MEM 100`) — object size drops `1.3255x → 1.0578x` (`-66,976 B`, `72.8%` of total gap closed)**

| Metric | Before (`ccb5ede1`, `lower_to_object`) | After (`bac48fe1`, `lower_to_jit_object`) | Delta |
|---|---:|---:|---|
| **Overall card** | **111** | **113** | **+2** |
| **Object size geomean (348 kernels)** | **`1.3255x`** | **`1.0578x`** | **-0.2677x** (beats `1.0891x` prediction) |
| **Object size total (348 kernels)** | `376,488 B` vs `284,448 B` (`1.3236x`) | **`309,512 B` vs `284,448 B` (`1.0881x`)** | **`-66,976 B`** (`-17.8%` CLIF size; `72.8%` of `+92,040 B` gap closed) |
| **Object size median kernel** | `952 B` vs `712 B` (`1.337x`) | **`752 B` vs `712 B` (`1.056x`)** | **`-200 B`** (`139/348` = `40.0%` kernels `<=` LLVM) |
| **ORC JIT load (`total - codegen`), median** | `258.0 µs` vs `215.0 µs` (`1.200x`) | **`242.0 µs` vs `246.5 µs` (`0.982x`)** | **`+20%` load penalty completely gone** (sum `96.4` vs `107.7 ms`, `0.895x`) |
| **CMP (348-kernel JIT geomean)** | `150` (`0.282x`) | **`150` (`0.487x`)** | `2.05×` faster than LLVM (`35/348` slower; single-process spot-check `memory_write`: `1.9–2.9 ms` vs LLVM `10.7–74.3 ms`) |
| **SPD (45-row throughput geomean)** | `97` (`1.045x`, load `75.0→75.8`) | **`102` (`0.976x`, load `46.4→55.7`)** | **23/45 rows faster than LLVM** (note: rep 2 load spiked to `105` during `gemm_cpu`/`contiguous`) |
| **COR (`cubecl-cpu` live suite)** | `100` (`1,068/1,068`, `39 s` vs `53 s`) | **`100` (`1,068/1,068`, `40 s` vs `51 s`)** | **0 failures, 0 unwind regressions** (`1,453/1,453` kernels on CLIF) |
| **MEM (9-run peak RSS geomean)** | `100` (`1.001x`) | **`100` (`0.999x`)** | Parity |

### Why actual savings (`-66,976 B`, `1.0578x`) beat the counterfactual (`-59,648 B`, `1.0891x`)

- Per-kernel object savings across all 348 kernels: **min `176 B`, median `184 B`, mean `192.5 B`, max `232 B`** (LLVM byte delta `0 B` on every kernel).
- Beyond the `59,648 B` of `__eh_frame` payload (`26,240 B`), `80 B` `__eh_frame` section header (`27,840 B`), and `2 × 8 B` `ARM64_RELOC_SUBTRACTOR` relocations (`5,568 B`), dropping `UnwindContext` also removed the per-kernel local `__eh_frame` symbol (`16 B` `nlist_64` + string-table bytes + alignment padding = `~21 B/kernel`, **`7,328 B`** across 348 kernels). `59,648 + 7,328 = 66,976 B`.
- Mach-O verification across **296** freshly dumped CLIF objects: **`0 / 296`** contain `__eh_frame`. Every leaf object has `nsects = 1` (`__TEXT,__text` only), `nreloc = 0`, and 1 symbol (`_kernel_name`), e.g. `memory_write_throughput_i_f32_n_16_38d3ee99.clif.o` = **`976 B`** vs LLVM `1,160 B` (`0.84x`).

### Per-group throughput summary (45 rows, 3 interleaved reps, load `46.4 → 55.7`)

| Group | Rows | Before (`ccb5ede1`) | After (`jitobj`) | Notes |
|---|---:|---:|---:|---|
| `compute_direct` | 3 | `0.9585x` | **`0.9334x`** | `0.793x–1.086x` |
| `cubek reduce` | 4 | `0.9734x` | **`0.9158x`** | `0.790x–1.037x` |
| `cubek gemm_cpu` | 24 | `1.0883x` | **`0.9642x`** | `0.317x–1.977x` (rep 2 load burst `57→105` hit both sides) |
| `cubek pool` | 10 | `0.9635x` | **`1.0043x`** | `0.611x–1.448x` |
| `cubek contiguous` | 1 | `1.4032x` | `1.4404x` | Queued target #3 (`helium-hd`) |
| `memory` / `read` / `write` | 3 | `1.214x` / `0.976x` / `1.038x` | **`0.931x` / `0.948x` / `1.063x`** | Bandwidth-bound |
| **Overall geomean** | **45** | **`1.0447x`** | **`0.9761x`** | **`SPD 102` (23/45 faster than LLVM)** |

The integration patch `docs/cubecl-burn/cubecl.patch` has been updated to carry the `lower::lower_to_jit_object` call in `crates/cubecl-llvm/src/cpu/jit/engine.rs`.

---

## 2. Why `__eh_frame` Was Emitted on Panic-Free Kernels — and the Non-JIT Generalization

Two independent defaults caused `__eh_frame` to be emitted even when `unwind = false`:

1. **`pliron-clif-lower/src/lower.rs:607–617`**: `lower_to_object(unwind, ...)` forwards **`emit_eh = true` unconditionally** to `lower_to_object_with_eh(unwind, true, ...)`. The `unwind: bool` parameter (derived in `src/cgupool.rs:98,161` from `sess.panic_strategy() == PanicStrategy::Unwind`) only sets `UnwindContext::lsda` (`pliron-clif-lower/src/eh/mod.rs:82–120`) — i.e., whether the CIE references `rust_eh_personality` and emits LSDA tables. With `unwind = false` and `emit_eh = true`, `UnwindContext::add_function` still emits a full System V DWARF CIE + per-function FDE in `__TEXT,__eh_frame` plus `ARM64_RELOC_SUBTRACTOR` relocations.
2. **`src/lib.rs:202` (`build_isa`) and `engine.rs:425` (`clif_isa`)**: neither sets Cranelift's `unwind_info` ISA flag, which defaults to **`true`** in `cranelift-codegen`. Even when `lower_to_jit_object` skips `UnwindContext`, Cranelift still appends `UnwindInst` records into `MachBuffer` unless `unwind_info = "false"` is set on the ISA.

### General non-JIT win for `rustc` binaries (~10 LOC)

`src/cgupool.rs:3072` calls `lower::lower_to_object(cfg.unwind, ...)` unconditionally — even when rustc itself disables unwind tables (`-Cpanic=abort -Cforce-unwind-tables=no`, or `no_std`/embedded targets where `sess.must_emit_unwind_tables() == false`).

- **Small general fix (~10 LOC in `src/cgupool.rs` + `src/lib.rs`)**: record `emit_eh: sess.must_emit_unwind_tables()` on `CrateCfg`, pass `fb.set("unwind_info", if emit_eh { "true" } else { "false" })` in `build_isa`, and call `lower::lower_to_object_with_eh(cfg.unwind, cfg.emit_eh, ...)` in `src/cgupool.rs:3072`.
- **Where it helps**: eliminates `__eh_frame` / `.eh_frame` / `.pdata` completely on `-Cpanic=abort -Cforce-unwind-tables=no` and embedded/kernel builds, plus skips `MachBuffer` unwind recording during lowering.
- **Note on default `-Cpanic=abort` on macOS/Linux**: targets with `default_uwtable = true` keep `must_emit_unwind_tables() == true` so backtraces and profilers still work (matching rustc+LLVM). On macOS AArch64 specifically, LLVM's remaining advantage there is emitting `32 B` `__LD,__compact_unwind` (or `0 B` for frameless leaves) instead of DWARF `__TEXT,__eh_frame`.

---

## 3. AArch64 Leaf Frame-Pointer Genus (`+4,192 B` = `7.9%` of `__text` Gap): Root Cause & Exact Fix Cost

### Measured prevalence across 296 freshly dumped CubeCL kernels

`engine.rs:429` (`clif_isa`) **already sets `preserve_frame_pointers = false`**, yet **`0 / 261` leaf kernels (`0.0%`)** omit the frame pointer:

| Category (296 dumped CLIF kernels) | Kernels | % of leaves | `stp/mov/ldp x29, x30` insns | Bytes | Fix tier |
|---|---:|---:|---:|---:|---|
| Non-leaf (contains `bl`/`blr`) | 35 | — | (required by Darwin ARM64 ABI) | — | Keep FP/LR |
| Leaf without FP | **0** | **0.0%** | 0 | 0 B | — |
| **Leaf Tier 1 (FP/LR ONLY — 0 spills, 0 callee-saves, 0 stack slots)** | **140** | **53.6%** | **560** | **2,240 B** | **~5 LOC** |
| **Leaf Tier 2 (FP/LR + spills or callee-saves)** | **121** | **46.4%** | **408** | **1,632 B** | **~80–120 LOC** |
| **Total leaf FP/LR overhead (296 kernels)** | **261** | **100.0%** | **968** | **3,872 B** | Scales to **`1,048` insns / `4,192 B`** across 348 kernels (`7.9%` of `__text` gap) |

### Exact root cause (`vendor/cranelift-codegen/src/isa/aarch64/abi.rs:1615–1635`)

```rust
let needs_linkage_frame = flags.preserve_frame_pointers()
        // The function arguments that are passed on the stack are addressed
        // relative to the Frame Pointer.
        || incoming_args_size > 0
        || tail_args_size > incoming_args_size
        || clobber_size > 0
        || fixed_frame_storage_size > 0
        || outgoing_args_size > 0;
```

1. **Every CubeCL kernel takes 9 arguments** (`x0..x7` + 9th arg `metadata: *mut u64` on the stack), so **`incoming_args_size = 16 > 0`** on every single kernel — forcing `setup_area_size = 16` (`stp x29, x30, [sp, #-16]!; mov x29, sp; ... ldp x29, x30, [sp], #16`) even when `metadata` is unused and the kernel has zero stack frame.
2. **The comment is stale**: `vendor/cranelift-codegen/src/isa/aarch64/inst/emit.rs:95–116` (`mem_finalize`) **already addresses `AMode::IncomingArg` via `stack_reg()` (`sp`), NOT `fp_reg()` (`x29`)** (`setup_area_size + tail_args_size + clobber_size + fixed_frame_storage_size + outgoing_args_size - off`).
3. **ABI legality**: Apple's Darwin ARM64 ABI requires a frame record (`x29`/`x30`) only on **non-leaf** functions (`function_calls == FunctionCalls::Regular`, already handled separately on line 1629) and explicitly permits omitting it on **leaf** functions (LLVM omits FP/LR on all AArch64 leaves).

### Exact cost to fix (two clean tiers)

- **Tier 1 (~5 LOC in `vendor/cranelift-codegen/src/isa/aarch64/abi.rs:1618`) — captures `53.6%` of CubeCL leaves (`57.9%` of leaf FP bytes, `~2.4 KB` across 348 kernels)**:
  - Drop `|| incoming_args_size > 0` from `needs_linkage_frame` (guarded by no `AMode::FPOffset` / `get_frame_pointer` / `get_return_address` in the body; note `tail_args_size > incoming_args_size`, `clobber_size > 0`, `fixed_frame_storage_size > 0`, `outgoing_args_size > 0`, `uses_lr`, and `function_calls == Regular` remain unchanged).
  - **Zero unwind changes needed**: because `sp` never moves and no registers are saved, the AArch64 CIE (`CFA = sp + 0`) remains exact without any `UnwindInst`s.
  - Also benefits native `rustc` AArch64 leaf functions taking `> 8` integer args or stack-passed structs.
- **Tier 2 (~80–120 LOC across `abi.rs` + `vendor/cranelift-codegen/src/isa/unwind/systemv.rs`) — captures the remaining `46.4%` of CubeCL leaves (`~1.8 KB`) AND every native `rustc` AArch64 leaf with spills or callee-saves**:
  1. **Latent `systemv.rs:174` bug to fix first**: `create_unwind_info_from_insts` hardcodes `let mut cfa_offset = 8;` (x86-64's pushed return address). On AArch64, `BL` writes `LR` and leaves `SP` unchanged (`CFA = sp + 0`). Today `DefineNewFrame` overwrites `cfa_offset`, hiding the hardcode; omitting `setup_frame` on a leaf that emits `UnwindInst::StackAlloc { size }` would emit `DW_CFA_def_cfa_offset(size + 8)` — off by 8 bytes — unless `RegisterMapper` supplies `initial_cfa_offset()` (`8` on x64, `0` on AArch64).
  2. **`abi.rs:68` (`flat_save_slots`)**: relax the `frame_layout.setup_area_size == 0` early-out so frameless leaves with callee-saves still use flat SP-relative saves instead of falling back to serial pre-indexed pushes, and emit `StackAlloc` + SP-relative `SaveReg` unwind records when `flags.unwind_info()`.
  3. **`emit.rs:5167` (`pair_ldp_stp`)**: already guards its `fp_reg()` pairing candidate on `state.frame_layout().setup_area_size > 0` — no edit needed there.
  - **Combined payoff**: eliminates `~1,048` insns (`~4,192 B`, `7.9%` of CubeCL `__text` gap, cutting `3–6` insns + `16 B` frame per leaf), unlocks `x29` as an extra GPR on leaves if desired, and transfers directly to native AArch64 `rustc` binary size (`SIZ`) and stack usage (`STK`).

---

## 4. Warm Harness Status

`target/cubecl-recheck/{cubecl,cubek}` remains built and warm (`lower_to_jit_object` on `bac48fe1`) for upcoming Burn end-to-end verification. Neither `~/code/cubecl` nor `~/code/cubek` was modified.
