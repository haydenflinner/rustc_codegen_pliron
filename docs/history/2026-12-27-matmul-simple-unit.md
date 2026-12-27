# 2026-12-27: `Simple Unit (max tile)` (`matmul_entry_lhs_{f16,f32}`) & `PLIRON_ELABKEEP_SIB=imul`

Measured on Apple M3 Max (`FEAT_FP16=1`, isolated `--shared` clone `target/cubecl-hd` at CubeCL `902ef338` + `docs/cubecl-burn/cubecl.patch` + Cubek `f5e1891f`, removed after measurement). All new transforms land **default-off** per `AGENTS.md` Rule 2.

---

## 1. Root Causes of `Simple Unit (max tile)` (`matmul_entry_lhs_{f16,f32}`)

1. **Scalarized vector `select` with splatted-bool condition (`f16`: `2,048` `fcsel`, `f32`: `1,536` `fcsel`)**:
   - CubeCL's `kernel.pliron` emits `llvm.select(shuffle_vector(insertelement(poison, c, 0), [0, 0, ...]), x, y)` on `<32 x f16>` and `<16 x f32>`.
   - `pliron-clif-lower/src/scalarize.rs::native_leafwise` didn't keep scalar-condition `SelectOp`, so it split every vector select into 32/16 scalar `extractelement + fcsel + insertelement` chains (`cmp; fcsel; mov.h/mov.s`).
   - Fix (**opt-in `PLIRON_VSELECT_MASK=1`**):
     - `pliron-clif-lower/src/scalarize.rs`: `peel_splat_bool_selects` peels `shuffle_vector(insertelement(base, scalar_c, 0), [0..])` to `scalar_c` and `native_leafwise` keeps scalar-condition vector `SelectOp` intact.
     - `vendor/cranelift-codegen/src/opts/pliron.isle` + `opts.rs`: rewrites `select(ty_vec128/64, scalar_int, x, y)` to `bitcast(vt, bitselect($I32X4/$I32X2, splat(select($I32, c, -1, 0)), ...))` (with zero-arm `bitselect -> band` and `bitcast(all_zero) -> all_zero`), CSE-ing one shared `csetm` + `dup` across all 4 sibling tile-load leaves.
   - Unit tests: `pliron-clif-opt/tests/vselect_mask.rs` (3/3, interpreter-verified + 4-sibling CSE), `pliron-clif-lower/tests/vselect_mask_scalar.rs` (2/2, both raw scalar `i1` and `insertelement`+`shuffle_vector` splat-bool on `<16 x f32>` and `<32 x f16>`).

2. **Scalarized `f16 -> f32` matmul inner K-loop (`matmul_entry_lhs_f16`: `0` `fmla`, `128` `fmadd`, `133` `fcvt`)**:
   - `pliron-clif-opt/src/slp.rs` had no `Opcode::Fpromote` support, preventing packing of `acc[m*32 + n] += fpromote(lhs) * fpromote(rhs[k*32 + n])` even though AArch64 lowering already supports `fvpromote_f16` (`fcvtl.4s, v.4h`, baseline ARMv8.0-A NEON).
   - Fix (**opt-in `PLIRON_SLP_FPROMOTE=1`**): `Pack::FpromoteF16` + `pack_fpromote_f16` in `pliron-clif-opt/src/slp.rs` (gated `!x64` / `allow_fpromote_f16`) packs 4 adjacent `fpromote.f32(load.f16)` lanes into `load.f16x4` + `fvpromote_f16.f32x4`.
   - Unit test: `pliron-clif-opt/tests/slp_fpromote_f16.rs` (2/2, `fcvtl` + `fmla`, zero `fmadd`, non-contiguous rejected).

---

## 2. `gemm_cpu` `Simple Unit (max tile)` Results

Static AArch64 object counts (`llvm-objdump -d`):

| Kernel | Variant | insns | spills | `fmla` | `fmadd` | `fcsel` | `fcvtl` | `fcvt` | `and.16b` | `csetm` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `matmul_entry_lhs_f16` | `llvm` | 2,944 | 590 | 32 | 0 | 0 | 32 | 4 | 256 | 0 |
| `matmul_entry_lhs_f16` | `base` | 14,775 | 2,365 | 0 | 128 | 2,048 | 0 | 133 | 0 | 0 |
| `matmul_entry_lhs_f16` | `vsel3` (`VSELECT_MASK=1`) | 7,042 | 2,371 | 0 | 128 | **0** | 0 | 133 | 0 (`bif.16b`) | 64 |
| `matmul_entry_lhs_f16` | `fprom` (`SLP_FPROMOTE=1`) | 14,083 | 2,364 | **32** | **0** | 2,048 | **32** | **5** | 0 | 0 |
| `matmul_entry_lhs_f16` | **`both3` (`VSELECT_MASK=1 SLP_FPROMOTE=1`)** | **6,300 (−57.4%)** | 2,383 | **32** | **0** | **0** | **32** | **5** | 0 (`bif.16b`) | 64 |
| `matmul_entry_lhs_f32` | `llvm` | 10,625 | 3,959 | 1,024 | 0 | 0 | 0 | 0 | 384 | 0 |
| `matmul_entry_lhs_f32` | `base` | 23,115 | 2,751 | 0 | 256 | 1,536 | 0 | 0 | 0 | 0 |
| `matmul_entry_lhs_f32` | **`vsel3`/`both3` (`VSELECT_MASK=1`)** | **17,671 (−23.6%)** | 2,737 | 0 | 256 | **0** | 0 | 0 | **384** | 96 |

Runtime medians (`Square`, `CUBEK_BENCH_STRATEGIES=simple`, single-run under shared machine load):

| Variant | `b=2 1024³ [f32]` | `b=2 1024³ [f16]` | `b=1 1536³ [f32]` | `b=1 1536³ [f16]` |
|---|---:|---:|---:|---:|
| `llvm` | 45.78 ms | 30.77 ms | 81.25 ms | 48.55 ms |
| `base` | 224.83 ms | (dropped) / 181.54–370.34 ms | 370.34 ms | 324.51 ms |
| `fprom` | 283.97 ms | **48.20 ms (1.57×)** | 252.71 ms | 133.46 ms |
| `both` (`fprom` pre-peel) | 231.88 ms | 50.65 ms | 374.68 ms | 91.20 ms |
| `both2` (`fprom` pre-peel) | 134.24 ms | **33.57 ms (1.09×)** | 230.99 ms | **63.75 ms (1.31×)** |
| `both3` (`vsel`+`fprom`) | 251.05 ms | **57.54 ms** | 360.50 ms | **81.99 ms** |

---

## 3. Priority #2: `PLIRON_ELABKEEP_SIB=imul` (mode `4`)

Added `PLIRON_ELABKEEP_SIB=imul` (mode `4`) in `vendor/cranelift-codegen/src/egraph/{elaborate.rs,mod.rs}` with an O(N) unique-mul-id tracker (`sub_mul`) so a single `imul` reused across a DAG is not double-counted as cost 2. Unit tests: `pliron-clif-opt/tests/elabkeep_sib_imul.rs` (keeps 2-`imul` tree, skips 2-`fmul` tree, skips single-`imul` DAG diamond).

- **`pool` (`pool2d_direct`)**: exact match to `=mul`:
  - `pool2d_direct_e_f32_n_16_0c5e88e`: `298i / 41sp / 36 mul` (base `298i / 41sp / 36 mul`)
  - `pool2d_direct_e_f32_n_16_72b9b25`: **`316i / 38sp / 40 mul`** (base `351i / 42sp / 56 mul`)
  - `pool2d_direct_e_f32_n_64_31a9ee9`: **`368i / 42sp / 32 mul`** (base `398i / 48sp / 48 mul`)
- **`popular/irdiff.py` (`--iters 1`, same debug dylib)**:
  - `image`: `base 237.76M` → `imul 238.48M` (**`+0.72M`** in `image::imageops::sample::resize` / `slice/iter/macros.rs:180`, same as `=mul`).
  - `rayon`: `base 83.40M` → `imul 83.80M` (**`+0.40M`** in `popular_rayon/src/main.rs:52`, same as `=mul`).
  - Even with DAG dedup, both sites carry genuinely `2+` distinct int multiplies (or a div) in the pinned subtree, so `=imul` stays default-off pending a higher threshold (`sub_cost >= 3`) or loop-header placement refinement.

---

## 4. Remaining Follow-Ups

- **`matmul_entry_lhs_f32` `0 → 1,024 fmla`**: `PLIRON_SLP_SLOT_CANON=1` was a no-op (`23,125i`, `0 fmla`), and `matmul_entry_lhs_f16` hit `32 fmla` on the exact same loop structure, so next step is tracing `slp::try_block` / `analyze` directly on `f32`'s unrolled 16-wide `acc[k*16 + n] += lhs * rhs[m*16 + n]` body.
- **`matmul_entry_lhs_f16` residual (`6,300i` vs `2,944i`)**: `f16` emitted `bif.16b` with a zero vector instead of `and.16b` (folding `all_zero` for `f16x8` zero vectors in `pliron.isle` or `lower.rs` drops the zero-reg live range and helps spills: `2,383` vs `590`).
- **`PLIRON_VSELECT_MASK` `cset; and; cmp; csetm` -> `csetm`**: `select($I32, icmp, -1, 0)` didn't collapse all the way to a single `csetm`.
- **`PLIRON_ELABKEEP_SIB`**: try `sub_cost >= 3` (since DAG-deduped `=imul` still matched `image`/`rayon` `+0.72M`/`+0.40M`).
- **`PLIRON_A64_LOADSINK_USE` v2**: not yet re-traced on `cpu_gemm_kernel` (queued after `Simple Unit`).
