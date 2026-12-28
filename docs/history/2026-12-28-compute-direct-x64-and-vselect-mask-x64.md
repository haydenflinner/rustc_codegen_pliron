# 2026-12-28: x86-64 `compute_direct` (`PLIRON_ELAB_CONST_HOIST=1`) and `VSELECT_MASK` 256/512-bit port

Measured on `big-vps` (Intel Core i7-7700, AVX2/FMA/F16C, NixOS) using an isolated `--shared` clone of `cubecl-latest` + `pliron` (`/persist/pliron/burn-x64-eo`, removed after measurement). All new behavior stays **default-off** per `AGENTS.md` Rule 2 pending a `popular-10` x86-64 no-regression sweep.

---

## 1. `PLIRON_ELAB_CONST_HOIST=1` (`compute_direct` x86-64: 3.0×–3.4× speedup → 1.00×–1.10× LLVM)

### Root Cause
In `compute_direct_throughput_i_{f32,f16,bf16}_n_16`, the pipeline (`dgvn3`) produced a clean 3-instruction loop header (`block16`: `iadd`, `icmp`, `brif`) and hoisted the 75-instruction constant vector setup (`ishl(outer, 3) -> iadd -> fcvt_from_uint -> fadd/insertlane` producing `v127, v128, v199, v200`) into `block6` (the outer loop preheader).

Then the **compile-path** `egraph_pass` (`vendor/cranelift-codegen/src/context.rs:278`) re-elaborated the function:
- Because the elaborator placed 0-operand scalar constants (`iconst 3`, `f32const`) inside `block16` (loop `loop3`), `keep_out_of_loop` (`elaborate.rs:931`) saw `orig_in == false` but `args_in == true` and broke at `loop3` for `ishl(outer, 3)`.
- That single refusal cascaded transitively through `iadd`, `fcvt_from_uint`, and all ~75 `fadd`/`insertlane` instructions, re-sinking the entire setup into the 8×-unrolled inner loop header (`0x757..0xb1b`, 96 `vinsertps` + `cvtsi2ss` + `vmovups` per 8 iterations; `c71: jb 757`).
- Note: `PLIRON_COMPILE_EGRAPH=0` bypassed the sink immediately (`f32 370.3`, `f16 434.0`, `bf16 402.1 GOPS/s`). Also tested `PLIRON_ELAB_ORDER=1` (restoring round-robin FMA order in `block17`); on Skylake OoO it gave no measurable gain on top of `PLIRON_ELAB_CONST_HOIST=1`, so it was dropped to keep the patch minimal.

### Fix
In `vendor/cranelift-codegen/src/egraph/elaborate.rs` (opt-in `PLIRON_ELAB_CONST_HOIST=1`):
- Added `is_hoistable_const_val` (`Opcode::Iconst | Opcode::F32const | Opcode::F64const`).
- Generalized `keep_out_of_loop`'s `keep_addr` constant-operand rule (`args_in` check and `e.hoist_block` operand cloning) so 0-operand scalar constants placed inside a loop do not trap otherwise loop-invariant pure instructions inside it.

### Results (`CUBECL_THROUGHPUT_CACHE=off`, `big-vps` i7-7700)

| Config | `f32` GOPS/s | `f16` GOPS/s | `bf16` GOPS/s |
|---|---:|---:|---:|
| LLVM control | 318–431 | 351–386 | 412–428 |
| CLIF baseline (`=0`) | 136.5 | 102.4 | 134.3 |
| **`PLIRON_ELAB_CONST_HOIST=1`** (3 reps) | **358.1 / 399.6 / 425.6** | **332.7 / 417.4 / 425.6** | **362.1 / 417.4 / 436.9** |
| `PLIRON_ELAB_CONST_HOIST=1` + `PLIRON_ELAB_ORDER=1` (3 reps) | 362.1 / 414.8 / 422.8 | 364.1 / 381.0 / 436.9 | 346.8 / 420.1 / 431.2 |

- `compute_direct_throughput_i_f32_n_16_a7962807.clif.o`: `4,504 -> 4,232 B`; inner loop back-edge jumps straight to `0x1b3` (`add $0x8, %rcx` + 64 `vfmadd213ps` + `lea`/`cmp`/`jb 1b3`, zero `vinsertps`/`cvtsi2ss`/`vmovups` inside the loop).
- Note: `PLIRON_ELAB_CONST_HOIST=1` also fixes the same sink observed in `f16`/`bf16` (`elabkeepdbg`: `orig_in false args_in true` on `ishl`/`fcvt`).

### Tests
- `pliron-clif-opt/tests/elab_const_hoist.rs`: bidirectional (`=1` PASS on macOS AArch64 and Linux x86-64; `=0` FAIL exit 101 on both).

---

## 2. `VSELECT_MASK` 256/512-bit port (`opts/pliron.isle`)

### Change
Extended `vendor/cranelift-codegen/src/opts/pliron.isle` (`PLIRON_VSELECT_MASK=1`, still default-off on x86-64) from `ty_vec128` (`$I32X4`) to:
- `ty_vec256` (`$I32X8`, AVX2/AVX `vpbroadcastd` + `vpand`/`vpandn`/`vpor`), and
- `ty_vec512` (`$I32X16`, AVX-512 `vpbroadcastd` + `vpandd`/`vpandnd`/`vpord`),
plus the corresponding zero-arm `bitselect` -> `band` / `band(bnot)` rules (`isa/x64/lower.isle` already lowers 256/512-bit `splat`, `bitselect`, `band`, and `bnot`, and `PLIRON_X64_VPANDN` is already default-on).

### Evidence & Tests
- `pliron-clif-opt/tests/vselect_mask_x64.rs`:
  - Linux x86-64 (`big-vps`): `=1` **3/3 PASS** (`select_f32x8_zero_arms_use_mask_band`, `select_f16x8_and_f16x16_use_mask_and_equiv`, and `#[cfg(target_arch = "x86_64")]` `select_i32x8_and_i32x16_compile_x64` asserting real AVX2 `vpbroadcastd`+`vpand`+`vpor` and AVX-512 `splat.i32x16`+`bitselect`); `=0` **0/3 FAIL** (exit 101).
  - macOS AArch64: `=1` **2/2 PASS** (note the egraph folded left-zero `bitselect` directly to `splat(select(v0, 0, -1)) + band` with no `bnot`); `=0` **0/2 FAIL** (exit 101).
- Baseline probe on `big-vps` `reduce` (`sum_whole_tensor_axis1_1x16777216`, `burn-x64` binary with only 128-bit `ty_vec128` rules):
  - `f32`: LLVM `2.201 ms` | CLIF `VSELECT_MASK=0`: `35.976 ms` | CLIF `VSELECT_MASK=1` (128-bit only): `21.710 ms` (**1.66× faster**).
  - `f16`: LLVM `5.313 ms` | CLIF `VSELECT_MASK=0`: `38.970 ms` | CLIF `VSELECT_MASK=1` (128-bit only): `22.219 ms` (**1.75× faster**); `unit_composition_kernel_ea_f32_el_f16_er_f16_e_f16_vo_32_5b868576.clif.o` still had 32× `vpinsrw`+`test`+`je`+`vcvtph2ps` pending the 256-bit rule rebuild.

---

## 3. Open Follow-Ups
1. Run `popular-10` x86-64 no-regression sweep for `PLIRON_ELAB_CONST_HOIST=1` and x64 `PLIRON_VSELECT_MASK=1` before flipping either default-on.
2. Rebuild `cubek` `reduce` with the new 256-bit `opts/pliron.isle` rules and re-measure `sum_whole_tensor_axis1_1x16777216_{f32,f16}` (also inspect remaining scalar `f16` `vpinsrw` masked loads if any persist).
3. `max_pool2d_with_indices_backward_kernel_e_f32_i_i32_n_64` (`cubek-latest` `b5c1f78`): confirmed `PLIRON_VSELECT_WIDE` is already default-on in `pliron-cfg`, and explicit `PLIRON_VSELECT_WIDE=1` still emitted `load.i32x4` (16-byte stride) and `vpextrd=64 vpcmpeqd=0` (`after jumpthread` showed `v448..v463 = load.i32x4` and `v481..v496 = splat.i32x4`). Unlike 2026-12-26 (`1,011 -> 401 insns`), something in `b5c1f78`'s kernel causes `scalarize::plan_wide` to reject `(i32, 64)` while keeping `(f32, 64)` wide; add rejection logging for `i32` in `plan_wide` to pinpoint the op.
4. Priority-zero escalation (`tourn` N=64 batch inference `1.302×` / `matmul_entry_lhs_f32` `0` vs `1,024 fmla` + `conv2d` implicit-gemm): pending kernel-name handoff from `neon-arrow` and tracing `slp.rs` on `f32`'s unrolled 16-wide matmul loop.
