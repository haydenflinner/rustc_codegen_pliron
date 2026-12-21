# 2026-12-21 — Inliner Divergence-List Exhaustion, `TWOPASS_INVAL`, and `appbench-ext` Attribution

Follow-up to [`2026-12-21-inline-cost-model-design.md`](2026-12-21-inline-cost-model-design.md) and [`2026-12-21-tiny-skia-zero-warm.md`](2026-12-21-tiny-skia-zero-warm.md).

Measured on macOS ARM64 (`9e11c0d6` release dylib) across `bench/appbench-ext` (5 workloads), `harness/ctime.py` (`ctime-v3`, 14 crates, `PLIRON_STEPCACHE=0`, `--runs 1`), and `bench/heldout/ab.py` (8 programs).

## 1. Summary

Every remaining item on the design doc's divergence list (D1–D6) has now been measured:

- **One real bug fix landed**: `PLIRON_INLINE_TWOPASS_INVAL` (**D6**). When `inline::run` mutated `caller`, lines 4339–4340 removed `refsetups` for `caller` but left `twopass_memo`, `twopass_spec_cache`, `lean_memo`, `specref_cache`, and `specref_lean_cache` stale on SCC cycles. Invalidating those caches for mutated callers:
  - **`ctime-v3` 14 crates**: **`4,255,953 -> 4,250,913 B` (`-5,040 B`)**, `SIZ 1.1374 -> 1.1369x`, `CMP 1.151 -> 1.114x`, `wasm +0 B` (`syn -5,376 B`, `regex-automata +272 B`, `serde-json +64 B`).
  - **`heldout` 8/8 `__text`**: **`-640 B`** (`6/8` exact `+0 B`; `regex -256 B`, `rust-html-rewriter -384 B`, zero symbol-set diffs). Specifically hits recursive SCC functions (`cssparser::parser::parse_until_before` `-416 B`, `Repeat<Hir>::...` `-224 B`, `suffixes::call_mut` `-32 B`).
  - **`appbench-ext` 5/5**: `wall 1.039 -> 1.024x`, `ins 1.082 -> 1.081x`, `cyc 1.030 -> 1.024x`.
- **Every other remaining inliner divergence knob is flat or regressive** at iso-size (`CAP=8/16`, `CLEAN`, `FREEEXT`, `TWOPASS_REF`, `ZW_LEAN`, `WARMOPS`, `LOOPDEPTH`, `GROWTH=1280`, `FANIN=0/16/32`, `T=200/240`, `SLOTMEM=0`, `WARMCALL=1`, `XCGU_LATE`, `WARMCALLS=0/1/2`, `COLD=0`, `LOOP=0`, `SPECREF=0`, `SPECREF_LEAN=0`, `SHAPE=0`).
- **The `appbench-ext` `~1.08x` instruction paradox is NOT primarily an inliner problem.** Two non-inliner mechanisms surfaced during the sweep explain most of it:
  1. **`memcpyopt::run` (`PLIRON_MEMCPYOPT=0` with `SRCFWD=1`: `ins 1.082 -> 1.074x`)**:
     - `PLIRON_MEMCPYOPT_PATHWIN=0`: `lz4_roundtrip` **`1.156 -> 1.119x` (`-3.7 pp`)**.
     - `PLIRON_MEMCPYOPT_BIGTMP=0`: `petgraph_alloc` **`1.125 -> 1.095x` (`-3.0 pp`)**.
  2. **`sroa::run_fn` phase-ordering (`PLIRON_INLINE_SIMP=1 PLIRON_SIMP_PARTS=2`)**:
     - Running `sroa::run_fn` inside `inline` (before `memcpyopt`/`phisimp`) drops `bigint_modpow` **`1.062 -> 0.988x` (`-7.4 pp`, below LLVM)** even with `PLIRON_SROA=0` and `PLIRON_INLINE_TWOPASS=0`, `lz4_roundtrip` `1.155 -> 1.121x`, and `petgraph_alloc` `1.125 -> 1.106x` — while spiking `fft_f64` **`1.060 -> 1.122x` (`+6.2 pp`, `+1024 B` spills in `NeonF64Butterfly31`/`neon_fft_helper_*`)**.

## 2. Existing Divergence Knobs on `appbench-ext` (5 workloads)

Baseline (`9e11c0d6`): `wall 1.026x`, `ins 1.082x`, `cyc 1.023x` (`lz4 1.155`, `fft 1.060`, `petg 1.125`, `bigi 1.062`, `chac 1.012`).

| Variant | Div | `wall` | `ins` | `cyc` | `lz4` | `fft` | `petg` | `bigi` | `chac` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp0` (`TWOPASS=0`) | ref | 1.035 | 1.084 | 1.026 | 1.155 | 1.060 | 1.136 | 1.062 | 1.012 |
| `cap8` (`TWOPASS=8`) | D1/D4 | 1.037 | 1.082 | 1.029 | 1.155 | 1.061 | 1.128 | 1.062 | 1.012 |
| `cap16` (`TWOPASS=16`) | D1/D4 | 1.030 | 1.081 | 1.026 | 1.155 | 1.060 | 1.121 | 1.065 | 1.012 |
| `slotmem0` | D1 | 1.035 | 1.083 | 1.030 | 1.155 | 1.060 | 1.130 | 1.064 | 1.012 |
| `warmcall1` | D3 | 1.035 | 1.081 | 1.032 | 1.155 | 1.060 | 1.127 | 1.059 | 1.012 |
| `fanin0` | D5/D6 | 1.038 | 1.082 | 1.026 | 1.155 | 1.060 | 1.124 | 1.064 | 1.012 |
| `fanin_16` / `fanin_32` | D5 | 1.038 / 1.042 | 1.083 / 1.084 | 1.037 | 1.157 | 1.061 | 1.128 | 1.063 / 1.067 | 1.012 |
| `growth1280` | D5 | 1.032 | 1.082 | 1.027 | 1.155 | 1.060 | 1.127 | 1.060 | 1.012 |
| `loop_b8` / `loop0` | D5 | 1.033 / 1.026 | 1.083 / 1.082 | 1.035 / 1.033 | 1.156 | 1.061 | 1.130 / 1.124 | 1.062 / 1.063 | 1.012 |
| `tp_t200` / `tp_t240` | D3 | 1.035 / 1.025 | 1.088 / 1.083 | 1.037 / 1.031 | 1.156 | 1.060 / 1.061 | 1.155 / 1.130 | 1.063 / 1.062 | 1.012 |
| `xcgu_late` | D6 | 1.023 | 1.081 | 1.027 | 1.155 | 1.060 | 1.125 | 1.060 | 1.012 |
| `specref0` / `specref_lean0` | D3 | 1.035 / 1.038 | 1.083 / 1.083 | 1.032 | 1.156 | 1.061 | 1.130 / 1.128 | 1.063 | 1.012 / 1.013 |
| `shape0` | D3 | 0.928 | 1.079 | 1.013 | 1.156 | 1.060 | 1.110 | 1.063 | 1.012 |
| `warmcalls0/1/2` | D5 | 1.078 / 1.079 / 1.012 | 1.083 / 1.083 / 1.082 | 1.052 / 1.038 / 1.021 | 1.156–1.159 | 1.060–1.061 | 1.126–1.128 | 1.062–1.065 | 1.011–1.012 |
| `cold0` | D5 | 1.171 | 1.083 | 1.065 | 1.156 | 1.061 | 1.131 | 1.062 | 1.012 |
| `clean` (`INLINE_CLEAN=1`) | D2 | 1.032 | 1.079 | 1.024 | 1.153 | 1.060 | 1.112 | 1.062 | 1.012 |
| `simp` (`INLINE_SIMP=1`) | D2 | 1.058 | 1.072 | 1.046 | 1.122 | 1.125 | 1.124 | 0.987 | 1.012 |
| `simp_p2` (`PARTS=2`, `sroa`) | D2 | 1.072 | 1.068 | 1.057 | 1.120 | 1.121 | 1.106 | 0.988 | 1.012 |
| `simp_no2` (no `sroa`) | D2 | 1.084 | 1.096 | 1.040 | 1.147 | 1.061 | 1.132 | 1.135 | 1.012 |

`heldout` 8/8 rejected both `clean` (`ctime-v3 SIZ 1.134x, MEM 1.099x, CMP 1.111x`, but regressed ins on all 8/8 programs, `regex +3.6%`) and `simp_p2` (`CMP 1.158x, SIZ 1.139x`, `heldout` geomean `+0.36%` ins; at `T=150`: `rust-compression +5.9%` ins, `pulldown-cmark +2.9%` ins).

## 3. New D1–D6 Ablation Knobs (evaluated at iso-size, then removed except `INVAL`)

Temporary default-off probes added to `inline.rs` / `inline_cost.rs` and evaluated across `appbench-ext`, `ctime-v3`, and `heldout` 8/8:

| Knob | Div | `ctime-v3` B (Δ vs `4,255,953`) | `SIZ` | `CMP` | `appbench-ext` `ins` | Verdict |
|---|---|---:|---:|---:|---:|---|
| `base` | — | 4,255,953 (`+0`) | 1.1374 | 1.151 | 1.082 | — |
| `FREEEXT` (`T=170`) | D1 | 4,314,923 (`+58,970`) | 1.1457 | 1.127 | 1.082 | ruled out |
| `FREEEXT` (`T=150`) | D1 | 4,285,855 (`+29,902`) | 1.1432 | 1.125 | 1.083 | ruled out |
| `FREEEXT` (`T=135`) | D1 | 4,221,723 (`-34,230`) | 1.1327 | 1.134 | 1.083 | ruled out (`rust-compression +6.2%` ins; `+5.6..+6.0%` at `T=140/145`) |
| `TWOPASS_REF` | D3 | 4,255,953 (`+0`) | 1.1374 | 1.167 | 1.082 | no-op (identical across 14 crates) |
| `ZW_LEAN` | D1/D5 | 4,255,777 (`-176`) | 1.1374 | 1.125 | 1.083 | noise (`ra -176 B` only) |
| `WARMOPS` | D1/D5 | 4,258,833 (`+2,880`) | 1.1378 | 1.113 | 1.081 | ruled out (`ra +2,880 B`, `heldout` flat/`+0.1..+0.2%`) |
| `LOOPDEPTH` | D5 | 4,257,005 (`+1,052`) | 1.1376 | 1.120 | 1.082 | ruled out (`ra +1,052 B`, `heldout` flat) |
| **`TWOPASS_INVAL`** | **D6** | **4,250,913 (`-5,040`)** | **1.1369** | **1.114** | **1.081** | **kept & flipped default-on** |

`FREEEXT`, `TWOPASS_REF`, `ZW_LEAN`, `WARMOPS`, and `LOOPDEPTH` were removed from the source after measurement; only `PLIRON_INLINE_TWOPASS_INVAL` remains.

### `TWOPASS_INVAL` on `heldout` 8/8

- Exact `__text` deltas (total **`-640 B`**): `pulldown-cmark +0`, `regex -256`, `rust-json +0`, `rust-html-rewriter -384`, `rust-protobuf +0`, `rust-compression +0`, `blake3-scalar +0`, `blind-sig +0`.
- Zero symbol-set differences across `pulldown-cmark`, `regex`, and `rust-html-rewriter`.
- Changed functions:
  - `regex`: `Repeat<regex_syntax::hir::Hir>` `4,672 -> 4,448 B` (`-224 B`), `suffixes::call_mut` `56 -> 24 B` (`-32 B`).
  - `rust-html-rewriter`: `cssparser::parser::parse_until_before` `2,160 -> 1,744 B` (`-416 B`), `AttributeNameError::cause` `16 -> 48 B` (`+32 B`).
- 8-round `ab.py` timing on the 3 checks: `rust-html-rewriter` `ms 0.996x / cyc 0.995x / ins 1.008x` (`RandomState` variance), `pulldown-cmark` `ins 1.001x` (0 B binary diff), `regex` `ins 1.001x`.

## 4. Second-Order / Recursive `TWOPASS` Cost Frontier

Bottom-up `TWOPASS` **already** re-walks `B`'s post-inline body (containing `A`'s spliced blocks) when `C` scores `B`. Its remaining gaps are:

1. **Stale caches on SCC cycles** — **fixed by `PLIRON_INLINE_TWOPASS_INVAL`** (`-5,040 B ctime-v3`, `-640 B heldout`).
2. **Un-simplified post-inline residue inside `B`** — measured via `PLIRON_INLINE_SIMP=1/2` (`PARTS=2`): `CMP +5.3 pp`, `SIZ +0.2 pp`, `heldout +0.36%` ins (and `appbench-ext` swung via `sroa`-vs-`memcpyopt` ordering, not inline scoring).
3. **Raw `ci.n` gating `TWOPASS`** — measured via `cap8`/`cap16` (`appbench-ext 1.082 -> 1.081x`, flat) and `ZW_LEAN` (`-176 B ctime-v3`, flat).
4. **Remaining un-inlined calls inside `B`** — priced flat at `CALL_OP_W = 20`, because charging `D`'s body when `B` did not inline `D` would overcharge unless `C` itself will inline `D`.

## 5. Non-Inliner Follow-Ups Discovered on `appbench-ext`

Worth routing to the `memcpyopt` / `sroa` lane (separate from the inliner):

- **`PLIRON_MEMCPYOPT_PATHWIN=0`**: `lz4_roundtrip` `1.156 -> 1.119x` (`-3.7 pp` ins).
- **`PLIRON_MEMCPYOPT_BIGTMP=0`**: `petgraph_alloc` `1.125 -> 1.095x` (`-3.0 pp` ins).
- **`sroa::run_fn` before `memcpyopt`/`phisimp`**: `bigint_modpow` `1.062 -> 0.988x` (`-7.4 pp` ins, even with `PLIRON_SROA=0` and `TWOPASS=0`), while regressing `fft_f64` `1.060 -> 1.122x` (`+6.2 pp` ins, `+1024 B` spills in `NeonF64Butterfly31`/`neon_fft_helper_*`).
- **`PLIRON_SROA_FWD=0` on `chacha_arx`**: `1.012 -> 0.997x` (`-1.5 pp` ins; baseline `sroa_nofwd_only` regresses `bigint_modpow` to `1.652x`, so only the `chacha` shape deserves inspection).
