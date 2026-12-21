# `PLIRON_BCHECK_TIGHT_REGION` Eval & `serde-json` `SIZ` Re-Attribution at `6678a8d9` (2026-12-21)

Build provenance (macOS ARM64, `6678a8d9`, includes `PLIRON_EPIMERGE=5` + `PLIRON_INLINE_TWOPASS_FANIN=1`):
- `target/release/librustc_codegen_pliron.dylib`: sha256 `ae6672070d41dc76836647cb560e95b47b574f190bca6e7b4167d0ea4d0791cb`.

## 1. Headline `ctime-v3` at HEAD (`6678a8d9`): total below LLVM, all 14 crates `< 1.40x`

Measured with `PLIRON_STEPCACHE=0 python3 harness/ctime.py --runs 1 --dylib target/release/librustc_codegen_pliron.dylib`:

| Crate | LLVM B | HEAD B | `TIGHT=1` B | `TIGHT` Δ | HEAD / LLVM | `TIGHT` / LLVM |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 35,104 | 35,104 | `+0` | `1.1913` | `1.1913` |
| `kernels-wasm` | 27,483 | 30,156 | 30,156 | `+0` | `1.0973` | `1.0973` |
| `regex-syntax` | 218,052 | 250,606 | 250,542 | `-64` | `1.1493` | `1.1490` |
| `regex-wasm` | 207,567 | 239,665 | 239,665 | `+0` | `1.1546` | `1.1546` |
| `syn` | 1,013,504 | 713,432 | 713,304 | `-128` | `0.7039` | `0.7038` |
| `aho-corasick` | 120,824 | 155,896 | 155,992 | `+96` | `1.2903` | `1.2911` |
| `regex-automata` | 503,816 | 662,294 | 660,966 | `-1,328` | `1.3146` | `1.3119` |
| `gimli` | 60,348 | 51,608 | 51,608 | `+0` | `0.8552` | `0.8552` |
| `serde-derive` | 1,865,008 | 1,810,096 | 1,810,096 | `+0` | `0.9706` | `0.9706` |
| `serde-json` | 60,048 | 83,484 | 83,404 | `-80` | **`1.3903`** | **`1.3890`** |
| `miniz-oxide` | 37,756 | 45,036 | 45,036 | `+0` | `1.1928` | `1.1928` |
| `num-bigint` | 121,428 | 167,704 | 167,816 | `+112` | `1.3811` | `1.3820` |
| `unicode-norm` | 3,852 | 4,564 | 4,564 | `+0` | `1.1848` | `1.1848` |
| `futures-util` | 3,692 | 4,740 | 4,740 | `+0` | `1.2839` | `1.2839` |
| **TOTAL** | **4,272,846** | **4,254,385** | **4,252,993** | **`-1,392`** | **`0.9957`** | **`0.9954`** |

Geomeans: HEAD `SIZ 1.1364x` (`v1 1.041x`, `v2 1.074x`), `TIGHT=1` `SIZ 1.1362x`.

## 2. `PLIRON_BCHECK_TIGHT_REGION=1` runtime eval: **HOLD (do not flip)**

### `heldout` 7/7 (8 rounds, `ab.py`)

| Program | `__text` Δ | Changed fns | Wall | Ins | Cyc |
|---|---:|---:|---:|---:|---:|
| `pulldown-cmark` | `-512 B` | 3 | `1.021x` | `1.001x` | `0.989x` |
| `regex` | `-768 B` | 9 | `1.006x` | `1.011x` | `0.995x` |
| `rust-compression` | `-1,024 B` | 60 | `0.988x` | `1.006x` | `0.986x` |
| `rust-json` | `-192 B` | 3 | `1.002x` | `1.000x` | `0.994x` |
| `rust-protobuf` | `+0 B` (`converter -128 B`) | 0 | `1.041x` | `1.002x` | `1.025x` |
| `rust-html-rewriter` | `-1,856 B` | 17 | `1.007x` | `0.989x` | `0.972x` |
| `blind-sig` | `+704 B` | 2 | `0.990x` | `1.001x` | `0.987x` |

`rust-protobuf` `benchmark` had `0` changed functions (`267,504 -> 267,504 B`), confirming its `1.041x` wall was single-run noise. Total `heldout` benchmark `__text`: `-3,648 B` (`0.989–1.011x` ins, `0.972–0.995x` cyc across the 6 changed programs).

### `appbench-ext` 5/5 (8 rounds): **real `lz4_roundtrip` regression**

| Workload | HEAD (wall / ins / cyc) | `TIGHT=1` (wall / ins / cyc) |
|---|---|---|
| **`lz4_roundtrip`** | `1.003x` / **`1.155x`** / `1.003x` | `1.014x` / **`1.180x`** / `1.015x` |
| `fft_f64` | `1.083x` / `1.060x` / `1.078x` | `1.086x` / `1.060x` / `1.080x` |
| `petgraph_alloc` | `1.076x` / `1.127x` / `1.077x` | `1.097x` / `1.129x` / `1.076x` |
| `bigint_modpow` | `1.009x` / `1.063x` / `1.007x` | `1.007x` / `1.062x` / `1.007x` |
| `chacha_arx` | `0.989x` / `1.012x` / `0.990x` | `0.991x` / `1.012x` / `0.990x` |
| **Geomean (5)** | `1.031x / 1.082x / 1.031x` | `1.038x / 1.087x / 1.033x` |

Re-run confirmation on `lz4_roundtrip` alone: `base` `1.155x` ins / `1.008x` wall vs `tight=1` **`1.180x` ins** (`+2.2%`, 2/2 runs) / `1.026x` wall.

Attribution: `lz4_flex::block::decompress_safe::decompress` is the **only** changed `lz4` function (`3,872 -> 4,368 B`, **`+496 B`**). `PLIRON_TRACE=pliron::bcheck=debug` on `decompress` is **100% identical** between `tight=0` and `tight=1` — meaning the regression comes from **`unswitch_loop` (`bcheck.rs:3023`)** calling the same `closed_region` helper. Keep `PLIRON_BCHECK_TIGHT_REGION` default-off; follow-up: scope `tight` to `run_loop` only (leaving `unswitch_loop` on the original `closed_region`) and re-test `lz4_roundtrip`.

## 3. `serde-json` `SIZ` re-attribution at HEAD (`83,484` vs `60,048 B`, `+23,436 B`, `1.3903x`)

### Exact `__text` knob ablation

| Knob | `__text` B | Δ vs HEAD | Ratio vs LLVM |
|---|---:|---:|---:|
| HEAD (`6678a8d9`) | `83,484` | `+0` | `1.3903x` |
| **`PLIRON_MEMFAST=0`** | **`72,940`** | **`-10,544`** | **`1.2147x`** |
| `PLIRON_MEMFAST_OUTLINE=3` (all) | `74,540` | `-8,944` | `1.2413x` |
| `PLIRON_MEMFAST_OUTLINE=2` (all `small`) | `74,972` | `-8,512` | `1.2485x` |
| `PLIRON_MEMFAST_SMALL=0` | `76,752` | `-6,732` | `1.2782x` |
| `PLIRON_MEMFAST_OUTLINE=1` (`small && !cyc`) | `78,684` | `-4,800` | `1.3104x` |
| `PLIRON_MEMFAST_SMALLFN=0` | `78,992` | `-4,492` | `1.3155x` |
| `PLIRON_MEMFAST_OUTLINE=4` (`!cyc`) | `78,444` | `-5,040` | `1.3064x` |
| `PLIRON_BCHECK=0` | `82,012` | `-1,472` | `1.3658x` |
| `PLIRON_PUNROLL=0` | `82,524` | `-960` | `1.3743x` |
| `PLIRON_EPIMERGE=2` | `82,528` | `-956` | `1.3744x` |
| `PLIRON_TAILDUP=0` | `82,628` | `-856` | `1.3760x` |
| `PLIRON_SLP=0` | `82,960` | `-524` | `1.3816x` |
| `PLIRON_SHRINKWRAP=0` | `83,324` | `-160` | `1.3876x` |
| `PLIRON_BCHECK_TIGHT_REGION=1` | `83,404` | `-80` | `1.3890x` |
| `PLIRON_INLINE_TWOPASS_FANIN=0` | `84,444` | `+960` | `1.4063x` |
| `PLIRON_INLINE_TWOPASS=0` | `84,508` | `+1,024` | `1.4073x` |
| `PLIRON_COLDCOPY=0` | `86,012` | `+2,528` | `1.4324x` |
| `PLIRON_SROA=0` | `87,572` | `+4,088` | `1.4584x` |

### Key finding: same genus (`MEMFAST` `small_copy_or_call` diamonds) is **45.0%** of the entire gap

- `TAILDUP` collapsed from `-3,964 B` to **`-856 B`** after `PLIRON_EPIMERGE=5`.
- `MEMFAST` (`-10,544 B`) splits into:
  - `MEMFAST_SMALLFN` (`-4,492 B`), already documented in `docs/pgo.md` for count-aware outlining.
  - **Non-`SMALLFN` `MEMFAST` (`-6,052 B`, 25.8% of the entire gap!)**, led by **`btree::node::Handle::insert_recursing`** (`5,120 B` vs LLVM `2,504 B`, `+2,616 B`, `2.04x`), which drops to **`2,736 B` (`-2,384 B`, 91% of its gap!)** under `MEMFAST=0` / `OUTLINE=3` and `3,120 B` under `OUTLINE=2`. Disassembly relocs show **`10x _memmove` + `5x _memcpy`** inside `self.cycles` (15 runtime-size copies of `String`/`Value` node arrays).
- Other top shared bloaters (exact Mach-O `__text` matching, LLVM `60,048 == 60,048 B`, pliron `83,460 / 83,484 B`):
  - `serde_json::error::make_error`: `2,296 -> 3,920 B` (`+1,624 B`, `1.71x`, `bcheck -1,056 B`).
  - `StrRead::position`: `16 -> 1,504 B` (`+1,488 B`, `94x` — inlined `position_of_index` + `PUNROLL`).
  - `Value::serialize`: `900 -> 2,208 B` (`+1,308 B`, `2.45x`, `MEMFAST -208 B`).
  - `Number::serialize` x2: `732 -> 1,744 B` x2 (`+2,024 B`, `2.38x`, `MEMFAST -640 B` each).
  - `parse_str` / `parse_str_raw` x3: `716->1,408`, `564->1,216`, `564->1,216` (`+1,996 B`, `MEMFAST -416/-368/-368 B`).
  - `parse_unicode_escape`: `1,468 -> 2,080 B` (`+612 B`, `1.42x`).
  - `Error::io_error_kind`: `116 -> 624 B` (`+508 B`, **`5.38x`**) — the one notable new non-`MEMFAST` item in the `1.2147x` residue: pliron inlines the 42-case macOS errno jump table from `std`'s `get_os_functions` instead of calling it (`bl` + `br x1` in LLVM).
  - `Value::Display::fmt`: `44 -> 576 B` (`+532 B`, `13.09x`, `MEMFAST -208 B`).
  - `Value::Debug::fmt`: `432 -> 928 B` (`+496 B`, `2.15x`).
  - `SliceRead::ignore_str`: `580 -> 1,072 B` (`+492 B`, `1.85x`).
  - `Error::Debug::fmt`: `288 -> 768 B` (`+480 B`, `2.67x`).

Conclusion: the `SIZ` axis at HEAD is nearly closed — total 14-crate `ctime-v3` is **below LLVM (`0.9957x`)**, every crate is `< 1.40x`, and `serde-json`'s remaining gap is dominated by the same `MEMFAST` `small_copy_or_call` genus (now including cycle sites like `btree::node::insert_recursing`, `OUTLINE=2/3` `-8.5..-8.9 KB`), already tracked for count-aware outlining in `docs/pgo.md`. Count-aware epilogue merging (`PLIRON_EPIMERGE=2` vs `=5`) was also added to `docs/pgo.md`.
