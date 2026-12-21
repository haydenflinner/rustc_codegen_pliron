# `small_copy_or_call`: outlining (`PLIRON_MEMFAST_OUTLINE`) vs in-place compaction (`PLIRON_MEMFAST_COMPACT`) (2026-12-20)

Follow-up to `docs/history/2026-12-20-ctime-v3-siz-attribution.md`, which found `PLIRON_MEMFAST_SMALLFN=0` saves `-37,612 B` across `ctime-v3` (`serde-json -6,452 B / -7.3%`, `regex-automata -12,400 B`) because each runtime-size copy expands to a ~236 B 6-block diamond.

## What LLVM does vs pliron

- `_memcpy`/`_memmove` reloc counts: `serde-json` `64` LLVM vs `64` pliron, `miniz-oxide` `26` vs `27`, `num-bigint` `86` vs `64`.
- LLVM emits `bl _memcpy` (4 B, ~16 B incl. arg setup) for runtime-size copies; pliron expands `small_copy_or_call` inline (`236 B` / 59 insns when `small=true`, `Value::from<&str>` `0xb18..0xc04`), recomputing `n - 16` 3x, `n - 8` 2x, `n - 4` 2x, `n - 1` 2x, plus a redundant `cmp n, #16`.
- `PLIRON_MEMFAST_SMALLFN=0` cannot be flipped because `2026-12-20-pgo-endgame.md` measured `regex +9.8%` wall and `rust-compression +3.4%` wall, and `PLIRON_MEMFAST_SMALLFN_MAX=2` regressed `serde_json +0.738%` ins and `hashbrown_100k +0.459%` ins (`2026-12-19-round14`).

## Experiment 1: per-CGU outlined helper (`PLIRON_MEMFAST_OUTLINE=1..4`, **kept default-off**)

Emits a private `Linkage::Local` helper `__pliron_small_memcpy` / `__pliron_small_memmove` only in CGUs that call it (`pliron-clif-lower/src/lower.rs`, same pattern as `x86_pshufb_helper`). Call sites use `call_fref` (`colocated = true`) with `nocap` certified on both pointers.
- Modes: `=1` `small` non-cycle sites (`small_fn`), `=2` all `small` sites (incl. loops), `=3` all runtime-size sites, `=4` all non-cycle runtime-size sites.
- Helper sizes: ARM64 `196 B` (non-leaf `stp/ldp x29, x30` x6 + GOT `blr` for `> 32`), x86-64 `146 B` (leaf fast path, indirect `memcpy@GLIBC_2.14` call for `> 32`).

### `ctime-v3` top-8 crates (macOS ARM64, `--runs 1`, release dylib)

| Crate | `def` | `mfo1` | `mfo2` | `mfo3` | `mfo4` |
|---|---:|---:|---:|---:|---:|
| `regex-syntax` | `1.21x` | `1.20x` | `1.16x` | `1.16x` | `1.20x` |
| `aho-corasick` | `1.33x` | `1.31x` | `1.29x` | `1.29x` | `1.31x` |
| `regex-automata` | `1.37x` | `1.34x` | `1.28x` | `1.27x` | `1.34x` |
| `serde-json` | `1.48x` | `1.35x` | `1.32x` | `1.31x` | `1.34x` |
| `miniz-oxide` | `1.50x` | `1.50x` | `1.48x` | `1.47x` | `1.49x` |
| `num-bigint` | `1.41x` | `1.40x` | `1.38x` | `1.38x` | `1.39x` |
| **8-crate SIZ** | **`1.225x`** | **`1.203x`** | **`1.181x`** | **`1.177x`** | **`1.199x`** |
| **8-crate CMP** | `1.071x` | **`0.962x`** | `1.328x` | **`0.981x`** | **`0.986x`** |

### Exact 14-crate `ctime-v3` text bytes (`def` vs `compact` vs `mfo1`)

| Crate | LLVM B | `def` B | `compact` Δ B | `mfo1` Δ B | `def` | `compact` | `mfo1` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 37,416 | `-16` | `+400` | 1.2697 | 1.2692 | 1.2833 |
| `kernels-wasm` | 27,483 | 32,197 | `0` | `0` | 1.1715 | 1.1715 | 1.1715 |
| `regex-syntax` | 218,052 | 263,664 | `-560` | `-1,080` | 1.2092 | 1.2066 | 1.2042 |
| `regex-wasm` | 207,567 | 241,781 | `0` | `0` | 1.1648 | 1.1648 | 1.1648 |
| `syn` | 1,013,504 | 759,388 | `-112` | `-3,092` | 0.7493 | 0.7492 | 0.7462 |
| `aho-corasick` | 120,824 | 161,100 | `-416` | `-2,820` | 1.3333 | 1.3299 | 1.3100 |
| `regex-automata` | 503,816 | 689,662 | `-3,676` | `-14,292` | 1.3689 | 1.3616 | 1.3405 |
| `gimli` | 60,348 | 52,672 | `-160` | `-60` | 0.8728 | 0.8702 | 0.8718 |
| `serde-derive` | 1,865,008 | 1,830,064 | `-448` | `-4,544` | 0.9813 | 0.9810 | 0.9788 |
| `serde-json` | 60,048 | 88,588 | `-620` | `-7,248` | 1.4753 | 1.4650 | 1.3546 |
| `miniz-oxide` | 37,756 | 56,592 | `-112` | `-24` | 1.4989 | 1.4959 | 1.4983 |
| `num-bigint` | 121,428 | 171,208 | `-432` | `-1,580` | 1.4100 | 1.4064 | 1.3969 |
| `unicode-norm` | 3,852 | 4,596 | `0` | `+212` | 1.1931 | 1.1931 | 1.2482 |
| `futures-util` | 3,692 | 4,596 | `0` | `0` | 1.2449 | 1.2449 | 1.2449 |
| **Total / geomean** | **4,272,846** | **4,393,524** | **`-6,552`** | **`-34,128`** | **1.1896** | **1.1874** | **1.1820** |

### Why outlining was **NOT** flipped default-on

- **macOS ARM64 `appbench-ext` 5/5 (8 rounds interleaved):**
  - `mfo2`/`mfo3` (outlining loops): `lz4_roundtrip` regressed **`1.146x -> 1.255x` ins** (`0.983x -> 1.166x / 1.287x` wall).
  - `mfo1`/`mfo4` (loops inline): all 5 flat-or-faster (`lz4 1.146x` ins, `petgraph 1.080 -> 1.052 / 1.065x` wall).
- **Linux x86-64 `/persist/pliron/appbench` 8/8 (3 rounds interleaved, exact `instructions:u`):**
  - `.text`: `4,710,522 B -> 4,697,042 B` (`mfo1`, `-13,480 B`), `4,694,694 B` (`mfo4`, `-15,828 B`).
  - `serde_json`: **`+5.508%`** (`mfo1`, `+39.1M` ins) / **`+6.761%`** (`mfo4`).
  - `toml_roundtrip`: **`+1.183%`** (`mfo1`) / **`+1.501%`** (`mfo4`).
  - `syn_parse`: **`+1.007%`** (`mfo1`) / **`+1.350%`** (`mfo4`).
  - `hashbrown_100k`: `-0.502%` (`mfo1`) / `+0.451%` (`mfo4`).
  - `regex_search`, `flate2_deflate`, `sha256`, `tiny_skia_2d`: flat (`0.000%`–`+0.052%`).
- **`perf record` (`serde_json`, `mfo1` vs `def`):** `__pliron_small_memcpy` alone accounted for **`6.00%` (`~37M` ins)** — hot non-loop `small_fn` callers (`parse_str`, `visit_map`, `Serialize::serialize`, `BTreeMap::insert`) call it millions of times for `1..15 B` strings, so `call`/`ret`/`mov %rdi,%rax` + arg setup + dispatch checks add ~7 insns per call.

`PLIRON_MEMFAST_OUTLINE` stays default-off as an opt-in size knob (`-34,128 B` on `ctime-v3`, `-8%` `CMP` on top-8).

## Experiment 2: in-place compaction (`PLIRON_MEMFAST_COMPACT`, **flipped default-on**)

Keeps every tier inline (zero calls), tests `n < k` before `n > 2k` (drops one compare and `sub n, #k` on the hot `< 16 B` path), and computes `src_end = src + n` / `dst_end = dst + n` with negative displacements (`-k`, `-8`, `-4`, `-1`) so Cranelift emits post-index (ARM64) or SIB (x86-64) addressing. Guarded off under `PLIRON_MEMFAST_MED=1`.

- **Tested variant `v2` (`loop_first`, `m = n - k <= k` inside loops, `n < k` outside) and rejected in favor of `v1` (`n < k` everywhere):**
  - `v2` recovered `regex_search` (`-0.148%` vs `v1` `+0.393%`), **but** lost half the `ctime-v3` SIZ win (`-3,308 B` vs `-6,552 B`, `miniz-oxide +16 B`), lost 15x the `appbench` `.text` win (`-123 B` vs `-1,876 B`), and regressed macOS `lz4_roundtrip` (`1.160x` ins vs `1.146x` default and **`1.143x`** `v1`).
- **`v1` (`n < k` everywhere) results:**
  - `ctime-v3` 14-crate exact text bytes: **`-6,552 B`** (`1.1896 -> 1.1874`, zero crates grew; `regex-automata -3,676 B`, `serde-json -620 B`, `regex-syntax -560 B`, `serde-derive -448 B`, `num-bigint -432 B`, `aho-corasick -416 B`).
  - macOS ARM64 `appbench-ext` 5/5 (8 rounds interleaved): `lz4_roundtrip 1.146 -> 1.143x` ins (`0.981x` wall), `fft_f64 1.060x`, `petgraph_alloc 1.136 -> 1.135x` ins (`1.073 -> 1.062x` wall / `1.051 -> 1.037x` cyc), `bigint_modpow 1.064 -> 1.060x` ins (`1.014 -> 1.004x` cyc), `chacha_arx 1.012x` ins (`0.993 -> 0.985x` wall).
  - Linux x86-64 `appbench` 8/8 (5 rounds interleaved, exact `instructions:u`): `.text 4,710,553 -> 4,708,677 B` (**`-1,876 B`**); **6/8 faster**: `syn_parse -0.345%`, `serde_json -0.338%`, `toml_roundtrip -0.225%`, `tiny_skia_2d -0.137%`, `hashbrown_100k -0.090%`, `flate2_deflate -0.078%`, `sha256 +0.000%`, `regex_search +0.393%` (geomean `-0.103%`).
  - 13-workload geomean exact instructions: **`-0.120%`** (`v1`) vs `+0.02%` (`v2`).

Off switch: `PLIRON_MEMFAST_COMPACT=0`.
