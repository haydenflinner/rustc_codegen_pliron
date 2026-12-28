# 2026-12-28 — x86-64 Default Flips (`ELAB_CONST_HOIST`, `VSELECT_MASK`), `max_pool2d_backward` (`VSELECT_WIDE_BITCAST`), and `matmul`/`reduce` Follow-Ups

Measured on `big-vps` (Intel Core i7-7700 AVX2/FMA/F16C, NixOS) and validated locally on macOS AArch64 (`harness/gate.py` 202/202 green for each push). All new transforms landed default-off per `AGENTS.md` Rule 2.

---

## 1. Commits Landed on `origin/main`

| Commit | Change | Status |
|---|---|---|
| `0e7235b3` | `PLIRON_ELAB_CONST_HOIST` default-on (`vendor/cranelift-codegen/src/egraph/elaborate.rs`) | Default-on (`=0` off), `gate.py` 202/202 |
| `5f116b22` | `PLIRON_VSELECT_MASK` default-on on x86-64 too (`opts.rs`, `scalarize.rs`, `lower.rs`, `pliron-cfg/src/lib.rs`) | Default-on (`=0` off; `wasm` and x64 `<128`-bit guarded), `gate.py` 202/202 |
| `79e8e854` | `PLIRON_VSELECT_WIDE_BITCAST=1` (`pliron-clif-lower/src/scalarize.rs`, `tests/wide_bitcast_x64.rs`) | Opt-in default-off, `gate.py` 202/202 |
| `e18a4ac1` | `PLIRON_INSLOAD=1` (`pliron-clif-opt/src/{stmerge,ldmerge,pipeline}.rs`, `tests/insload.rs`) | Opt-in default-off, `gate.py` 202/202 |

---

## 2. Popular-10 x86-64 Exact-Count Sweep (`293c6353`, callgrind `2x - 1x`)

10/10 exact checksums, 0 regressions for both flips:

| Crate | Base Ir (`.text`) | `PLIRON_ELAB_CONST_HOIST=1` | `PLIRON_VSELECT_MASK=1` (256/512-bit) |
|---|---:|---:|---:|
| `ripgrep` | `609.345M` (`2,616,810 B`) | **`-15.339M` (`-2.517%`, `-1,164 B`)** | `+0.001M` (`+0 B`) |
| `rayon` | `65.313M` (`498,143 B`) | `-0.000M` (`+0 B`) | `-0.000M` (`+0 B`) |
| `sha2` | `90.591M` (`379,262 B`) | `-0.000M` (`+0 B`) | `-0.000M` (`+0 B`) |
| `httparse` | `126.360M` (`347,678 B`) | **`-1.640M` (`-1.298%`, `+0 B`)** | `-0.000M` (`+0 B`) |
| `csv` | `498.454M` (`444,778 B`) | `+0.001M` (`+0 B`) | `+0.001M` (`-16 B`) |
| `blake3` | `30.105M` (`410,094 B`) | `+0.000M` (`+0 B`) | `+0.000M` (`+0 B`) |
| `zstd` | `325.942M` (`531,859 B`) | `-0.008M` (`-0.002%`, `+128 B`) | `-0.001M` (`+0 B`) |
| `image` | `392.955M` (`868,899 B`) | **`-1.835M` (`-0.467%`, `-172 B`)** | `+0.000M` (`-16 B`) |
| `arrow` | `195.720M` (`18,166,153 B`) | **`-1.114M` (`-0.569%`, `-6,136 B`)** | `+0.000M` (`+0 B`) |
| `tokio` | `268.258M` (`540,721 B`) | `+0.000M` (`+16 B`) | `+0.000M` (`+0 B`) |
| **Net** | — | **`-19.935M` (`-0.766%`, `-7,328 B`)** | **`+0.001M` (`-32 B`)** |

---

## 3. CubeCL x86-64 Kernel Results (`big-vps`, AVX2/FMA/F16C)

### `PLIRON_VSELECT_MASK` 256-bit (`reduce`, `sum_whole_tensor_axis1_1x16777216`)

| Row | `VSELECT_MASK=0` | `VSELECT_MASK=1` (256-bit) | Speedup |
|---|---:|---:|---:|
| `heuristic [f32]` | `19.733 ms` | **`4.333 ms`** | **`4.55×`** |
| `unit [f32]` | `19.821 ms` | **`4.408 ms`** (`15.2 GB/s`, `182` insns) | **`4.50×`** |
| `heuristic [f16]` | `19.393 ms` | `19.222 ms` | flat (see §4) |
| `unit [f16]` | `19.516 ms` | `19.446 ms` (`1.7 GB/s`, `481` insns) | flat (see §4) |

`unit [f32]` emitted `182` instructions total (`vpbroadcastd=1`, `vpand=2`, `vpandn=2`, `vpor=2`).

### `PLIRON_VSELECT_WIDE_BITCAST=1` (`pool`, `max_pool2d_backward`)

Adding temporary rejection logging in `scalarize::plan_wide` produced one exact reject line on `MAX_POOL2D_BWD_RESNET_INIT`:

```text
WIDE_I32_REJECT: llvm.bitcast
```

Admitting only same-length `<n x f32> <-> <n x i32>` `BitcastOp` in `wide_op` (`wide_bitcast_ok`) eliminated all rejections and switched `max_pool2d_with_indices_backward_kernel_e_f32_i_i32_n_64` to pure 256-bit AVX2 (**`vpextrd=0`**, `vpcmpeqd=8`, `vpbroadcastd=1`, `vpand=8`, `vpandn=8`, `vpor=8`, `vaddps=8`, `vmovups=37`, `399` insns):

| Row | LLVM | CLIF baseline (`=0`) | CLIF `VSELECT_WIDE_BITCAST=1` | vs baseline | vs LLVM |
|---|---:|---:|---:|---:|---:|
| `max_pool2d_backward_resnet_init` | `122.031 ms` | `341.287 ms` | **`86.862 ms`** (min `86.150 ms`) | **`3.93×` faster** | **`0.71×` (28.8% faster)** |
| `max_pool2d_backward_deep` | `17.058 ms` | `41.666 ms` | **`16.656 ms`** (mean `17.233 ms`) | **`2.50×` faster** | **`0.98×` (parity)** |

---

## 4. Exact Root Causes Recorded for Next Steps

1. **`matmul_entry_lhs_f32` x86-64** (`97 KB`, `17,024` insns: `3,292 vmovss`, `1,824 vextractf128`, `1,792 vinsertps`, `1,792 vinsertf128`, `1,489 vmovups`, `32 vfmadd213ps`):
   - **All 224 `insertlane.f32x8` chains (`1,792` ops) decompose cleanly**:
     - **`96` chains** (`768` `insertlane` + `768` `extractlane` + `768` `select`): scalarized vector `select` — covered by `5f116b22` (`PLIRON_VSELECT_MASK` default-on).
     - **`128` chains** (`1,024` `insertlane` + `1,024` `load.f32`): contiguous `load.f32 notrap base + 0..28` epilogue copies — targeted by `e18a4ac1` (`PLIRON_INSLOAD=1`).
   - **Inner `fma` loop (`0xc891..0xc928`, 8× copies)**: `slp` emits 128-bit `f32x4` (`4× vfmadd213ps xmm`, reloading/storing stack slot `ss3` every iteration) with a redundant `vmovups %ymm4, %ymm6` copy of the broadcast `xmm4`. Widening `slp` to 256-bit `f32x8` on AVX2 (and checking why AArch64 `Simple Unit` emitted `0 fmla` on older CubeCL `902ef338`) remains open.
2. **`reduce` `1x16777216 [f16]`** (`unit_composition_kernel_ea_f32_el_f16_er_f16_e_f16_vo_32_6a271ff3.clif.o`, `3,064 B`, `481` insns, `19.446 ms`):
   - Hot loop emits `32× (vpinsrw + testb + je + movaps + vcvtph2ps + vinsertps)` because `<32 x f16>` stayed narrow (`8× F16X4`, hitting the x64 `<128`-bit `lower.rs` fallback).
   - Adding scalar-condition `SelectOp` to `scalarize::half_wide_op` alone left the object at `3,064 B` unchanged, so another op in the kernel (log `plan_wide` rejects on `f16` with `PLIRON_TRACE`) is still rejecting `<32 x f16>` from `4× F16X8` / `4× F32X8`.
3. **Follow-ups**: sweep `PLIRON_VSELECT_WIDE_BITCAST=1` and `PLIRON_INSLOAD=1` on `popular-10` x86-64 and `cubek` (`gemm_cpu` for `INSLOAD`, `pool` correctness suite for `VSELECT_WIDE_BITCAST`) before flipping default-on; residual `PLIRON_ELABKEEP_SIB=cost3` and `PLIRON_A64_LOADSINK_USE` v2.
