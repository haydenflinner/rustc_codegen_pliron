# x86-64 backward `jmp`-after-`jcc` investigation & opt-in `PLIRON_PLACE_OPT_JMP=1`

Date: 2026-12-26
Base: `33616f5e` (x86-64 `big-vps`, `callgrind` exact `Ir` counts + `perf stat -e instructions:u,branches:u,branch-misses:u`)

## 1. Root cause

Across the 10 popular crates on x86-64, our cross-crate audit found `40,991,917`
executed backward `jmp`-after-`jcc` hits. Investigating both questions:

### (b) LLVM's loop rotation on these exact loops is static (non-PGO)

Inspecting `target/x64pop/*/llvm/release/popular-*` with `llvm.2.icallgrind`:
- `image::resize` outer (`37ac0..37ccc`): `jne 37ac0` (0 `jmp`).
- `image::resize` inner (`375e0..37633`, `4.74M` / `691.2k` = `6.85` taps/px): `jne 375e0` (0 `jmp`).
- `image::CicpRgb` (`4ba60..4ba85`): `jne 4ba60` (0 `jmp`).
- `rayon::sort::recurse` (all 3 hot loops: `24320..24363`, `24260..242a1`, `243f0..2443e`): all `jne` (0 `jmp`).
- `csv::read_record` (`256b0..256ce`, `25630..256df`): `je 256b0`, `jb 25630` (0 `jmp`).

All 8 inspected hot loops are bottom-tested under static (non-PGO) LLVM.

### (a) Why `PLIRON_PLACE_ROT=1` was mixed: `PLIRON_PLACE_OPT` was undoing it

In `vendor/cranelift-codegen/src/machinst/placement.rs`:
- `layout_cost` (used by `PLIRON_PLACE_ROT`, lines 969-971) charges
  `freq[b] * (1.0 + COND_INST_COST)` (`1.2`) when a 1-successor block fails to
  fall through (unconditional `jmp`), and `COND_INST_COST = 0.2` for a `jcc`
  (plus another `COND_INST_COST` when a 2-successor block misses **both**
  successors).
- `PLIRON_PLACE_OPT`'s `cost` closure (lines 1139-1161) charged **only taken
  transfers (`edge_w`)**, omitting `COND_INST_COST` for unconditional `jmp`.
  On a top-tested loop `[H, L]` vs bottom-tested `[L, H]`, `PLIRON_PLACE_OPT`
  saw no cost penalty on `L`'s backward `jmp` and kept or restored `[H, L]`.

`PLIRON_PLACE_ROT × PLIRON_PLACE_OPT` 2×2 matrix (`x1`, pre-`33616f5e` dylib):

| crate | `r0_o1` (default) | `r1_o1` | `r1_o0` | `r0_o0` | `Δ(r1_o0 - r0_o0)` |
|---|---:|---:|---:|---:|---:|
| `image` | `426,507,759` | `+654k` | **`425,735,780`** | `426,648,985` | **`-913,205`** (`horizontal_sample -593k`) |
| `rayon` | `95,715,529` | `-920k` | **`94,506,593`** | `95,702,810` | **`-1,196,217`** (`sort::recurse -935k`, `insertion_sort -262k`) |
| `csv` | `847,017,320` | `+136k` | `847,325,663` | **`846,746,071`** | `+579,592` (`write_record +268k`, `read_byte_record +201k`, `visit_map +145k`) |
| `zstd` | `604,450,254` | `-364k` | `604,928,427` | **`604,700,675`** | `+227,752` (`encode_sequences +563k`, `next_sequence -332k`) |

## 2. Prototype comparison (latch rotation vs `PLIRON_PLACE_OPT_JMP=1`)

A 6-variant sweep (`x1`, base `33616f5e`, all checksums identical) compared
restricted latch rotation (`PLIRON_PLACE_ROT=latch` + maxlen/tail/pin variants)
against the 5-line `PLIRON_PLACE_OPT_JMP=1` fix alone (`pr_oj`):

| crate | `pr_def` | **`pr_oj` (`OPT_JMP=1`)** | `Δ pr_oj` | `pr_lp` | `pr_lpt` | `pr_lpt4` | `pr_lpt2` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `image` | `420,390,325` | **`419,249,428`** | **`-1,140,897`** | `-797k` | `-642k` | `-635k` | `+2k` |
| `rayon` | `95,716,634` | **`94,347,398`** | **`-1,369,236`** | `-1.18M` | `-1.18M` | `-1.18M` | `-751k` |
| `csv` | `846,741,068` | `846,741,220` | **`+152`** | `+480k` | `+480k` | `-123k` | `0` |
| `zstd` | `595,733,627` | **`594,846,378`** | **`-887,249`** | `-353k` | `-834k` | `-825k` | `-11k` |

`pr_oj` dominated every latch-rotation variant on `image`, `rayon`, and `zstd`
while staying flat on `csv`. The latch-rotation probe code was discarded; only
`PLIRON_PLACE_OPT_JMP` is kept in `placement.rs`.

## 3. Full Popular-10 sweep (`PLIRON_PLACE_OPT_JMP=1` vs default)

All checksums identical. Per-crate `x1` and steady-state `x2 - x1` (`callgrind` exact `Ir`):

| crate | `x1 Δ` | `def (x2-x1)` | `oj (x2-x1)` | `Δ (x2-x1)` | `%` |
|---|---:|---:|---:|---:|---:|
| `rayon` | `-1,369,222` | `65,932,132` | `64,562,865` | **`-1,369,267`** | `-2.077%` |
| `image` | `-1,140,883` | `401,355,412` | `400,521,644` | **`-833,768`** | `-0.208%` |
| `zstd` | `-887,263` | `339,307,873` | `338,864,214` | **`-443,659`** | `-0.131%` |
| `tokio` | `-225,481` | `286,868,909` | `286,643,381` | **`-225,528`** | `-0.079%` |
| `sha2` | `-118,792` | `90,729,771` | `90,610,953` | **`-118,818`** | `-0.131%` |
| `blake3` | `-8,352` | `30,109,790` | `30,096,814` | **`-12,976`** | `-0.043%` |
| `httparse` | `+73` | `126,420,019` | `126,420,019` | `0` | `0.000%` |
| `csv` | `+197` | `498,240,002` | `498,240,227` | `+225` | `+0.000%` |
| `ripgrep` | `+9,499` | *(x1 only)* | *(x1 only)* | *(+0.001% x1)* | `+0.001%` |
| `arrow` | `+326,230` | `214,332,878` | `214,661,438` | `+328,560` | `+0.153%` |
| **9-crate geomean** | | | | **`-2,675,231`** | **`0.99719x`** |

Notable `x1` per-function deltas:
- `image`: `horizontal_sample -1,145,280` (exact 0-insn error vs predicted `-(3,404,160 - 1,113,600)/2`), `picture -307,200`, `filter_internal -87,600`, `resize +350,130`.
- `rayon`: `sort::recurse'2 -879,817`, `insertion_sort_shift_left -418,321`, `sort::recurse -71,147`.
- `zstd`: `MatchGenerator::next_sequence -904,810`, `HuffmanTable::build_from_counts -26,080`, `write_bits_64_cold +31,894`.
- `arrow`: `boolean_array.rs:216` (`+262,144` = exact `N/4`) and `memmem/searcher.rs:345/169/165` (`+262,142` net), `arrow-ord/src/cmp.rs` (`-98,304`), `filter.rs:89` (`-105,031`).

## 4. Heldout-8 (`appbench`) and `appbench-ext` sweep

Exact `perf stat -e instructions:u,branches:u,branch-misses:u` (all checksums identical):

| suite | workload | `ins` Δ | `br` Δ | `bm` Δ |
|---|---|---:|---:|---:|
| `app` | `syn_parse` | `+1,235,319` (+0.05%) | `-755,493` (-0.14%) | `+579,121` (+6.2%) |
| `app` | `serde_json` | `-83,492` (-0.01%) | `-80,082` (-0.05%) | `-49,317` (-2.7%) |
| `app` | `toml_roundtrip` | `+3,116,390` (+0.25%) | `+2,929,156` (+1.14%) | `-202,521` (-6.4%) |
| `app` | `regex_search` | `-5,710,222` (-0.16%) | `+5,599,771` (+0.78%) | `-390,232` (-16.0%) |
| `app` | `flate2_deflate` | `+1,808` (0.00%) | `+788` (0.00%) | `-24,271` (-0.3%) |
| `app` | `sha256` | `-1,398,622` (-0.03%) | `-1,398,182` (-47.5%) | `+1,188` |
| `app` | `tiny_skia_2d` | `+197,112` (+0.10%) | `+185,260` (+0.79%) | `-132,109` (-21.7%) |
| `app` | `hashbrown_100k` | `+2,052,157` (+2.06%) | `+1,035,905` (+9.93%) | `+92,032` (+29.1%) |
| `ext` | `lz4_roundtrip` | **`-10,031,223`** (-1.88%) | **`-10,030,018`** (-8.10%) | **`-401,889`** (-42.6%) |
| `ext` | `fft_f64` | `-406,012` (-0.16%) | `-358,009` (-6.22%) | `-17,374` (-45.0%) |
| `ext` | `petgraph_alloc` | `-487,940` (-0.73%) | `-594,726` (-5.45%) | `+6,761` (+1.3%) |
| `ext` | `bigint_modpow` | `+1,006,201` (+0.20%) | `+1,018,913` (+2.15%) | `+5,278` (+9.7%) |
| `ext` | `chacha_arx` | `+401,483` (+0.08%) | **`-3,199,681`** (-39.5%) | `+89` |

Geomeans:
- `app-8`: `ins 1.00280x` (`-589,550`; `1.00028x` without `hashbrown_100k`), `br 0.93644x` (`-6.36%`), `bm 0.9930x` (`-0.70%`).
- `ext-5`: `ins 0.99501x` (`-9,517,491`), `br 0.87167x` (`-12.83%`), `bm 0.8137x` (`-18.63%`).
- `all-13`: `ins 0.99980x` (`-10,107,041`), **`br 0.91098x` (`-8.90%`)**, **`bm 0.9198x` (`-8.02%`)**.

## 5. Qualification: `PLIRON_PLACE_OPT_JMP=2` (`ndist == 1 | 2 && !any_ft`) + 10x `hashbrown_100k`

`PLIRON_PLACE_OPT`'s `cost` closure under `=1` still omitted
`freq[b] * COND_INST_COST` for 2-distinct-successor blocks missing **both**
successors (`jcc` + `jmp`), whereas `layout_cost` charges it
(`placement.rs:973-986`). Adding `PLIRON_PLACE_OPT_JMP=2` (zero-alloc inline
distinct count matching `layout_cost`) and re-running apples-to-apples on the
same `big-vps` dylib (`oj0`, `oj1`, `oj2`, with 10x `hashbrown_100k` per mode;
all checksums identical):

### `hashbrown_100k` (10 runs each — deterministic, NOT `RandomState` noise)

| mode | `ins` range (10 runs) | spread | `br` | `bm` range | `Δ vs oj0` |
|---|---|---:|---:|---|---:|
| `oj0` (`=0`) | `96,422,283 .. 96,423,902` | `1,619` | `11,215,073` | `294k .. 301k` | — |
| `oj1` (`=1`) | `100,857,603 .. 100,859,146` | `1,543` | `11,988,966` | `622k .. 627k` | `+4,435,320` (`+4.60%`), `bm +110%` |
| `oj2` (`=2`) | `96,932,398 .. 96,933,899` | `1,501` | `11,321,696` | `329k .. 335k` | **`+510,115` (`+0.53%`)**, `bm +11.8%` |

`=2` eliminates **88.5%** of `=1`'s `hashbrown_100k` instruction regression and
**89.3%** of its branch-miss regression. Under `callgrind`, `hashbrown_100k`
`oj0 -> oj2` is `97,252,476 -> 97,355,859` (`+103,383`, `+0.106%`).

### Apples-to-apples `app-8`, `ext-5`, and `pop` (`oj2` vs `oj0`, same dylib)

| suite | workload | `oj0` `ins` | `oj1` `Δ` | **`oj2` `Δ`** | `oj2` `br Δ` | `oj2` `bm Δ` |
|---|---|---:|---:|---:|---:|---:|
| `app` | `syn_parse` | `2,307,008,325` | `+1,396,104` | **`-208,046`** | `-280,492` | `-453,984` (-4.6%) |
| `app` | `serde_json` | `701,382,504` | `-126,089` | **`-568,759`** | `-570,138` | `-296,004` (-13.5%) |
| `app` | `toml_roundtrip` | `1,218,183,166` | `+4,153,529` | **`-730,443`** | `-872,752` | `-158,183` (-5.2%) |
| `app` | `regex_search` | `3,538,124,323` | `-5,689,937` | **`-5,687,597`** | `+5,620,371` | `-11,500` (-0.5%) |
| `app` | `flate2_deflate` | `1,308,437,535` | `-1,459` | **`-2,009`** | `-828` | `-77,737` (-1.0%) |
| `app` | `sha256` | `4,823,065,725` | `+165` | **`-188`** | `-219` | `-1,217` (-15.0%) |
| `app` | `tiny_skia_2d` | `204,365,663` | `+686` | **`-215,894`** | `-39,643` | `-76,408` (-12.5%) |
| `app` | `hashbrown_100k` | `96,422,283` | `+4,435,320` | `+510,115` | `+106,623` | `+36,717` (+12.5%) |
| `ext` | `lz4_roundtrip` | `558,448,355` | — | **`-1,117,999`** | `-1,116,798` | `-273,355` (-32.1%) |
| `ext` | `fft_f64` | `263,098,616` | — | **`-519,491`** | `-518,677` | `-3,855` (-8.2%) |
| `ext` | `petgraph_alloc` | `69,405,513` | — | `+101,930` | `-14,384` | `-6,208` (-1.2%) |
| `ext` | `bigint_modpow` | `493,828,979` | — | **`-2,446`** | `-2,416` | `-31,873` (-34.4%) |
| `ext` | `chacha_arx` | `488,837,927` | — | **`-45`** | **`-3,600,017`** (-42.4%) | `-338` (-6.6%) |

Geomeans (`oj2 / oj0`):
- `app-8`: `ins 1.00014x` (`-6,902,821`; **7/8 win**, `0.99940x` across 7/7 non-hashbrown), `br 1.00092x`, **`bm 0.94663x` (`-5.34%`)** (vs `oj1/oj0` `ins 1.00592x`, `+4,168,319`).
- `ext-5`: **`ins 0.99950x` (`-1,538,051`)**, **`br 0.88267x` (`-11.73%`)**, **`bm 0.82288x` (`-17.71%`)**.
- `all-13`: **`ins 0.99989x` (`-8,440,872`)**, **`br 0.95367x` (`-4.63%`)**, **`bm 0.89697x` (`-10.30%`)**.

Apples-to-apples popular `x2 - x1` (`oj2` vs `oj0`, same dylib; `4/4` win, **zero regressions**):

| crate | `x1 Δ` | `oj0 (x2-x1)` | `oj2 (x2-x1)` | `Δ (x2-x1)` | `%` |
|---|---:|---:|---:|---:|---:|
| `image` | `-738,840` | `488,589,135` | `488,157,496` | **`-431,639`** | `-0.088%` |
| `rayon` | `-603,872` | `80,050,049` | `79,460,194` | **`-589,855`** | `-0.737%` |
| `zstd` | `-2,604,698` | `375,898,431` | `374,595,708` | **`-1,302,723`** | `-0.347%` |
| `arrow` | `-108,319` | `222,186,430` | `222,078,117` | **`-108,313`** | `-0.049%` |
| **4-crate geomean** | | | | **`-2,432,530`** | **`0.99694x`** |

Note: `/root/pliron-hd` on `big-vps` was at `9b560c39` when its `.so` was rebuilt for the `oj0`/`oj1`/`oj2` comparison, so absolute counts above are from that base; every `oj2/oj0` delta is apples-to-apples on the identical dylib.

## 6. Verdict: flipped default-on (`PLIRON_PLACE_OPT_JMP=2`, `=0` off)

Flipped default-on in `pliron-cfg/src/lib.rs` (`DEFAULT_VALUES`) and `vendor/cranelift-codegen/src/machinst/placement.rs` (default `2`, off switch `PLIRON_PLACE_OPT_JMP=0`).

## 7. Test

`pliron-clif-opt/tests/place_opt_jmp.rs` verifies bidirectionally that:
- `=0` leaves a top-tested loop `[0, 1, 2, 3]` with a backward `jmp`, while `=1` and `=2` rotate it to bottom-tested `[0, 2, 1, 3]`;
- on a 2-succ diamond/merge graph (`0 -> (1, 2), 1 -> (3, 4), 2 -> (5, 6), 5 -> 3, 6 -> 4`), `=0` and `=1` leave 2-succ block `1` missing both successors (`jcc + jmp` at freq 0.5) while `=2` charges it and repairs `1`'s fallthrough to `3` (`[0, 1, 3, 2, 5, 6, 4]`).
