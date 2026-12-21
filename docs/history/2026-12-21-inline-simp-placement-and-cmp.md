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
