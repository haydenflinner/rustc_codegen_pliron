# 2026-12-28 — `PLIRON_*` Env-Gate / Dead-Default-On Audit, `image`/`tokio` Opt-Ins, and `tourn` `N=64` + `gemm_cpu` Flips

Covers the full env-gate & corpus-firing audit across `vendor/` and all pliron crates, the `image` (`mintrip_step`) & `tokio` (`licm_cold_vzero`) investigations, deterministic `tourn` `N=64` (macOS AArch64, `enclosure-champion.mpk`) and `cubek` `gemm_cpu` (Linux x86-64 AVX2/FMA/F16C) sweeps, and four default-on flips.

---

## 1. Systematic `PLIRON_*` Env-Gate & Corpus-Firing Audit

Static audit over all `494` `DEFAULT_ON` flags, `80` `DEFAULT_VALUES` flags, and `2,005` unique `PLIRON_*` literals in non-test `.rs`:
- **0** unread `DEFAULT_ON`, **0** unread `DEFAULT_VALUES`, **0** duplicates, **0** overlap, **0** case collisions, **0** `env_set` on `DEFAULT_ON`.
- **8/8** `vendor/` `DEFAULT_VALUES` fallbacks match `pliron-cfg`.
- **EXACTLY 2** remaining silently-off `DEFAULT_ON` flags in `vendor/` (after `PLIRON_X64_TWOADDR_ACCUM` fixed in `cafa75f1`, `-4.19M Ir` on `image`):
  1. `PLIRON_CARRYCMP` (`vendor/cranelift-codegen/src/isa/aarch64/lower/isle.rs:2601`, `== Ok("1")`) — flipped in `88d34556` (`protobuf -63.6k` on AArch64) in `pliron-cfg` only; `0/28` kernels changed on `tourn` `N=64`. Left on `vendor_default_on.rs` known-pending list until AArch64 `protobuf`/`popular-10` verification.
  2. `PLIRON_STEPSINK` (`vendor/cranelift-codegen/src/context.rs:1363`, `== Ok("1")`) — compile-path twin of `pliron-clif-opt::rebase::stepsink` (which *is* active via `pliron-cfg` `Gate::OptIn`). Measured **0/28 changed** on `tourn` `N=64`, **0/9 changed** on x86-64 `gemm_cpu`, **0 Ir delta** on x86-64 `image` (`386,729,185 == 386,729,185`), and flat on `popular-10` x86-64 (`-18 B` on 9 crates, `+78 B` on `arrow`). Left on `vendor_default_on.rs` known-pending list.
- **1 stale comment fixed** (`1e9e26e4`): `PLIRON_REMATGOT` (`vendor/cranelift-codegen/src/isa/aarch64/inst/mod.rs:115-119`) was intentionally flipped to `== Ok("1")` in `8d1d4a80`.
- **1 intentional mode check**: `PLIRON_INLINE_SLOTFLOW == "2"` (`pliron-ir-opt/src/inline_cost.rs:1116`), default is `"1"`.
- **12 harmless redundant `Gate::Env`** entries in `DEFAULT_ON` (`pipeline.rs`: `BUNROLL`, `WIDE128`, `CTZCLZ_LOOP`, `SWITCHADAPT`, `POPCNT_LOOP`, `POPCNT_SWAR`, `LOOPDEL`, `COLDSTORE_EARLY`, `SEXTLOAD`, `LOADSINK_RET`, `STOREMERGE`, `SHARE_UEXT`).
- **Permanent regression lint** (`2235a414`): `pliron-cfg/tests/vendor_default_on.rs` enforces that no `DEFAULT_ON` entry is read via `== Ok("1")` in `vendor/` (plus `#![cfg(target_arch = "aarch64")]` in `pliron-clif-opt/tests/a64_div_nonzero.rs` so x86-64 `gate.py` runs cleanly).
- **Corpus firing audit** (`clif-check bench` on `std` `5,427` fns and `smoke` `3,833` fns): every `ZERO_FIRE` default-on step (61 on `std`) is accounted for by target guards (AArch64/wasm-only), `const_tables` requirement, opt-in legacy probe (`mutxfold`/`mutxfoldld`), or idiom-rare patterns (`ivstep_derived`, etc. — e.g. `ivstep_derived` fires on `image` `-7.13M`).

---

## 2. `image` (`PLIRON_MINTRIP_STEP`) & `tokio` (`PLIRON_LICM_KEEP_COLD_VZERO`) Experiments

### `image` — `png::filter::filter_internal` (`PLIRON_MINTRIP_STEP=1`, opt-in)
- Unscoped late `s_mintrip` (`0d789c20`, `ms3`) fired on 36 functions (`+15,009 B`), winning **`-3,109,358 Ir`** on `png::filter::filter_internal` (`79.19M -> 76.08M` per 7 iters) but regressing `<fdeflate::decompress::Decompressor>::read_compressed` by **`+5,752,796 Ir`** (`+3,289 B`, `+42 cmova / +40 cmovb / +36 shr`), `cast_pixels_by_layout::<u8, u8>` (`+1,706,292 Ir`), and `write_data` (`+537,019 Ir`), net **`+4,938,136 Ir`**.
- Scoped `run_step_vec` (`1e9e26e4`, `ms4`) — requiring a vector-typed op in the loop region and at least one exit with `|d| > 1`, leaving early `mintrip::run` untouched:
  - Only **4** functions changed (`+3,711 B`), eliminating 100% of the `fdeflate`/`cast_pixels`/`write_data` regressions (`0` delta).
  - **`png::filter::filter_internal`**: `11,312,744 -> 10,870,959` Ir/iter (**`-441,785 Ir/iter`**, **`-3.91%`**, `~-3.09M Ir` per 7 iters; exact checksum `15946090539388248694`).
  - Bidirectional test `pliron-clif-opt/tests/mintrip_step.rs` verifies `run_step_vec` rewrites vectorized `|d|=32` (`=1` with `diffcheck::check`, `=0` skips) and skips scalar `|d|=32` in both `run_step_vec` and early `run`. Stays opt-in pending `popular-10` sweep.

### `tokio` — `list::Rx::pop` (`PLIRON_LICM_KEEP_COLD_VZERO=1`, opt-in `6fe6cc3e`)
- `1,869,339,252 -> 1,869,339,247 Ir` (`-5 Ir`, `+0 B`): `Rx::pop`'s `v529 = vconst.i64x2 const0` is absent in initial CLIF and created post-`licm` (by `storemerge`/late hoisting onto `block109`). Stays opt-in.

---

## 3. `tourn` `N=64` Deterministic Sweep (macOS AArch64, `enclosure-champion.mpk`)

Isolated APFS clone (`/tmp/hd-tourn-bench`, `~/code/tourn` untouched), `[throughput] disable_probes = true`, `CUBECL_THROUGHPUT_CACHE=off`. All **7/7 stages** matched LLVM with **`max|d| = 0.00e+00`** across all 10 variants.

### Zero-Noise 28-Kernel Disassembly Census (`CUBECL_PLIRON_DUMP_OBJ`)

| Kernel | `base` (`insns/fmla/fmadd/sp/umov/ldp_q`) | `all4` (`zext+lvfma+insfma+lspost v1`) | `new_def` (`zext+insfma` default-on) | `new_lsp` (`+ e963839a` `vec_loads>=8`) |
|---|---|---|---|---|
| `direct_conv2d_..._nin_16_nout_16` (`conv96`, `8x`) | `1385 / 64 / 0 / 305 / 0 / 58` | `1374 / 64 / 0 / 261 / 0 / 42` | `1385 / 64 / 0 / 305 / 0 / 58` | **`1358 / 64 / 0 / 252 / 0 / 48`** (`-53 sp`) |
| `direct_conv2d_..._nin_1_nout_16` (`conv27`) | `297 / 0 / 16 / 47 / 0 / 2` | `298 / 4 / 0 / 69 / 0 / 2` *(v1 hurt!)* | **`271 / 4 / 0 / 46 / 0 / 2`** | **`271 / 4 / 0 / 46 / 0 / 2`** (`0` perturb) |
| `direct_conv2d_..._nin_1_nout_1` (`pconv`/`vconv`) | `190 / 0 / 1 / 38 / 0 / 0` | `268 / 0 / 17 / 38 / 0 / 2` (`lvfma`) | — | — |
| `elemwise_fuse_39fd86e1` (`relu`, LLVM `76`) | `269 / 0 / 0 / 48 / 24 / 2` | `78 / 0 / 0 / 7 / 0 / 2` | **`77 / 0 / 0 / 7 / 0 / 2`** (`-768 B`) | **`78 / 0 / 0 / 7 / 0 / 2`** |
| `elemwise_fuse_a3c47959` (`add+relu`, LLVM `128`) | `308 / 0 / 0 / 54 / 24 / 4` | `125 / 0 / 0 / 11 / 0 / 4` | **`125 / 0 / 0 / 11 / 0 / 4`** (`-728 B`) | **`125 / 0 / 0 / 11 / 0 / 4`** |
| `plane_composition_..._vo_1` (head `Linear`) | `308 / 0 / 64 / 27 / 0 / 15` | `288 / 0 / 64 / 16 / 0 / 14` | `308 / 0 / 64 / 27 / 0 / 15` | **`287 / 0 / 64 / 16 / 0 / 16`** (`-11 sp`) |

*(Object-size deltas in isolation: `zext` `2/28` kernels `-1,496 B`; `insfma` `1/28` `-104 B`; `lvfma` `1/28` `+280 B`; `carry` `0/28` `+0 B`; `stepsink` `0/28` `+0 B`.)*

### 3-Round Interleaved Best-of-3 Min Runtime (`enclosure-champion.mpk`, `N=64`, ms & ratio vs LLVM)

| Stage | LLVM | `base` | `insfma` | `lspost` (v1) | `new_def` (`zext+insfma`) | `new_lsp` (`+ e963839a`) |
|---|---:|---:|---:|---:|---:|---:|
| `full` | `318.11` / `366.25` | `377.41` (`1.19x`) | `362.20` (`1.14x`) | `339.76` (`1.07x`) | `400.91` (`1.09x`) | **`345.73` (`0.94x`)** |
| `trunk` | `295.95` / `319.47` | `307.22` (`1.04x`) | `307.89` (`1.04x`) | `312.40` (`1.06x`) | `334.45` (`1.05x`) | `400.32` (`1.25x`) |
| `conv96` | `19.67` / `21.20` | `20.97` (`1.07x`) | `23.58` (`1.20x`) | `22.37` (`1.14x`) | `29.68` (`1.40x`) | `26.45` (`1.25x`) |
| `conv27` | `13.49` / `12.95` | `30.85` (`2.29x`) | **`14.62` (`1.08x`)** | `33.09` (`2.45x`) | `17.08` (`1.32x`) | **`15.16` (`1.17x`)** |
| `pconv` | `10.22` / `11.90` | `13.64` (`1.33x`) | `15.79` (`1.55x`) | `13.06` (`1.28x`) | `16.62` (`1.40x`) | `13.85` (`1.16x`) |

*(Left LLVM column is from the initial 10-variant 3-round run; right LLVM column is from the post-flip `llvm`/`new_def`/`new_lsp` 3-round run under higher host load.)*

---

## 4. `cubek` `gemm_cpu` Linux x86-64 AVX2 Sweep (`big-vps`, `CUBEK_BENCH_SAMPLES=1`, `disable_probes=true`)

| Variant | Kernels changed (of 9) | Total `.o` delta | `matmul_entry_lhs_f32` (`insns/vfmadd/ymm/rsp`) | `Simple Unit f32` `Rect 512³` | `Simple Unit f32` `1536³` | `Simple Unit f32` `1024³` |
|---|---:|---:|---|---:|---:|---:|
| `base` | — | — | `77,392 B` (`16,383 / 32 / 2913 / 4645`) | `5.5 ms` | `143.4 ms` | `85.6 ms` |
| `insload` | `1/9` | `-11,744 B` | `65,648 B` (`14,206 / 32 / 2209 / 4184`) | `5.4 ms` (`0.99x`) | `142.5 ms` (`0.99x`) | `84.8 ms` (`0.99x`) |
| `slp_w256` | `3/9` | `-10,472 B` | `73,288 B` (`15,495 / 16 / 3081 / 4219`) | **`4.1 ms` (`0.75x`)** | `111.8 ms` (`0.78x`) | `64.7 ms` (`0.76x`) |
| `ins_slp` | `3/9` | **`-22,376 B`** | **`61,384 B` (`13,285 / 16 / 2377 / 3768`)** | `7.6 ms` *(1-sample outlier)* | **`103.7 ms` (`0.72x`)** | **`61.9 ms` (`0.72x`)** |
| `stepsink` | `0/9` | `+0 B` | unchanged | `5.5 ms` | `146.9 ms` | `86.4 ms` |

`slp_w256` also shrinks `matmul_entry_lhs_bf16` (`46,480 -> 43,040 B`, `9,424 -> 8,663` insns, `3,490 -> 3,095` spills, `0 -> 137` `%ymm`) and `matmul_entry_lhs_f16` (`82,368 -> 79,440 B`, `18,556 -> 18,059` insns, `5,669 -> 5,287` spills, `0 -> 2,406` `%ymm`). `ins_slp` leaves `image`, `rayon`, and `ripgrep` with **0 changed functions** and exact checksums (`+0 B`).

---

## 5. Flip Decisions

| Flag | Commit | Decision | Evidence |
|---|---|---|---|
| `PLIRON_VSELECT_ZEXT_PEEL` | `3f0ef635` | **Default-on** (`=0` off) | `relu` `269->77i` (`-768 B`), `add+relu` `308->125i` (`-728 B`, beats LLVM `128i`), `max|d|=0.00e+00`, bidirectional test PASS |
| `PLIRON_INSFMA` | `9483733b` | **Default-on** (`=0` off) | `conv27` `297->271i`, `0->4 fmla.4s`, `47->46sp`, `30.85->14.62 ms` (`2.29x->1.08x`), `max|d|=0.00e+00`, `1/28` kernels changed |
| `PLIRON_SLP_W256` | `37d68bf2` | **Default-on** (`=0` off) | `gemm_cpu` `f32`/`f16`/`bf16` `-10.5 KB`, `Simple Unit f32` `0.75-0.78x`, `0` changed on `image`/`rayon`/`ripgrep` |
| `PLIRON_INSLOAD` | `7b9b40a2` | **Default-on** (`=0` off) | `matmul_entry_lhs_f32` `-11.7 KB` (`-2,177i`, `-461sp`); combined `ins_slp` `-22.4 KB`, `0.72x` on `1024³`/`1536³`, `0` changed on `image`/`rayon`/`ripgrep` |
| `PLIRON_A64_LOADSINK_POST` | `e963839a` | Refined, opt-in | `epoch_vec_loads >= 8` + deterministic disjoint `ldp` pairing: `conv96` `-53sp` (`305->252`), `plane_composition` `-11sp` (`27->16`), `conv27` untouched (`271/46sp`); `full` best-of-3 min `0.94x` LLVM; kept opt-in pending AArch64 `popular-10`/corpus check |
| `PLIRON_LOOPVEC_FMA` | — | Opt-in | Vectorizes `pconv` (`1->17` scalar ordered `fmadd`, `+280 B`), mixed min (`13.64->13.62 ms` r2 vs `16.74->12.80 ms` r1) |
| `PLIRON_MINTRIP_STEP` | `1e9e26e4` | Scoped, opt-in | `png::filter_internal` `-441,785 Ir/iter` (`-3.91%`), `0` `fdeflate` regression; kept opt-in pending `popular-10` check |
| `PLIRON_LICM_KEEP_COLD_VZERO` | `6fe6cc3e` | Opt-in | `tokio` `-5 Ir` (post-`licm` placement of `v529`) |
