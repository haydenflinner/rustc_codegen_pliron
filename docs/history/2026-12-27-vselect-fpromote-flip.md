# 2026-12-27: `PLIRON_VSELECT_MASK` & `PLIRON_SLP_FPROMOTE` Default-On Flip + `CpuGemm` `x19` Alloca Discovery

Measured on Apple M3 Max against latest-master CubeCL/CubeK (`cubecl ffcd704b8`, `cubek b5c1f785`, `docs/cubecl-burn/latest/{cubecl,cubek}.patch`) using an isolated `--shared` clone `target/{cubecl,cubek}-latest-hd` (`CUBEK_BENCH_SAMPLES=5`, `stable` host, CLIF JIT).

---

## 1. Pre-Flip Safety & Polish (`c538f025`)

1. **`PLIRON_VSELECT_MASK` target safety (`lower.rs`, `opts/pliron.isle`)**:
   - Dropped the `ty_vec64` (`$I32X2`) rule from `opts/pliron.isle`: AArch64 already lowers `select(ty_vec64, c, x, y)` natively to a single `fcsel d, d, d, cc` (2 instructions: `ands; fcsel` vs 3 for `csetm; dup.2s; bsl.8b`), and x64/wasm lack `$I32X2` `bitselect`.
   - `lower::lower_to_jit_object` now sets `pliron_set_aarch64_target` / `pliron_set_x64_target` from `isa.triple().architecture` so JIT embedders (CubeCL) get the right target defaults automatically.
   - `lower.rs` `SelectOp` emits a safe lane-by-lane `extractlane/select/insertlane` fallback for scalar-condition vector selects on unsupported targets/widths (`wasm`, `x64` `<128`-bit or off).
2. **`bmask` direct `csetm` (`vendor/cranelift-codegen/src/isa/aarch64/lower.isle`)**:
   - Added `lower_bmask_cond` using `is_nonzero_cmp`, eliminating the 4-instruction `cset; and #255; cmp #0; csetm` sequence in favor of `cmp; csetm` (or `tst #255; csetm` for non-compare `i8` values).
   - Verified by `vselect_mask.rs` (`!dis.contains("cset ")`, `csetm_n == 1`, `dup_n == 1`, `and_n == 4`).
3. **`PLIRON_SLP_FPROMOTE` target safety (`slp.rs`, `pipeline.rs`)**:
   - Threaded `allow_fpromote_f16` through `slp::try_block`, `run_with_fpromote`, and `run_stores_with_fpromote`; `pipeline.rs` (`s_slp`, `s_slp2`) passes `p.target.is_aarch64()` so x64 and wasm (`waffle`) never emit `fvpromote_f16`.

---

## 2. Latest-Master CubeCL/CubeK Results

### `reduce` — `sum_whole_tensor_axis1_1x16777216` (`heuristic`, `checked_io` Genus 1)

| Problem | `llvm` | `base` | `PLIRON_VSELECT_MASK=1` | Speedup vs `base` | Ratio vs `llvm` | Static Insns (`base` → `vsel` vs `llvm`) |
|---|---:|---:|---:|---:|---:|---|
| `1×16777216 [f32]` | `1.500 ms` | `6.090 ms` | **`1.998 ms`** | **3.05×** | `1.33×` (was `4.06×`) | `215i / 16 fcsel` → **`143i / 0 fcsel`** (vs `134i`) |
| `1×16777216 [f16]` | `2.154 ms` | `6.542 ms` | **`1.127 ms`** | **5.80×** | **`0.52×`** (was `3.04×`) | `348i / 32 fcsel` → **`194i / 0 fcsel`** (vs `227i`) |

### `gemm_cpu` — `Simple Unit (max tile)` & `CpuGemm (tile-DSL CPU)`

| Strategy / Problem | `llvm` | `base` | `vsel` | `fprom` | `both` |
|---|---:|---:|---:|---:|---:|
| `Simple Unit` / `b=2 1024³ [f32]` | `55.86 ms` | `167.34 ms` | `141.58 ms` | `147.57 ms` | `168.52 ms` |
| `Simple Unit` / `b=2 1024³ [f16]` | `55.96 ms` | `424.54 ms` | `121.56 ms` | **`36.70 ms`** | **`49.41 ms`** |
| `Simple Unit` / `b=2 1024³ [bf16]` | `29.29 ms` | `381.63 ms` | `182.48 ms` | `183.83 ms` | `184.75 ms` |
| `Simple Unit` / `b=1 1536³ [f16]` | `51.99 ms` | `309.51 ms` | `198.23 ms` | **`62.33 ms`** | `119.31 ms` |
| `CpuGemm (tile-DSL)` / `b=2 1024³ [f32]` | `54.00 ms` | `61.10 ms` | **`50.60 ms`** | `62.71 ms` | `54.81 ms` |
| `CpuGemm (tile-DSL)` / `b=2 1024³ [f16]` | `29.04 ms` | `55.79 ms` | `54.81 ms` | `54.88 ms` | `54.87 ms` |
| `CpuGemm (tile-DSL)` / `b=2 1024³ [bf16]` | `29.48 ms` | `57.28 ms` | `55.59 ms` | `55.76 ms` | `55.85 ms` |
| `CpuGemm (tile-DSL)` / `b=1 512³ [f16]` | `1.88 ms` | `3.58 ms` | `3.55 ms` | `3.56 ms` | `3.54 ms` |
| `CpuGemm (tile-DSL)` / `b=1 512³ [bf16]` | `1.86 ms` | `3.69 ms` | `3.66 ms` | `3.67 ms` | `3.63 ms` |
| `CpuGemm (tile-DSL)` / `b=1 1536³ [f16]` | `51.28 ms` | `102.62 ms` | `101.48 ms` | `101.52 ms` | `104.98 ms` |
| `CpuGemm (tile-DSL)` / `b=1 1536³ [bf16]` | `50.80 ms` | `105.68 ms` | `105.19 ms` | `104.80 ms` | `105.11 ms` |

*Note:* Static `gem_base` vs `gem_both` on `Simple Unit (max tile)`:
- `matmul_entry_lhs_f16`: `16,776i / 2,048 fcsel / 132 fcvt / 128 fmadd` → **`8,320i / 0 fcsel / 32 fcvtl / 4 fcvt / 0 fmadd`**.
- `matmul_entry_lhs_bf16`: `23,750i / 2,048 fcsel` → **`9,816i / 0 fcsel`**.
- `matmul_entry_lhs_f32`: `24,728i / 1,536 fcsel` → **`19,579i / 0 fcsel`**.

---

## 3. Qualification Checks

- `pliron-clif-opt`: `vselect_mask` (`3/3`, incl. `!dis.contains("cset ")`, native `fcsel d` on `f32x2`, interpreter equivalence), `slp_fpromote_f16` (`2/2`).
- `pliron-clif-lower`: `vselect_mask_scalar` (`2/2`), `x64_cubecl_tail` (`2/2`).
- `wasm_smoke` with `PLIRON_VSELECT_MASK=1 PLIRON_SLP_FPROMOTE=1`: **pass (`5.7s`)**.
- `bench/popular/irdiff.py` (`aarch64-unknown-linux-musl`, exact callgrind, `--iters 1`, `base` vs `PLIRON_VSELECT_MASK=1 PLIRON_SLP_FPROMOTE=1`):
  - `image`: `237.76M` → `237.76M` (`+0`, `chk 15946090539388248694` exact).
  - `rayon`: `83.40M` → `83.40M` (`+0`, `chk 15915600062197690628` exact).
- Off switches preserved: `PLIRON_VSELECT_MASK=0`, `PLIRON_SLP_FPROMOTE=0`.

---

## 4. Exact Root Cause of `CpuGemm (tile-DSL CPU)` `f16`/`bf16` (`1.92×–2.08×`)

Disassembling `unit_composition_kernel_ea_f32_el_{f16,bf16}_er_*_vo_8_*` showed `PLIRON_VSELECT_MASK` and `PLIRON_SLP_FPROMOTE` were **not** the bottleneck for `CpuGemm (tile-DSL CPU)` — instead, both `f16` (`569i / 116sp` vs LLVM `356i / 29sp`) and `bf16` (`661i / 119sp` vs LLVM `356i / 29sp`) have an **over-aligned 32-byte scratch local `alloca`**:

```asm
mov  x19, sp
add  x19, x19, #0x1f
and  x19, x19, #0xffffffffffffffe0   ; dynamic 32-byte-aligned alloca!
...
ldr    q24, [x0, w28, uxtw #4]
fcvtl  v13.4s, v24.4h
str    q13, [x19]                    ; dead scratch store #1
str    q13, [sp, #0x1f0]             ; spill (880 B frame vs LLVM 144 B!)
fcvtl2 v24.4s, v24.8h
str    q24, [x19, #0x10]             ; dead scratch store #2
```

Because `dse`/`slotprom` cannot eliminate dead `str/stp` stores through the dynamic aligned pointer `x19`, all 32 widened A-tile vectors stay live and execute:
- **64+ dead `str/stp [x19]` stores** in the inner K-loop (identical in `bf16_vo_8_23d0`!),
- **`40 fcvtl + 40 fcvtl2`** vs LLVM's **`8 + 8`** (`5×` conversions; LLVM loads 4 `q` regs and converts scalar lane `mov h23, v17[k]; fcvt s23, h23` right before `fmla.4s v, v, v23[0]`),
- **`116–119` spills** vs LLVM's **`29`** (`0x370` = 880 B frame vs `0x90` = 144 B frame).

Fixing dead-store/alloca elimination for over-aligned local allocas (`x19 = (sp + 31) & !31`) is the direct next step to close `CpuGemm (tile-DSL CPU)` `f16`/`bf16` (`1.92×–2.08×`).

*(Note: during measurement, `env $ENV_EXTRA` in zsh failed to word-split, caught immediately by byte-identical `.o` counts; all reported numbers above are from the properly split re-run.)*
