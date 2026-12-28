# `PLIRON_LOADPRE_MAXMISS=2` Flip & Wasm32 Opt-Ins (`PLIRON_DEMAND_EXT`, `PLIRON_WASM_ROUND`) (`2026-12-28`)

Follow-up to [`2026-12-27-wasm-panicstub-and-loadpre-maxmiss.md`](2026-12-27-wasm-panicstub-and-loadpre-maxmiss.md) (`60bb2447`). Measured on `293c6353`.

## 1. `PLIRON_LOADPRE_MAXMISS=2`: Native x86-64 Popular-9 Sweep (Flipped Default-On)

Measured on `big-vps` (`293c6353`, `nix develop`, `nice -n 10`, `-j 4`, `line-tables-only`, fresh `PLIRON_CACHE_DIR` per side, `valgrind --tool=callgrind` `2x - 1x` exact `Ir`, `os.wait4` cargo+rustc CPU seconds).

| Crate | `def` Ir | `m1` ΔIr (%) | **`m2` ΔIr (%)** | CPU `def`/`m1`/`m2` (s) | `.text` `def` (B) | Δ`m1` / **Δ`m2`** | `1x` chk |
|---|---:|---:|---:|---|---:|---|---|
| `httparse` | `252,720,024` | `+7,480,000` (`+2.9598%`) | **`+0` (`+0.0000%`)** | `1.5`/`1.4`/`1.4` | `259,699` | `+32` / **`+0`** | Exact |
| `sha2` | `1,811,814,720` | `-42,900` (`-0.0024%`) | `+60` (`+0.0000%`) | `9.0`/`9.3`/`9.3` | `292,803` | `-128` / **`-112`** | Exact |
| `blake3` | `120,423,428` | `-231,032` (`-0.1918%`) | **`-39,095` (`-0.0325%`)** | `11.0`/`9.4`/`9.7` | `318,355` | `-80` / **`-80`** | Exact |
| `rayon` (`1T`) | `130,638,547` | `-11,781` (`-0.0090%`) | **`-11,793` (`-0.0090%`)** | `13.2`/`14.7`/`14.1` | `369,363` | `+0` / **`+0`** | Exact |
| `zstd` | `325,284,464` | `-2,812,741` (`-0.8647%`) | `+1,113,765` (`+0.3424%`) | `8.2`/`9.2`/`9.0` | `403,507` | `-1,328` / **`-720`** | Exact |
| `csv` | `498,453,791` | `-190,092` (`-0.0381%`) | **`-190,090` (`-0.0381%`)** | `21.3`/`21.1`/`20.2` | `325,059` | `-368` / **`-320`** | Exact |
| `tokio` | `534,183,905` | `+371,205` (`+0.0695%`) | **`-80,001` (`-0.0150%`)** | `11.6`/`11.8`/`12.2` | `376,355` | `-192` / **`-192`** | Exact |
| `image` | `785,163,074` | `+721,802` (`+0.0919%`) | **`-27,118` (`-0.0035%`)** | `118.4`/`123.0`/`120.1` | `535,269` | `-2,624` / **`-1,648`** | Exact |
| **`ripgrep`** | `609,584,598` | `-13,440,011` (`-2.2048%`) | **`-13,312,799` (`-2.1839%`)** | `91.5`/`92.7`/`95.0` | `1,580,995` | `-4,240` / **`-1,904`** | Exact |

*(Not run: `arrow`.)*

**Verdict:** Flipped `("PLIRON_LOADPRE_MAXMISS", "2")` into `DEFAULT_VALUES` in `pliron-cfg/src/lib.rs` (with `=0` disabling the cap in `pliron-clif-opt/src/loadfwd.rs`). `m1` regressed `httparse` by `+2.96%` (`+7.48M Ir`), `image` by `+0.09%`, and `tokio` by `+0.07%`; **`m2` eliminates all three** while keeping `-13.31M Ir` (`-2.1839%`) on native `ripgrep`, shrinking total `.text` by **`-4,976 B`** (0 regressions across 9/9 crates), and delivering **`0.878x` vs LLVM** on wasm32 `ripgrep` with 5/5 wasm32 size wins (`image -2,533 B`, `ripgrep -1,409 B`, `zstd -319 B`, `csv -290 B`, `httparse -77 B`).

## 2. Fresh Wasm32 Board (`293c6353`, `--perturb=4 --rounds=5`)

| Crate (mode) | Dec 26 (`e1175c20`) | `293c6353` def | With opt-in | Size (B) | Checksum |
|---|---:|---:|---:|---|---|
| `image` (`+simd128`) | `1.650x` | `1.181x [1.169..1.189]` | **`1.010x [1.005..1.013]`** (`WASM_ROUND=1`, `-14.2%`) | `423,345` (`-235 B`) | Exact |
| `image` (scalar) | `1.286x` | `1.135x [1.126..1.140]` | **`1.011x [1.002..1.030]`** (`WASM_ROUND=1`, `-10.8%`) | `410,518` (`-108 B`) | Exact |
| `httparse` (scalar) | `1.248x` | `1.070x [1.067..1.078]` | **`1.069x [1.059..1.069]`** (`DEMAND_EXT=1`, `0.992x` vs def) | `36,636` (`-20 B`) | Exact |
| `sha2` (`+simd128`) | `1.067x` | `1.075x [1.069..1.080]` | `1.052x [1.051..1.052]` *(counterfactual `PLIRON_INLINE=2000`)* | `35,987 / 30,960` (`1.16x`) | Exact |
| `zstd` (scalar) | `1.144x` | `1.065x [1.045..1.068]` | — | `213,422 / 190,118` (`1.12x`) | Exact |
| `csv` (scalar) | `1.049x` | `1.056x [1.028..1.060]` | — | `162,002 / 144,163` (`1.12x`) | Exact |
| `tokio` (scalar) | `1.097x` | `1.018x [0.958..1.031]` | — | `208,736 / 190,331` (`1.10x`) | Exact |

## 3. Two New Default-Off Opt-Ins (`AGENTS.md` Rule 2)

1. **`PLIRON_DEMAND_EXT=1` (`pliron-clif-opt/src/demand.rs`, `tests/demand.rs` 7/7):**
   - Propagates demanded bits through `ireduce`, unsigned power-of-two `icmp` bounds (`ule/ugt (1<<b)-1`, `ult/uge (1<<b)`), and `Jump`/`Brif` block arguments (needed because `mergechain` wraps `httparse::match_header_value_char_8_swar`'s `offsetnz` byte-0 check in a `brif` param before `demand` runs).
   - Shrinks `httparse`'s #1 hottest loop (`20.4%` of `parse_headers_iter_uninit`) from 15 ops to LLVM's exact 10-op SWAR expression (`-20 B`, `on/off = 0.992x [0.990..1.002]`, checksum exact).
   - Corpora (`PLIRON_VERIFY=full`): `smoke` `4,680` fns (`4,257 ok, 423 inconclusive, 0 bad`), `std` `3,731` fns (`3,255 ok, 476 inconclusive, 0 bad`). `tests/wasm/smoke.sh`: PASS (`2,304` peepdiff trials, `0` diffs).
2. **`PLIRON_WASM_ROUND=1` (`src/intrinsic.rs`, `pliron-clif-lower/src/lower.rs`):**
   - Lowers scalar `round` / `roundf32` / `roundf64` on `wasm32` to branchless `trunc(x + copysign(nextDown(0.5), x))` (`0x3eff_ffff` / `0x3fdf_ffff_ffff_ffff`) instead of calling out-of-line 45-line `compiler_builtins::roundf`/`round` (6 wasm ops, zero branches, zero locals).
   - `image +simd128`: **`1.181x -> 1.010x`** (`on/off = 0.858x [0.845..0.864]`, `-235 B`, `calls_roundf 37 -> 0`, `roundf` ticks `9 -> 0`, `horizontal_sample 48 -> 37`).
   - `image` scalar: **`1.135x -> 1.011x`** (`on/off = 0.892x [0.881..0.908]`, `-108 B`).
   - Verified 5,146 tricky `f32`/`f64` edge cases (including `-0.0`, `±0.49999997`, `±0.5`, `±(2^22+0.5)`, `±(2^23-0.5)`, `±2^23`, `±2^52`, `±Inf`, `NaN`) in V8.

## 4. Residual Findings (Not Yet Implemented)
- **`httparse` `br_table` (`0` vs `8`) & second SWAR loop:** `PLIRON_EQBRTAB=1` converts only 2 of 8 chains (remaining chains carry a `local.set` edge before `\n`/`\0` or recompute `band 0xff`), and LLVM's `swar1` loop has 0 ticks in `hotw`.
- **`sha2 +simd128` (`1.075x`, `1.16x` size):** `rounds_0_47` (`n=1683`) and `rounds_0_63` (`n=1278`) stay out-of-line because `PLIRON_INLINE_ONCE_WASM` defaults to `0` and both have 2 callers pre-DCE; `PLIRON_INLINE=2000` eliminates 37 `v128.store`s (`153 -> 116`), shrinks `.wasm` `-1,681 B`, and moves runtime `1.074x -> 1.052x` (`0.982x`).
- **`zstd` scalar (`1.065x`):** `RingBuffer::extend_from_within_unchecked` (`842` vs `496` lines, `10` vs `5` `memory.copy`s) triggers `loopidiom`'s `Pred::Disjoint` runtime overlap guard around `copy_bytes_overshooting`'s 4-byte copy loop (`PLIRON_LOOPIDIOM=0`/`PLIRON_LOOPDEL=0` did not gate the first `FlagId::Loopidiom` pass).
