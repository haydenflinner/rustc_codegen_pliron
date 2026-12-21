# 2026-12-21 — `PLIRON_INLINE_SIMP=1,PARTS=2` Placement Check & `CMP` Attribution

Follow-up to [`2026-12-21-memcpyopt-sroa-appbench-ext.md`](2026-12-21-memcpyopt-sroa-appbench-ext.md).

Measured on macOS ARM64 (`7ac19ecb` release dylib, and after fixing the `7ac19ecb` `NO_PINCOPY_GAP` regression below). Docker/OrbStack was stopped during this session, so `harness/placement.py heldout` ran with `--no-exact --copies 4 --rounds 5` (macOS `PLIRON_PLACE_PHASE` + random ld64 `-order_file` seeds, retired instructions and cycles with phase-paired CIs). Compiler cost was measured with load-proof `/usr/bin/time -l` retired instructions (host load averaged 7–26 during the session) and `llvm-size -A` `__text` bytes.

## 1. Verdict Summary

1. **Bug caught and fixed in `7ac19ecb`**: `PLIRON_SROA_NO_PINCOPY_GAP` was silently **disabled in all default builds** because `7ac19ecb` added `&& !crate::env_is("PLIRON_SROA_SRETNOSYNC", "1")` while `PLIRON_SROA_SRETNOSYNC` is in `DEFAULT_ON` (`pliron-cfg/src/lib.rs:1661`). Confirmed on `appbench-ext` `fft_f64` under `SIMP=1,PARTS=2`: `1.126x` default vs `1.064x` with `SRETNOSYNC=0`. Fixed in `pliron-ir-opt/src/sroa.rs` by exempting only whole-alloca `sret` pins (`a.off == 0 && n >= alloca_size && sret_arg(...)`) under `PLIRON_SROA_SRETNOSYNC=1`. Verified `test.sh --only=sretnosync` passes and `fft_f64` returns to `1.060x`.
2. **Step (1) — `PLIRON_INLINE_SIMP=1 PLIRON_SIMP_PARTS=2` held-out win is placement noise (and net worse on instructions)**:
   - All 4 winners' cycle deltas dissolved to placement noise across 4 phases.
   - On deterministic retired instructions: `pulldown-cmark +1.251%` (**REAL loss**), `regex +1.446%` (**REAL loss**), `rust-html-rewriter -0.587%` (placement/`RandomState`), `rust-protobuf -0.507%` (**REAL win**).
   - Earlier `ab.py` `0.971x wall` came from `PLIRON_SROA_NO_PINCOPY_GAP` (already default-on), placement luck (`regex` copy-0 `-7.34%` vs `+0.76%` median pre-fix), and `RandomState`.
3. **Step (2) — `CMP` cost attribution & cheaper alternative (`PLIRON_SROA_PRE_MC`)**:
   - ~90–100% of `simp1_p2`'s `+5.6..+6.5%` compiler retired-instruction cost is running `sroa::run_fn` repeatedly inside `inline-always`/`inline`/`inline2` (not changed inline verdicts): `simp2_p2` (simplify *after* scoring, identical inline verdicts) costs nearly the same (`+5.8/+5.3/+5.7%`) and produces **identical** `appbench-ext` results (`lz4 1.118`, `petgraph 1.105`, `bigint 0.987`, `chacha 1.012`).
   - `simp3_p2` (loop-free callers only) loses 100% of the `appbench-ext` win (`lz4 1.153`, `petgraph 1.128`, `bigint 1.062`).
   - Running `sroa::run` **once** before `memcpyopt` (default-off **`PLIRON_SROA_PRE_MC=1`**, or **`=2`** skipping the regular `cgupool.rs` `sroa::run` as the dirty-bit upper bound) strictly dominates `simp1_p2` on `heldout`, compiler cost, and `.text` bytes — while keeping `lz4 1.116x` and part of `petgraph` (`1.120x`).
   - **Recommendation**: do **not** flip `PLIRON_INLINE_SIMP=1 PLIRON_SIMP_PARTS=2`. Evaluate `PLIRON_SROA_PRE_MC=1`/`=2` (full 8/8 `heldout` placement + `ctime-v3` + dual-platform) as the clean follow-up.

## 2. Step (1): `harness/placement.py heldout` (`--no-exact --copies 4 --rounds 5`)

### With `NO_PINCOPY_GAP` restored (fixed `sroa.rs`, 4 winners)

| Program | Cycles median Δ (verdict) | Instructions median Δ (paired, verdict) |
|---|---|---|
| `pulldown-cmark` | `-1.11%` (paired `-0.53%`, placement) | **`+1.251%`** (`+1.289% [+1.172..+1.483]`, **REAL loss**) |
| `regex` | `-2.91%` (copy-0 `+0.22%`, paired `-2.43%`, placement) | **`+1.446%`** (`+1.446% [+1.218..+1.465]`, **REAL loss**) |
| `rust-html-rewriter` | `-0.12%` (paired `-0.23%`, placement/`RandomState`) | `-0.587%` (`-0.607% [-0.766..-0.185]`, placement/`RandomState`) |
| `rust-protobuf` | `-1.70%` (copy-0 `-6.03%`, paired `-1.95%`, placement) | **`-0.507%`** (`-0.512% [-0.572..-0.442]`, **REAL win**) |

### Earlier 8/8 run on `7ac19ecb` (before noticing `NO_PINCOPY_GAP` was disabled)

| Program | Cycles median Δ (verdict) | Instructions median Δ (verdict) |
|---|---|---|
| `pulldown-cmark` | `-0.10%` (placement) | **`+1.470%`** (**REAL loss**) |
| `regex` | `+0.76%` (copy-0 `-7.34%`, placement) | **`+1.296%`** (**REAL loss**) |
| `rust-html-rewriter` | `-0.96%` (placement) | `-0.989%` (placement/`RandomState`) |
| `rust-protobuf` | `-0.10%` (placement) | `-0.007%` (placement) |
| `rust-json` | **`+4.21%`** (**REAL loss**) | `-0.130%` (placement) |
| `rust-compression` | `-2.27%` (placement) | `-0.145%` (placement) |
| `blake3-scalar` | **`+2.99%`** (**REAL loss**) | `+0.107%` (placement) |
| `blind-sig` | `+0.22%` (placement) | `-0.144%` (placement) |

## 3. Step (2): `CMP` Attribution & `PLIRON_SROA_PRE_MC`

### `PLIRON_TRACE_FILE` IR-opt pass breakdown (`simp1_p2` vs `base`)

In `inline.rs:4320`, `simplify_fn` (`sroa::run_fn`) is charged to `in.scan` (`t0` is not paused around it). Early `sroa` makes `memcpyopt` **60–71% faster** in all three crates, and shrinks `sroa`/`sroa-fwd` in `num-bigint` and `regex-automata`, but balloons `inline`/`inline2` in all three and grows `sroa` (`+15%`), `sroa2` (`+83%`), and `instcombine` (`+90%`) in `syn`:

| Pass (ms sum across CGUs) | `num-bigint` | `regex-automata` | `syn` |
|---|---:|---:|---:|
| `inline-always` + `inline` + `inline2` | `+53.8` | `-29.9` | **`+761.2`** |
| `in.scan` (includes `simplify_fn`) | `+43.9` | `+263.6` | **`+763.2`** |
| `sroa` + `sroa-fwd` + `sroa2` | `-146.7` | `-159.1` | `+66.8` |
| `memcpyopt` | `-36.7` | `-317.4` | `-196.5` |

### `simp1_p2` vs `simp2_p2` (same inline verdicts) vs `simp3_p2` (loop-free only)

Measured on `7ac19ecb` before fixing `NO_PINCOPY_GAP` (compiler retired insns via `/usr/bin/time -l`, `appbench-ext` 3r medians vs LLVM):

| Variant | `num-bigint` ins | `regex-automata` ins | `syn` ins | `lz4` | `petgraph` | `bigint` | `chacha` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `base` | `47.28B` | `176.54B` | `167.51B` | `1.155` | `1.131` | `1.059` | `1.012` |
| `simp1_p2` | **`+6.4%`** | **`+6.5%`** | **`+5.6%`** | `1.118` | `1.103` | `0.987` | `1.012` |
| `simp2_p2` | **`+5.8%`** | **`+5.3%`** | **`+5.7%`** | `1.118` | `1.105` | `0.987` | `1.012` |
| `simp3_p2` | `+2.1%` | `+3.0%` | `+4.0%` | `1.153` | `1.128` | `1.062` | `1.012` |

### Single-pass early `sroa` (`NO_PINCOPY_GAP` fixed)

- `pre_mc1`: `sroa::run` once right before `memcpyopt` + regular `sroa::run` at `cgupool.rs:2134`.
- `pre_mc2`: `sroa::run` once right before `memcpyopt`, skipping regular `sroa::run` (cost floor for dirty-bit incremental `sroa`).
- `pre_sp3` / `pre_sp4`: same, placed before `spec` instead of before `memcpyopt` (probe only, not kept in code).

`appbench-ext` (exact retired insns vs LLVM):

| Variant | `lz4_roundtrip` | `fft_f64` | `petgraph_alloc` | `bigint_modpow` | `chacha_arx` | Geomean |
|---|---:|---:|---:|---:|---:|---:|
| `base` | `1.153` | `1.060` | `1.130` | `1.062` | `1.012` | `1.082` |
| `simp1_p2` | `1.116` | `1.059` | `1.107` | `0.984` | `1.012` | `1.054` |
| `pre_mc1` | **`1.116`** | `1.060` | `1.120` | `1.062` | **`1.002`** | `1.071` |
| `pre_mc2` | **`1.116`** | `1.060` | `1.124` | `1.059` | `1.012` | `1.073` |
| `pre_sp3` | `1.115` | `1.060` | `1.117` | `1.063` | `1.002` | `1.070` |
| `pre_sp4` | `1.619` | `1.060` | `1.150` | **`0.986`** | `1.012` | `1.145` |

Note: `bigint_modpow 0.986x` appears in `pre_sp4` (skipping the second `sroa::run` after `spec`/`sret2reg`/`instcombine`) and `simp1_p2`, but **not** in `pre_sp3` (which re-runs `sroa::run`), indicating `montgomery`'s `13 -> 11` insns/iter loop win depends on a second `sroa` not re-splitting after `spec`/`sret2reg`/`instcombine`.

Compiler retired instructions & `__text` bytes (vs `base`):

| Variant | `num-bigint` | `regex-automata` | `syn` |
|---|---|---|---|
| `simp1_p2` | `+6.37%` / `+7,380 B` | `+6.34%` / `-1,020 B` | `+6.34%` / `+5,088 B` |
| **`pre_mc1`** | **`-0.24%`** / `+92 B` | **`+4.02%`** / **`-4,384 B`** | **`+2.56%`** / **`-432 B`** |
| **`pre_mc2`** | **`-1.75%`** / `+360 B` | **`+2.40%`** / **`-3,568 B`** | **`+1.75%`** / **`-1,232 B`** |

`harness/placement.py heldout` (`--no-exact --copies 4 --rounds 5`, retired instructions median Δ / paired):

| Program | `simp1_p2` | **`pre_mc1`** | **`pre_mc2`** |
|---|---|---|---|
| `pulldown-cmark` | `+1.251%` (REAL loss) | **`-0.735%`** (`-0.785%`, **REAL win**) | **`-0.716%`** (`-0.726%`, **REAL win**) |
| `regex` | `+1.446%` (REAL loss) | `+0.145%` (`+0.163%`, placement) | `+0.149%` (`+0.149%`, placement) |
| `rust-protobuf` | `-0.507%` (REAL win) | **`-0.408%`** (`-0.343%`, **REAL win**) | **`-0.290%`** (`-0.281%`, **REAL win**) |

All cycle deltas for `pre_mc1`/`pre_mc2` were placement noise under host load `14.6–22.1`.

## 4. Full `PLIRON_SROA_PRE_MC` Spread & Hold Decision (`404ac717`, `task_b9624c8273d5`)

**Decision: hold both `PLIRON_SROA_PRE_MC=1` and `=2` default-off.** Neither holds across the full spread — `pre_mc1` severely regresses `varint_postcard` (`+34.5%`) and `tokenize` (`+10.1%`), and both regress `rust-json` (`+1.19%` / `+1.08%` ins, `+3.77%` cyc on `=2`) and `varint_postcard` (`+2.86%` ins / `+3.02%` cyc on `=2`).

| Metric | `base` | `pre_mc1` (`=1`) | `pre_mc2` (`=2`) |
|---|---:|---:|---:|
| `appbench-ext` 5/5 ins (5r, 5/5 match LLVM) | `1.082x` | **`1.071x`** (`lz4 1.119`, `fft 1.060`, `petg 1.117`, `bigi 1.062`, `chac 1.002`) | **`1.073x`** (`lz4 1.118`, `fft 1.061`, `petg 1.118`, `bigi 1.060`, `chac 1.012`) |
| `appbench-ext` 5/5 wall / cyc (load-noisy) | `1.125 / 1.058` | `1.034 / 1.037` | `1.014 / 1.020` |
| `heldout` 8/8 ins avg (4 copies, 5r) | `0.000%` | `+0.057%` | `+0.083%` |
| `heldout` REAL wins / losses | — | wins: `pulldown -0.892%`, `protobuf -0.184%`; loss: **`rust-json +1.188%`** | win: `pulldown -0.566%`; loss: **`rust-json +1.081%` ins, `+3.77%` cyc** |
| `kernels` 19/19 notable (`--copies 2`) | — | **`varint_postcard +34.483%` (+2.60% cyc)**, **`tokenize +10.076%`** | **`varint_postcard +2.859%` (+3.02% cyc)**, `tokenize -5.085%`, `strwork -0.335%` |
| `ctime-v3` compiler insns (14 crates, load-proof) | `0.000%` | `+0.95%` (`regex-automata +4.90%`, `regex-syntax +4.74%`, `syn +2.91%`, `miniz -2.39%`) | **`-0.39%`** (`miniz -5.22%`, `gimli -2.16%`, `kernels -1.73%`, `num-bigint -1.55%`, `regex-syntax +3.45%`, `regex-automata +3.05%`) |
| `ctime-v3` wall `CMP` (load 18.2, noisy) | `1.070x` | `1.044x` | `1.041x` |
| `ctime-v3` `MEM` | `1.127x` | `1.126x` | **`1.115x`** |
| `ctime-v3` total bytes / `SIZ` | `4,238,851 B` / `1.1352x` | `-3,156 B` / `1.1352x` | **`-3,763 B`** / `1.1351x` |
| `STK` (`frames.py` `regex-syntax`, 348 fns) | `46,560 B` (`0.966x`) | `46,320 B` (`0.961x`, `-240 B`) | **`46,288 B`** (`0.960x`, `-272 B`) |

Complete `heldout` 8/8 `placement.py` table (`--no-exact --copies 4 --rounds 5`, load 14.5–23.8):

| Program | `pre_mc1` cyc / ins | `pre_mc2` cyc / ins |
|---|---|---|
| `blake3-scalar` | `+0.35%` (pl) / `+0.054%` (pl) | `-0.29%` (pl) / `-0.098%` (pl) |
| `blind-sig` | `-0.00%` (pl) / `+0.074%` (pl) | `-0.49%` (pl) / `+0.207%` (pl) |
| `pulldown-cmark` | `+0.62%` (pl) / **`-0.892%` (REAL win)** | `+0.12%` (pl) / **`-0.566%` (REAL win)** |
| `regex` | `+0.90%` (pl) / `+0.109%` (pl) | `-4.47%` (pl) / `+0.166%` (pl) |
| `rust-compression` | `+7.19%` (pl) / `+0.214%` (pl) | `+6.31%` (pl) / `+0.355%` (pl) |
| `rust-html-rewriter` | `-0.02%` (pl) / `-0.104%` (pl) | `+0.37%` (pl) / `-0.116%` (pl) |
| `rust-json` | `+0.75%` (pl) / **`+1.188%` (REAL loss)** | **`+3.77%` (REAL loss)** / **`+1.081%` (REAL loss)** |
| `rust-protobuf` | `-0.45%` (pl) / **`-0.184%` (REAL win)** | `-0.20%` (pl) / `-0.368%` (pl) |

Note on `ctime.py` noise: an earlier accidental un-split `env` invocation ran `base` three times identically (`+0 B` on all 14 crates) and swung `CMP` `1.019 -> 1.053 -> 1.072x` under load 18–22; the properly exported run above (`-3,156 B` / `-3,763 B`) confirmed `PLIRON_SROA_PRE_MC` was active, and the 14-crate retired-instruction geomean (`+0.95%` / `-0.39%`) is the load-proof compile-cost verdict.

`pre_mc2` is actually **faster to compile (`-0.39%`)**, smaller (`-3,763 B`, `STK -272 B`), and better on `lz4`/`tokenize`/`pulldown-cmark`, so the only blockers are `rust-json` (`+1.08%`) and `varint_postcard` (`+2.86%`). The `+34.5%` / `+10.1%` spike in `pre_mc1` mirrors the `sroa::run_in` double-run re-litigation hazard: running a second full `sroa` after `memcpyopt`/`phisimp` splits slots the first run declined.

## 5. Attribution of `varint_postcard` and `rust-json` (`85f83bdd`, `task_b6f8fdc7e0f9`)

**Verdict: inherent pass-order tradeoff — close `PLIRON_SROA_PRE_MC` as hold / do not flip.** Both regressions stem from the same cause: running `sroa` **before** `memcpyopt` (and `nowrite`/`nocap`/`sroa-fwd`/`phisimp`) denies `memcpyopt` the temp-to-temp copy chains it exists to erase, forcing `sroa` to make irreversible scalarization decisions on raw pre-collapsed IR.

### `rust-json` (`+1.081%` ins / `+3.77%` cyc under `pre_mc2`; `+1.188%` ins under `pre_mc1`)

Changed `serde_core::de::Deserialize` functions (identical blowup in both `pre_mc1` and `pre_mc2`):

| Function | `base -> pre_mc2` bytes (insns) | Opcode shift (`pre_mc2` vs `base`) |
|---|---|---|
| `User::deserialize` (`visit_map`/`seq`) | `9,040 -> 10,368 B` (`+1,328 B`) | — |
| `User::deserialize` (inner) | `3,952 -> 4,800 B` (`+848 B`, `3,354 -> 3,902` insns, **`+548`**) | `ldr +249`, `stur +243`, `stp +96`, `ldur +71`, `ldp +65`, **`mov.d 16->0`, `dup.2d 16->0`** |
| `Profile::deserialize` | `2,304 -> 3,056 B` (`+752 B`, `1,376 -> 1,573` insns, **`+197`**) | `ldur +97`, `stur +86`, `stp +22`, `ldp +13`, **`mov.d 13->0`, `dup.2d 13->0`** |
| `Post::deserialize` | `2,352 -> 2,832 B` (`+480 B`, `1,896 -> 1,986` insns, **`+90`**) | `stur +74`, `ldur +71`, `stp +17`, `ldp +15`, **`mov.d 13->0`, `dup.2d 13->0`** |

IR trace on `Profile::deserialize`:
- `base`: `instcombine` `111/71` (`alloca/memcpy`) -> `memcpyopt` **`64/24`** (erased **47** temp copies) -> `sroa` **`76/11`** (`1,951` lines, `147 ld`, `169 st`, **`2` `movewhole`, `2` `perslice`**). The `120–128 B` `Profile` / `Result<Profile, Error>` aggregates (`v34202`, `v34192`, `v34196`, `v34584`) and `String` (`24 B`) fields keep `11` whole vector `memcpy`s.
- `pre_mc2`: `sroa-pre` runs before `memcpyopt`, turning `Profile::deserialize` into **`171/0`** (`2,728` lines, `231 ld`, **`417 st (+248)`**, **`1` `movewhole`, `13` `perslice`**). All five `120–128 B` allocas (`v34202`, `v34192`, `v34196`, `v34584`, `v34201`) are reduced to 3-line dead `alloca + lifetime.{start,end}` stubs.
- **Domino cascade**: splitting an upstream `120 B` temp (`v34201`) into 15 scalar `load`/`store` pairs targeting `v34202` erases `whole_copy` on `v34202`, disabling `MOVEWHOLE` downstream and shattering the entire aggregate into scalar spills (losing every `16 B` `mov.d`/`dup.2d` copy).

### `varint_postcard` (`+2.859%` ins / `+3.02%` cyc under `pre_mc2`; `+34.483%` ins under `pre_mc1`)

Single hot symbol: `kernels::varint::sum_postcard` (`base 1,168 B` / 294 lines, `pre_mc2 1,184 B` / 297 lines, `pre_mc1 1,328 B` / 332 lines):
- **`base`**: `instcombine` `124/36` (`alloca/memcpy`) -> `memcpyopt` **`90/2`** (erased **34** `Rec` temp copies, including `v51633` `24 B`, `v51635` `40 B`, `v51692` `24 B`) -> `sroa` `166/0` (`3,412` lines, `gep=63`, `shl=71`, `lshr=27`, `or=71`, `and=129`, `zext=118`, `trunc=137`).
- **`pre_mc2` (`+2.86%`)**: `sroa-pre` runs before `memcpyopt`, splitting `v51633`/`v51635`/`v51692` to dead stubs first (`183/0`, `3,480` lines), leaving **`+2` extra `i64` `shl`/`lshr`/`or`/`and`/`zext`/`trunc` ops** (`shl=73, lshr=29, or=73, and=131, zext=120, trunc=139`). In the hot loop, `base`'s 3-instruction accumulate (`add x30, x7, x11, lsr #32; add x30, x30, x4; add x30, x30, w8, uxth`) becomes 5 instructions (`uxth w30, w6; add x5, x7, x11, lsr #32; extr x30, x30, x11, #0x20; add x4, x5, x4; add x30, x4, x30, lsr #32`).
- **`pre_mc1` (`+34.48%`)**: after `sroa-pre` leaves `183` allocas (`16 B: 38, 8 B: 41`), the **second `sroa`** splits 4 more `16 B` allocas into 9 `8 B` allocas (`16 B: 34, 8 B: 50`, `gep 63 -> 29`), destroying **all 9 `bfi` instructions** (`ldrsb`/`uxtb`/`bfi` -> `ldrb`/`and`/`orr`, `mov 11->29`, `csel 6->14`, `tst 0->8`, plus a callee-save `str x19`).

### Why this does not yield to a clean `pre_mc2` flip

A `MOVEWHOLE`-destination guard inside `sroa-pre` would only patch the `120 B` `rust-json` cascade — it does not fix `sum_postcard` (whose `v51633`/`v51635`/`v51692` are `24–40 B` temp chains that `memcpyopt` must erase before `sroa`), nor does it fix the fact that `pre_mc2`'s main runtime win (`lz4_roundtrip 1.156 -> 1.118x`) is a side effect of interfering with `PATHWIN`'s 24 cold `Err` copy forwards in `decompress` rather than an intrinsic early-`sroa` win. Keep `memcpyopt -> sroa` as the default pipeline order and leave `PLIRON_SROA_PRE_MC` default-off.


