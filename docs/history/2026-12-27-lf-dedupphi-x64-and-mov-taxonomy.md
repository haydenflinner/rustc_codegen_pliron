# `PLIRON_LF_DEDUPPHI` Native x86-64 Qualification & `PikeVM::search_imp` `+318` `mov` Taxonomy (`2026-12-27`)

Follow-up to [`2026-12-27-wasm-xcgu-duptee-lf-dedupphi.md`](2026-12-27-wasm-xcgu-duptee-lf-dedupphi.md) (`34e7b4e8`, `cb3ccde5`).

## 1. `PLIRON_LF_DEDUPPHI`: Native x86-64 Exact-Count & Compile-Time Sweep (Flipped Default-On)

Measured on `big-vps` (`e1175c20` + `PLIRON_LF_DEDUPPHI` patch, `nix develop`, `nice -n 10`, `-j 4`, `line-tables-only`, fresh `PLIRON_CACHE_DIR` per side, `valgrind --tool=callgrind` `2x - 1x` Ir, `os.wait4` total cargo+rustc CPU seconds). Every crate's `ddp` `1x` checksum matched `def` identically (the `MISMATCH` label printed by the scratch script compared `chk1` against `chk2`, which depend on `ITERS`).

| Crate | `def` Ir | `ddp` Ir | **ΔIr (%)** | `def` / `ddp` CPU (s) | ΔCPU | `.text` (B) | Δ`.text` | `1x` chk (`def == ddp`) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `httparse` | `1,263,600,119` | `1,263,600,119` | `0` (`+0.0000%`) | `1.2` / `1.2` | `+0.0s` | `347,720` | `0` | Exact |
| `sha2` | `9,059,073,608` | `9,059,073,608` | `0` (`+0.0000%`) | `8.2` / `8.3` | `+0.0s` | `379,304` | `0` | Exact |
| `blake3` | `481,674,573` | `481,674,573` | `0` (`+0.0000%`) | `8.5` / `8.5` | `+0.0s` | `410,136` | `0` | Exact |
| `rayon` (`1T`) | `522,511,332` | `522,511,332` | `0` (`+0.0000%`) | `10.8` / `10.9` | `+0.1s` | `498,121` | `0` | Exact |
| **`zstd`** | `1,314,595,405` | `1,314,522,121` | **`-73,284` (`-0.0056%`)** | `7.8` / `8.5` | `+0.6s` | `531,893` | `+144` | Exact |
| `csv` | `1,989,530,086` | `1,989,530,086` | `0` (`+0.0000%`) | `19.7` / `19.6` | **`-0.1s`** | `444,708` | `+16` | Exact |
| `tokio` | `2,146,123,827` | `2,146,123,828` | `+1` (`+0.0000%`) | `12.2` / `12.2` | `+0.0s` | `539,515` | `0` | Exact |
| **`image`** | `3,163,427,917` | `3,163,312,213` | **`-115,704` (`-0.0037%`)** | `121.4` / `122.3` | `+1.0s` | `869,657` | **`-128`** | Exact |
| **`ripgrep`** | `2,437,605,246` | `2,437,379,526` | **`-225,720` (`-0.0093%`)** | `93.8` / `93.3` | **`-0.5s`** | `2,605,064` | **`-196`** | Exact |

*(Not run: `arrow`, ~11 min/side on `big-vps`.)*

**Verdict:** Yes — `loadfwd2`'s duplicate carried params **were** silently costing native x86-64 too (`-414,707` total exact Ir across `ripgrep`/`image`/`zstd`, zero regressions across all 9 crates, `-196 B` on `ripgrep` and `-128 B` on `image`, compile-time neutral: `ripgrep -0.5s CPU`, `csv -0.1s CPU`, max `+1.0s / +0.8%` on `image`). **Flipped `PLIRON_LF_DEDUPPHI` into `DEFAULT_ON`** (`PLIRON_LF_DEDUPPHI=0` off switch). *(Committed locally on `haydenflinner/helium-rg`, not pushed to `main`: `gate.py --jobs 4` passed **202/203 jobs** in `914.3s`, with the sole failure being a pre-existing regression on `origin/main` from `f31c5631` — `slp::tests::packs_blockparam_i32x4_gathers_across_load_and_const_preds`, which fails identically under `PLIRON_LF_DEDUPPHI=0` because `slp.rs:4105` `has_store_pair`'s `!ty.is_vector()` early-exit skips functions with only vector stores.)*

## 2. Exact Taxonomy of the Remaining `+318` `mov` Gap in `ripgrep::PikeVM::search_imp` (`726` vs `408`)

Measured on warm V8 TurboFan ARM64 (`k_setup()` + `k_run(2) x 4`, Liftoff feedback) and its exact `wasm2wat` input (`PLIRON_LF_DEDUPPHI=1`, `PLIRON_WASM_DUPTEE=0`).

### A. Warm V8 TurboFan ARM64 `mov` Breakdown
| Category | `LLVM` (`408` / `5,466` insns) | `PLIRON+LF_DEDUPPHI` (`726` / `6,074` insns) | **Δ (`+318`)** | Share of `+318` |
|---|---:|---:|---:|---:|
| **`edge_b` (parallel moves before `b`: `run1`/`2`/`3`/`4+`)** | `62` (`20/10/17/15`) | **`216`** (`52/76/25/63`) | **`+154`** | **`48.4%`** |
| **`before_spill_reload` (`ldr [sp/fp]`)** | `87` | **`181`** | **`+94`** | **`29.6%`** |
| **`before_spill_store` (`str [sp/fp]`)** | `15` | **`53`** | **`+38`** | **`11.9%`** |
| `before_mem_load` | `32` | `55` | `+23` | `7.2%` |
| **`x16_cycle_scratch` (V8 cycle breaker)** | `14` | **`36`** | **`+22`** | `6.9%` |
| `before_const_mat` (`movz`/`movk`) | `34` | `50` | `+16` | `5.0%` |
| `mid_block_multi_mov` | `13` | `26` | `+13` | `4.1%` |
| `before_mem_store` | `17` | `24` | `+7` | `2.2%` |
| `edge_cond_branch` | `1` | `4` | `+3` | `0.9%` |
| `single_mid_block_mov` | `38` | `39` | `+1` | `0.3%` |
| `call_arg_setup` (`x0..x7` before `bl`) | `95` | `42` | **`-53`** | `-16.7%` |

*(Spills: `sp_ld 1,253 -> 1,592` (`+339`), `sp_st 436 -> 686` (`+250`), `bl 209 -> 127` (`-82`).)*

### B. Exact `edge_b` Target Decomposition (Hot vs Cold!)
Splitting every `mov` in an `edge_b` run by the branch target's kind (backward `b #-` vs jumping into a block with `bl` within 10 insns vs forward join):

| `edge_b` Target Kind | `LLVM` | `PLIRON+LF_DEDUPPHI` | **Δ** |
|---|---:|---:|---:|
| **`edge_b_loop_backedge`** (hot loop permutation!) | **`0`** | **`89`** | **`+89`** |
| **`edge_b_to_cold_call`** (`panicstub` shared block `@9`!) | **`1`** | **`75`** | **`+74`** |
| `edge_b_forward_join` | `66` | `67` | `+1` |

*(Note: minor boundary overlap of `~15` between the `edge_b` run classifier and `x16_cycle_scratch` / `call_arg_setup` counts.)*

### C. Wasm Input Comparison (`wasm2wat` of `PikeVM::search_imp`)
| Metric | `LLVM` | `PLIRON+LF_DEDUPPHI` | Δ |
|---|---:|---:|---:|
| `lines` | `4,625` | `5,747` | `+1,122` |
| **`locals`** | **`32`** | **`76`** | **`+44` (2.38×)** |
| **`local.set`** | **`174`** | **`640`** | **`+466` (3.68×)** |
| `local.get` | `1,292` | `1,550` | `+258` |
| `local.tee` | `179` | `252` | `+73` |
| **`multi-set` runs / total sets** | **`0` / `0`** | **`73` / `177`** (`98` panic, `79` hot) | **`+73` / `+177`** |
| `dup-src` runs | `0` | **`1`** *(was `88`!)* | `+1` |
| **`single_g2s`** (`local.get X; local.set Y`) | **`6`** | **`63`** | **`+57`** |
| **`load_set`** (`i32.load -> local.set`) | **`90`** | **`205`** (`44× offset=84`, `17× offset=36`) | **`+115`** |
| **`global.get`** | **`1`** | **`75`** (`39` `local.set`, `31` `local.tee`, `5` `call`) | **`+74`** |
| `br` (unconditional) | `126` | `236` | `+110` |
| `block` | `252` | `342` | `+90` |
| `call` | `101` | `53` | `-48` |
| `br_table` | `18` | `10` | `-8` |
| `select` | `3` | `11` | `+8` |

## 3. Core Answer & Ranked Next Levers (Not Yet Implemented)

**Why LLVM avoids the remaining `+318` `mov`s:** It is **not** V8 TurboFan failing to coalesce, and **not** `waffle` emission — the copies **do not exist in LLVM's wasm input**:
1. **Hot-loop backedge permutations (`edge_b_loop_backedge`: `89` vs `0`, plus `+22` `x16_cycle_scratch`):** LLVM emits structured loops with in-place updates (`multi-set = 0`, `single_g2s = 6`, `load_set = 90`), whereas our hot loop backedges permute 4–6 live values (`str w22, [x15, #8]; ldr w6, [x15, #36]` followed by 4–6 `mov`s and `x16` swap cycles).
2. **`panicstub` cold-block merging (`edge_b_to_cold_call`: `75` vs `1`, offset by `call_arg_setup`: `-53`):** Sharing cold panic block `@9` eliminates `-82` `bl`s, but converts in-place panic calls into `98 / 177` `multi-set` panic-edge transfers and `75` `global.get`s (`39` `local.set` + `31` `local.tee`) carrying 3 panic-arg locals.
3. **Register pressure from `76` vs `32` wasm locals (`before_spill_reload/store`: `+132` `mov`s, `sp_ld +339`, `sp_st +250`):** `load_set = 205 vs 90` (`44× offset=84`, `17× offset=36`, `25× offset=4`, `13× offset=8`) and the `75` `global.get`s keep 44 more locals live across the function, forcing TurboFan spills and spill-boundary moves.

**Ranked next levers (awaiting go-ahead):**
1. **Upstream hot-loop carried-value & reload reduction (`load_set` `44× offset=84` / `17× offset=36` + `edge_b_loop_backedge` `89` vs `0`)** — the only pure hot-runtime lever left on `PikeVM::search_imp` (`+89` backedge `mov`s, `+22` `x16` cycles, and most of `+132` spill-boundary `mov`s).
2. **Evaluate `panicstub` on wasm32** (opt-off comparison on `ripgrep`): trades `-82` cold `bl`s for `+74` `edge_b_to_cold_call` `mov`s, `98` `multi-set` panic transfers, and `70` `global.get` local writes. Likely a wasm code-size win or near-wash, and worth verifying if keeping panic args un-merged reduces live locals (`76 -> ~60`).
