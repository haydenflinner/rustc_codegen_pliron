# 2026-12-28 — `VSELECT_WIDE_BITCAST` Flip, `TWOADDR_ACCUM` Vendor-Env Bug (`image -4.19M`), `image`/`tokio` Attribution, and `tourn` `N=64` Opt-In Fixes

Host: `big-vps` (`x86_64-unknown-linux-gnu`, exact callgrind `--dump-instr=yes`), local `haydenflinner/helium-hd`.

---

## 1. Commits Pushed to `origin/main`

| Commit | Change | Verification |
|---|---|---|
| `52d807f2` | Flip `PLIRON_VSELECT_WIDE_BITCAST` default-on (`pliron-cfg/src/lib.rs`) | `popular-10` exact sweep: `+0 B` on 10/10, 10/10 exact checksums (`ripgrep -44`, `rayon -156`, `blake3 +1`, `tokio +1`, 6 others `0`). `max_pool2d_backward`: `resnet_init 341.287 -> 86.862 ms` (`3.93x`, `0.71x` LLVM), `deep 41.666 -> 16.656 ms` (`2.50x`, `0.98x` LLVM). `gate.py` 201/202 (only pre-existing `a64_div_nonzero` `SupportDisabled` on x86-64 host). |
| `cafa75f1` | Fix `PLIRON_X64_TWOADDR_ACCUM` env check in `vendor/cranelift-codegen/src/isa/x64/lower/isle.rs:1078` (`== Ok("1")` -> `!= Ok("0")`) + default-env check in `x64_twoaddr_accum.rs` | `image`: **`-4,191,610 Ir` (`-1.071%`, `391.36M -> 387.17M`, `1.1277x -> 1.1156x` LLVM, `-48 B` vs `ss1` / `-66 B` vs `base`)**, 10/10 exact checksums (`csv +66,991` one-time in `main`, `+0.013%`). `x64_twoaddr_accum` passes in `off`, `on`, and `default` (unset env) modes. |
| `ed7470fe` | Opt-in `PLIRON_SLP_W256=1` (`pliron-clif-opt/src/slp.rs`, `tests/slp_w256.rs`) for AVX2 `f32x8` store-seeded packing | Bidirectional `slp_w256` (`=1` emits `load.f32x8` + `splat.f32x8`; `=0` emits `load.f32x4`). |

### Vendor `DEFAULT_ON` Audit (Silently-Off Flags Caught)
`pliron-cfg::PassConfig::parse()` populates an in-process `FxHashMap` and does not call `std::env::set_var`, so any `DEFAULT_ON` flag read via `std::env::var(...) == Ok("1")` inside `vendor/cranelift-codegen/` is silently off when unset. Across all 493 `DEFAULT_ON` entries, three hit this bug:
1. `PLIRON_X64_TWOADDR_ACCUM` (`vendor/cranelift-codegen/src/isa/x64/lower/isle.rs:1078`) — **fixed in `cafa75f1`**.
2. `PLIRON_STEPSINK` (`vendor/cranelift-codegen/src/context.rs:1180`) — **measured flat on `popular-10` x86-64** (`-18 B` on 9 crates, `+78 B` on `arrow`; left unflipped pending targeted check).
3. `PLIRON_CARRYCMP` (`vendor/cranelift-codegen/src/isa/aarch64/lower/isle.rs:2601`) — **open follow-up** (needs AArch64 test/sweep before changing).

*(Also note `pliron-clif-opt/tests/a64_div_nonzero.rs` panics with `SupportDisabled` on x86-64 hosts missing the AArch64 Cranelift target — needs `#[cfg(target_arch = "aarch64")]`.)*

---

## 2. `popular-10` x86-64 Exact Callgrind Sweep (`f8a1efd2`)

| Crate | `llvm` (Ir) | `base` (Ir, `.text`) | vs LLVM | `wbc1` | `ins1` | `acc1 - ss1` (same `iters`) |
|---|---:|---:|---:|---:|---:|---:|
| `ripgrep` | `604,987,757` | `586,879,994` (`2,704,266 B`) | **`0.9701x`** | `-44` | `+274` | `-321` |
| `rayon` | `67,034,553` | `65,312,537` (`503,523 B`) | **`0.9743x`** | `-156` | `+774` | `-345` |
| `zstd` | `330,355,423` | `327,240,733` (`535,111 B`) | **`0.9906x`** | `+0` | `+0` | `0` |
| `sha2` | `91,137,779` | `90,590,750` (`379,190 B`) | **`0.9940x`** | `+0` | `+0` | `0` |
| `httparse` | `125,000,027` | `124,720,032` (`347,678 B`) | **`0.9978x`** | `+0` | `+0` | `+1` |
| `arrow` | `195,691,488` | `195,261,497` (`18,182,181 B`) | **`0.9978x`** | `+0` | `+0` | `+1` |
| `csv` | `483,475,268` | `498,398,521` (`444,282 B`) | `1.0309x` | `+0` | `+0` | `+66,991` (`main`) |
| `blake3` | `29,077,607` | `30,096,607` (`409,978 B`) | `1.0350x` | `+1` | `+0` | `+1` |
| `tokio` | `251,717,455` | `267,050,609` (`539,053 B`) | `1.0609x` | `+1` | `+1` | `0` |
| `image` | `347,036,276` | `391,361,744` (`861,251 B`) | `1.1277x` | `+0` | `+0` | **`-4,191,610`** (`-48 B`) |

All 10/10 checksums exact across `base`, `wbc1`, `ins1`, `acc1`, and `ss1`.

---

## 3. Exact `image` & `tokio` x86-64 Disassembly Attribution (`f8a1efd2`)

### `image` (`391.36M -> 387.17M` after `cafa75f1`, remaining gap **`+40.13M`**)
1. **`resize` inner loop (`0x57729..0x57789`, `2.368M` iters, 22 vs LLVM's 16 insns)**:
   - `addps %xmm6, %xmm2; ... movdqa %xmm2, %xmm6` (`2.02M`) — **fixed by `cafa75f1` (`PLIRON_X64_TWOADDR_ACCUM`)**.
   - `0x57754: pxor %xmm3, %xmm3` inside loop (`+2.37M`) — emitted by `lower_uwiden_low` via `xmm_zero_pseudo()` (`vendor/cranelift-codegen/src/isa/x64/lower.isle:5442-5443`), never hoisted (LLVM hoists `%xmm4 = 0` outside the loop).
   - Redundant 3rd IV `%r15` (`0x57749: leaq 4(%r10,%r15,4), %r13; 0x5777a: addq $1, %r15; 0x57782: movq %r13, %r9` = 3 insns vs `addq $4, %r9`) plus unhoisted `cmpl 0x40(%rsp), %eax; jb` and spilled `width` (`0x10(%rsp)`) / `bound` (`0x18(%rsp)`).
2. **`horizontal_sample` inner loop (`0x563e7..0x56435`, `2.259M` iters) & epilogue (`0x5652a..0x56598`, `556.8k` iters × 4)**:
   - `addps %xmm1, %xmm0; ... movdqa %xmm0, %xmm1` (`1.70M`) — **fixed by `cafa75f1` (`PLIRON_X64_TWOADDR_ACCUM`)**.
   - Remaining inner loop: unhoisted `cmpl 0x38(%rsp), %r11d; jae` (`3.40M`), `jmp 0x563e7` split branch (`1.70M`), bounds check (`0x563e7..0x563f9`).
   - Epilogue: `clamp(0.0, 255.0)` uses branching `ucomiss; jbe; movdqa; jmp; movl; movd; ucomiss; jbe; movaps`, followed by `callq roundf`, followed by `NumCast::from().unwrap()` (`ucomiss -0x23f21(%rip), %xmm0; jbe unwrap_failed` + `movdqu 0x40(%rsp), %xmm7; ucomiss %xmm0, %xmm7; jbe unwrap_failed`).
3. **`png::filter::filter_internal` (`+7.23M`, 16.3% of gap)**:
   - Multi-slice `chunks_exact(32)` leaves **3 redundant loop-invariant countdown checks inside the loop**: Avg (`0x80e78..0x80ea5`: 16 insns + 3 stack reloads + 3 `jb`s) and Sub (`0x80b80..0x80b96`: 6 insns + 2 `jb`s), all checking `rbx + inv_delta < 32`. Hoisting `min(rbx0, rbx0 + inv_i)` to the preheader eliminates all of them.
4. **`filter_symmetric_row` (`0x72e32..0x72e93`) & `filter_symmetric_col` (`0x7327f..0x732dc`) (`+6.52M`, 14.7% of gap)**:
   - Same multi-iterator zip-exit pattern (`testq %rdi, %rdi; je` + `cmpq %rbx, %rcx; je` + two unhoisted bounds checks); LLVM computes a single `min` trip count at loop entry (`0x44d26..0x44d3c`).

### `tokio` (`267.05M` vs `251.72M`, `+15.33M`, `1.0609x`, smaller `.text` than LLVM)
1. **`list::Rx::pop` (`+1.45M`, `300k` calls)**:
   - `0x37f3f: pxor %xmm0, %xmm0` (`+300k`): `licm.rs:1194` unconditionally hoists `Vconst 0` out of the cold free-blocks loop (`37fae`) onto the fast-path entry block (LLVM keeps `xorps %xmm0, %xmm0` after `cmpq %rax, %r12; je` at `0x2c30b`).
   - `0x37f5d: movq 0x10(%rbx), %rdx` (`+300k`): reloads `0x10(%rbx)` already loaded into `%rbp` at `0x37f3b`.
   - Note: `0x37f68: andl $0x1f, %edx` is *not* redundant — `0x37f75: movq (%rax,%rdx,8), %rdx` uses the masked index.
2. **`park_internal` (`+1.67M`, `71.6k` calls)**:
   - `0x3ce31: testq %rcx, %rcx; je` (`+215k`) re-tests what `0x3cde4: testq %rcx, %rcx; je` already proved non-zero, plus reload of `0x8(%rsp)` at `0x3ce2c`.

---

## 4. `tourn` `N=64` Opt-In Fixes (Default-Off, Pending `tourn` Benchmark Verification)

Per `docs/history/2026-12-28-tourn-n64-conv2d-attrib.md` (all four mechanisms from `neon-arrow`):

| Target | Flag | Commit | Files | Unit Tests |
|---|---|---|---|---|
| **#4 (`relu` `269->76`, `add+relu` `308->128`)** | `PLIRON_VSELECT_ZEXT_PEEL=1` | `dddee2b7`, `fee91621` | `pliron-clif-lower/src/scalarize.rs` | `vselect_zext_peel` (`=1` and `=0`, both `NE` and `EQ` arm-swap) **PASS** |
| **#3 (`pconv` `8.0 -> ~3.5 insns/elem`)** | `PLIRON_LOOPVEC_FMA=1` | `b7551c0d`, `40429814` | `pliron-clif-opt/src/loopvec.rs` | `loopvec_fma` (`=1` with `diffcheck::check` bit-exact and `=0`) **PASS** |
| **#2 (`nin_1_nout_16` `81 -> ~30 insns/iter`, `3.024x`)** | `PLIRON_INSFMA=1` | `a0366b28`, `10c9fc75` | `pliron-clif-opt/src/{ldmerge,pipeline}.rs` | `insfma` (positive + negative mismatched scalar) **PASS** |
| **#1a (`nin_16_nout_16` `46 -> 14` spills, `conv96 -24.3%`)** | `PLIRON_A64_LOADSINK_POST=1` | `1e635008` | `vendor/cranelift-codegen/src/context.rs` | Builds cleanly; AArch64-only post-egraph load sink with 16 B `ldp q, q` pair anchoring |

### Remaining Follow-Ups
1. Measure `PLIRON_VSELECT_ZEXT_PEEL=1 PLIRON_LOOPVEC_FMA=1 PLIRON_INSFMA=1 PLIRON_A64_LOADSINK_POST=1` on `tourn` `N=64` (macOS AArch64) and `gemm_cpu` (`PLIRON_INSLOAD=1`, `PLIRON_SLP_W256=1` on x86-64 AVX2), then flip winners default-on.
2. **`tourn` Target #1b**: prevent `elaborate.rs` from sinking pure loop-exit horizontal reduction chains past subsequent loop nests (`1,416 B` spill frame in `nin_16_nout_16`).
3. **`image` x86-64**: preheader min-guard hoisting for multi-slice `chunks_exact` / zip countdown checks (`filter_internal +7.23M`, `filter_symmetric_row/col +6.52M`) and `lower_uwiden_low` hoisted zero (`resize +2.37M`).
4. **`tokio` x86-64**: avoid hoisting all-zero `Vconst` out of non-header cold loop blocks onto function entry (`licm.rs:1194`, `Rx::pop +300k`) and investigate `park_internal` redundant null check (`+215k`).
5. Fix `pliron-clif-opt/tests/a64_div_nonzero.rs` missing `#[cfg(target_arch = "aarch64")]` guard, and check `PLIRON_CARRYCMP` (`aarch64/lower/isle.rs:2601`) on AArch64.
