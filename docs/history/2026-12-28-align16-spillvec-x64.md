# 2026-12-28: x86-64 `spill_vec` + `shuffle256_memory` 16-byte Alignment Cap (`PLIRON_ALIGN16_SPILLVEC_X64`)

Measured on real Linux x86-64 AVX2/FMA/F16C (`big-vps`, Intel i7-7700, NixOS) in an isolated `--shared` clone of `burn-x64/{pliron,cubecl-latest,cubek-latest}` (`pliron 102f46df`, `cubecl ffcd704b8`, `cubek b5c1f785`, zero-LLVM `jitload` build by dropping `llvm` from `cubecl-cpu`/`cubecl-llvm` defaults in the clone; removed after measurement). Lands **default-off** (`PLIRON_ALIGN16_SPILLVEC_X64=1`) per `AGENTS.md` Rule 2.

---

## 1. Change & Soundness

In `pliron-clif-lower/src/lower.rs`:
- Added `spill_vec_cap16(&self, al: u64) -> bool`: true when `al > 16` and either `(aarch64 && PLIRON_ALIGN16_LOCAL_A64=1)` or `(x64 && PLIRON_ALIGN16_SPILLVEC_X64=1)`.
- Updated `spill_vec` to return `(p, es, mf)` (clearing `aligned` via `MemFlagsData::new().with_notrap()` when capped at 16 B) and propagated `mf` to every caller (`ExtractElementOp` scalar/vector, `InsertElementOp` scalar/vector reloads, `shuffle256_memory`, `vswizzle`).
- Capped `slot(32, 32)` → `slot(32, 16)` (with `with_notrap()`) in `shuffle256_memory` and its fallback.
- **Soundness:** `vendor/cranelift-codegen/src/isa/x64/lower.isle` emits unaligned `x64_movdqu_{load,store}` (L3956/4111) and `x64_vmovups_{ya,za,yb_mem,zb_mem}` (L6888–6918) for all 128/256/512-bit vector loads/stores, with zero `MemFlags::aligned()` checks and zero `vmovaps`/`movdqa` load/store rules.

---

## 2. Bidirectional x86-64 Regression Test

`pliron-clif-lower/tests/align16_spillvec_x64.rs` (`#[cfg(target_arch = "x86_64")]`): lowers `ExtractElementOp` with a dynamic index on `<8 x f32>` under AVX2 (`has_avx=true`, `has_avx2=true`) and asserts the disassembly contains neither `0xffffffffffffffe0` nor `$-0x20`.
- `PLIRON_ALIGN16_SPILLVEC_X64=1` on `big-vps`: **1/1 passed** (`explicit_slot 32, align = 16`, `store notrap v3, v4`).
- `PLIRON_ALIGN16_SPILLVEC_X64=0` on `big-vps`: **failed as expected**, emitting `lea (%rsp),%r8; lea 0x1f(%r8),%rdi; and $0xffffffffffffffe0,%rdi; vmovups %ymm0,(%rdi)`.

---

## 3. Linux x86-64 AVX2 `gemm_cpu` (`CpuGemm (tile-DSL CPU)`) Results

### Static Object Counts (`objdump -d`, `CUBECL_PLIRON_DUMP_OBJ`)

Total `realign` (`and $-0x20` / `0xffffffffffffffe0`) across all 4 `unit_composition_kernel_*` objects: **`8 → 0`**.

| Kernel | Variant | insns | `realign` | frame | `vmovups` st | `vmovups` ld | `movdqu` | `rsp` refs |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `f32_vo_8_45625c78` | `=0` | 754 | 4 | 1984 B | 85 | 78 | 0 | 216 |
| `f32_vo_8_45625c78` | **`=1`** | **586 (−22.3%)** | **0** | **1088 B (−45.2%)** | **34 (−60.0%)** | **30 (−61.5%)** | 0 | **162 (−25.0%)** |
| `f32_vo_8_a9f70d62` | `=0` | 698 | 4 | 1952 B | 85 | 78 | 0 | 199 |
| `f32_vo_8_a9f70d62` | **`=1`** | **530 (−24.1%)** | **0** | **1056 B (−45.9%)** | **34 (−60.0%)** | **30 (−61.5%)** | 0 | **141 (−29.1%)** |
| `f16_vo_16_01d92009` | `=0` | 394 | 0 | 768 B | 44 | 0 | 18 | 87 |
| `f16_vo_16_01d92009` | **`=1`** | **375 (−4.8%)** | 0 | **304 B (−60.4%)** | 44 | 0 | 18 | **84** |
| `f16_vo_16_902bebaf` | `=0` | 441 | 0 | 848 B | 43 | 2 | 18 | 95 |
| `f16_vo_16_902bebaf` | **`=1`** | **417 (−5.4%)** | 0 | **336 B (−60.4%)** | 44 | 0 | 18 | **90** |

### Runtime Medians (`CUBEK_BENCH_SAMPLES=5`, 3 runs: 1 dump + 2 interleaved; `loadavg` ~19 on shared VPS)

| Problem | `=0` runs (ms) | `=0` median | `=1` runs (ms) | `=1` median | Speedup (`=0/=1`) |
|---|---|---:|---|---:|---:|
| `Square (b=2 1024³) [f32]` | 402.19 / 340.67 / 407.99 | **402.19** | 170.87 / 186.40 / 153.63 | **170.87** | **2.35×** (non-overlapping) |
| `Square (b=1 1536³) [f32]` | 539.43 / 624.84 / 413.65 | **539.43** | 379.55 / 375.66 / 260.99 | **375.66** | **1.44×** (non-overlapping) |
| `Rect (b=1 512³) [f32]` | 18.56 / 23.52 / 13.66 | **18.56** | 11.68 / 15.94 / 15.98 | **15.94** | **1.16×** (load-noisy) |
| `Square (b=2 1024³) [f16]` | 256.89 / 222.98 / 158.36 | **222.98** | 179.16 / 234.91 / 164.68 | **179.16** | **1.24×** (load-noisy) |
| `Rect (b=1 512³) [f16]` | 18.99 / 16.98 / 12.55 | **16.98** | 6.23 / 20.77 / 10.67 | **10.67** | **1.59×** (load-noisy) |
| `Square (b=1 1536³) [f16]` | 294.82 / 323.04 / 303.21 | **303.21** | 330.50 / 355.09 / 269.68 | **330.50** | 0.92× (load-noisy) |
| `[bf16]` (all 3 shapes) | PANIC | — | PANIC | — | pre-existing (see §4) |

---

## 4. Separate Pre-Existing x86-64 AVX2 Bug Caught (`bf16`)

All 3 `CpuGemm [bf16]` rows panic identically under both `=0` and `=1` inside `unit_composition_kernel_ea_f32_el_bf16_er_bf16_e_bf16_vo_16_c605dce3`:
```
assertion `left == right` failed: put_in_xmm_mem_128: expected a 128-bit value, got value of type f32x8
```
**Root cause:** when `NATIVE_BF16` is false (Intel i7-7700 AVX2 has no AVX-512 BF16), `pliron-clif-lower/src/scalarize.rs::plan_wide` (L1172, L1225) does not lock `<n x bf16>` to `<n x f32>`, so `<8 x f32>` widens to `f32x8` while `pliron-clif-lower/src/lower.rs::vcast_bf16` (L12547) unconditionally emits `clt::F32X4`, producing mismatched `fma(f32x8, f32x4, f32x8)` operands. Left separate from this commit for a dedicated fix + regression test.

---

## 5. Follow-Ups

- Flip `PLIRON_ALIGN16_SPILLVEC_X64` default-on in a separate commit once approved (per `AGENTS.md` Rule 2; keep `=0` off switch).
- Fix the pre-existing `bf16` x86-64 AVX2 `plan_wide` / `vcast_bf16` mismatch.
- Continue residual queue: `matmul_entry_lhs_f32` `0 → 1,024 fmla` trace, `PLIRON_ELABKEEP_SIB` `sub_cost >= 3`, `PLIRON_A64_LOADSINK_USE` v2.
