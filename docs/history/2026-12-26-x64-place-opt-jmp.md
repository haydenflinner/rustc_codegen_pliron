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

## 5. Status: kept opt-in (`=1`, default off)

Despite large branch/branch-miss wins (`-8.90%` `br`, `-8.02%` `bm` across 13
apps) and `0.99719x` on popular-10, `PLIRON_PLACE_OPT_JMP` stays **opt-in** for
now because `app-8` `ins` geomean is `1.00280x`, driven by `hashbrown_100k`
(`+2.05M` / `+2.06%`, `+1.04M br`, `+29.1% bm`), `toml_roundtrip` (`+3.12M` /
`+0.25%`), `bigint_modpow` (`+1.01M` / `+0.20%`), and `arrow` (`+328k` /
`+0.15%`).

### Next step before flipping default-on

`PLIRON_PLACE_OPT`'s `cost` closure still omits `freq[b] * COND_INST_COST` for
2-distinct-successor blocks that miss **both** successors (`jcc` + `jmp`),
whereas `layout_cost` charges it (`placement.rs:973-986`). Without that term,
`OPT_JMP=1` can trade a 1-succ block's `jmp` for a newly-created `jmp` on a
hotter 2-succ block (e.g., guarded loop entry `if len > 0 { loop }` in
`arrow::boolean_array` / `memchr` / `hashbrown_100k`). Test matching
`layout_cost` for `ndist == 1 | 2 && !any_ft` (and check `hashbrown_100k` with
multiple runs to separate placement from `RandomState` variance).

## 6. Test

`pliron-clif-opt/tests/place_opt_jmp.rs` verifies bidirectionally that
`PLIRON_PLACE_OPT_JMP=0` leaves a top-tested loop `[0, 1, 2, 3]` with a
backward `jmp`, while `PLIRON_PLACE_OPT_JMP=1` rotates it to bottom-tested
`[0, 2, 1, 3]`.
