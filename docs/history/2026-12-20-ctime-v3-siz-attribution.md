# `ctime-v3` worst-`SIZ` attribution: `miniz-oxide`, `serde-json`, `num-bigint` (2026-12-20)

Picked from `docs/PARITY.md` as the weakest axis on the parity card: **`SIZ 88` (`1.188x` macOS ARM64, `1.215x / 86` x86-64)**. The three worst `ctime-v3` crates (`miniz-oxide 1.50x`, `serde-json 1.47x`, `num-bigint 1.41x`) had no prior symbol-level or kill-switch attribution.

## Top `miniz-oxide` symbol bloaters (pliron `56,592 B` vs LLVM `37,756 B`, `1.499x`, `+18,836 B`)

| Function | pliron B | LLVM B | Δ B | ratio |
|---|---:|---:|---:|---:|
| `inflate::core::decompress_with_limit` | `15,184` | `8,652` | `+6,532` | `1.75x` |
| `deflate::core::compress_block` | `3,488` | `0` | `+3,488` | (inlined into `flush_block` by LLVM) |
| `HuffmanOxide::optimize_table` | `5,632` | `2,448` | `+3,184` | `2.30x` |
| `deflate::core::compress_fast` | `2,496` | `0` | `+2,496` | only |
| `inflate::core::decompress_fast` | `2,752` | `1,224` | `+1,528` | `2.25x` |
| `deflate::core::compress_lz_codes` | `1,184` | `0` | `+1,184` | only |
| `inflate::stream::inflate` | `2,480` | `1,676` | `+804` | `1.48x` |
| `inflate::core::init_tree` | `1,952` | `1,192` | `+760` | `1.64x` |
| `deflate::core::flush_block` | `3,312` | `7,160` | `-3,848` | `0.46x` |

## Cross-crate kill-switch sweep (`miniz-oxide`, `serde-json`, `num-bigint`)

| Knob | `miniz-oxide` (`56,592 B`) | `serde-json` (`88,532 B`) | `num-bigint` (`170,252 B`) |
|---|---:|---:|---:|
| `PLIRON_MEMFAST=0` | `-2,096 (-3.7%)` | **`-11,244 (-12.7%)`** | **`-5,688 (-3.3%)`** |
| `PLIRON_MEMFAST_SMALLFN=0` | `-320 (-0.6%)` | **`-6,452 (-7.3%)`** | `-1,640 (-1.0%)` |
| `PLIRON_JUMPTHREAD=0` | **`-5,204 (-9.2%)`** | `-104 (-0.1%)` | **`-4,212 (-2.5%)`** |
| `PLIRON_PUNROLL=0` | **`-3,824 (-6.8%)`** | `-1,856 (-2.1%)` | **`-4,448 (-2.6%)`** |
| `PLIRON_PUNROLL_MAX=2` | `-2,000 (-3.5%)` | `-624 (-0.7%)` | `+0 (+0.0%)` |
| `PLIRON_PUNROLL_KEXIT=2` / `=3` | `-1,024 (-1.8%)` | `+0 (+0.0%)` | `-496 (-0.3%)` |
| `PLIRON_INLINE_WARMCALLS=0` | **`-4,224 (-7.5%)`** | `-412 (-0.5%)` | `-192 (-0.1%)` |
| `PLIRON_SROA=0` | `-2,028 (-3.6%)` (`dwl -4,912`) | — | — |
| `PLIRON_ALIGN=0` | `-928 (-1.6%)` | `-1,024 (-1.2%)` | `-2,704 (-1.6%)` |

Combined on `miniz-oxide`: `jt0+pun0` = `51,388 B` (identical to `jt0` alone — **`punroll`'s `-3,824 B` overlaps 100% with `jumpthread`!**), `jt0+pun0+wc0` = `49,404 B`, `jt0+pun0+wc0+sroa0` = `47,276 B` (`decompress_with_limit` = `8,640 B`, below LLVM's `8,652 B`).

Note on `miniz-oxide` `SROA`: `dwl -4,912 B` under `SROA=0` was untouched by `MAXSLICES=8`, `PERSLICE=1`, `MOVEWHOLE_MIN=4`, `FRAGCOPY=0`, `FRAGCOPY_OUT=1`, and `PINWHOLE=0` — an unattributed `<= 8`-slice `SROA` interaction.

## `ctime-v3` 14-crate exact text byte sweeps (`--runs 1`, release dylib at `6d8557cf`)

Baseline total: `4,380,834 B` (`SIZ 1.1879`).

| Knob | Net Δ B | `SIZ` geomean | Top movers |
|---|---:|---:|---|
| `PLIRON_MEMFAST_SMALLFN=0` | **`-37,612`** | **`1.1748`** (`-1.3` pts) | `regex-automata -12,400`, `serde-json -6,452 (-7.29%)`, `serde-derive -5,568`, `syn -4,704`, `aho-corasick -3,536`, `regex-syntax -2,800`, `num-bigint -1,640` |
| `PLIRON_MEMFAST_SMALLFN_MAX=1` | `-15,776` | `1.1818` | `regex-automata -7,952`, `aho-corasick -2,976`, `serde-json -2,944` |
| `PLIRON_MEMFAST_SMALLFN_MAX=2` | `-12,624` | `1.1826` | `regex-automata -6,672`, `serde-json -2,960`, `aho-corasick -2,656` |
| `PLIRON_PUNROLL=0` | **`-27,079`** | **`1.1657`** (`-2.2` pts) | `regex-automata -5,936`, `num-bigint -4,448`, `miniz-oxide -3,824`, `regex-wasm -3,236`, `regex-syntax -2,656`, `kernels-wasm -2,051`, `serde-json -1,856`, `kernels -1,520` |
| `PLIRON_PUNROLL_MAX=2` | `-4,686` | `1.1829` | `miniz-oxide -2,000 (-3.53%)`, `regex-automata -1,264`, `serde-json -624`, `kernels -352`, `regex-syntax -320`, `kernels-wasm -126` (zero crates grew) |
| `PLIRON_PUNROLL_KEXIT=2` | `-4,272` | `1.1836` | `miniz-oxide -1,024`, `kernels -800`, `aho-corasick -768`, `regex-syntax -736`, `num-bigint -496`, `regex-automata -448` |

## Runtime checks on `PLIRON_PUNROLL_MAX=2`, `MAX=4`, and `KEXIT=4` (defaults kept unchanged)

### `PLIRON_PUNROLL_MAX=2` (`heldout` 8/8, 10 rounds + exact `__text`)
- Exact `__text` total across 8 programs: **`-12,416 B`** (`rust-compression -10,432 B / -1.34%` — `HuffmanOxide::optimize_table -1,664 B`, `BrotliOptimizeHuffmanCountsForRle -1,152 B`, `SetCost -736 B`, `SplitByteVector -1,024 B`; `regex -1,408 B`; `rust-json -576 B`; 5 ties, 0 regressions).
- Runtime geomean `pm2 / pliron`: wall **`0.9905x`**, cyc **`0.9945x`**, ins `1.0011x` (`7` deterministic: `pulldown 1.002`, `regex 1.000`, `compression 1.004`, `json 1.001`, `protobuf 1.000`, `blind-sig 1.000`, `blake3 1.001`).
- `bench/appbench-ext` 5/5: `base 1.017 / 1.082 / 1.023` vs `pm2 1.030 / 1.085 / 1.025` (`petgraph_alloc` ins `1.136 -> 1.149x`, cyc `1.069 -> 1.052x`; `bigint_modpow` ins `1.062 -> 1.065x`).
- Native `Sortw` (`COUNT=3`): `5.612m` vs `4.917m` LLVM (`1.141x`, base `5.383m / 4.850m = 1.110x`).

### `PLIRON_PUNROLL_MAX=4` and `PLIRON_PUNROLL_KEXIT=4`
- `MAX=4`: `miniz-oxide -1,648 B (-2.9%)`, `serde-json +0 B`, `num-bigint +0 B`; `rust-compression` `+0.9%` ins (`57.03 -> 57.54M`), `petgraph_alloc 1.139x`, `bigint_modpow 1.062x`, `Sortw 5.429m / 4.828m (1.124x)`.
- `KEXIT=4`: `miniz-oxide -576 B`, `rust-compression 0.999x` ins, `petgraph_alloc 1.129x`, `bigint_modpow 1.065x`, **but** regressed `Sortw` (`6.072m / 4.968m = 1.222x`) and overrode `KEXIT_WASM=2` (`kernels-wasm +403 B`).

## Ranked structural follow-ups for `SIZ`

1. **Shrink/share `MEMFAST` `small_copy_or_call` (`-37.6 KB` ceiling on `ctime-v3` from `SMALLFN=0` alone, `-11.2 KB` on `serde-json` from `MEMFAST=0`)**: each site currently emits a ~220–240 B 6-block diamond (`StringVisitor::visit_str` `160 -> 416 B`). `SMALLFN_MAX=2` was previously rejected (`2026-12-19`, `serde_json +0.738%`, `hashbrown_100k +0.459%`); a compact fast path (or shared cold tail) captures the bytes without breaking multi-call hot functions.
2. **Audit `jumpthread` × `punroll` duplication (`-5.2 KB` `miniz-oxide`, `-4.2 KB` `num-bigint`)**: `jt0+pun0 == jt0` on `miniz-oxide`; `PLIRON_PUNROLL_MAX=2` already saves `-4.7 KB` on `ctime-v3` and `-12.4 KB` on `heldout` (`rust-compression -10.4 KB`, wall `0.980x`), held off pending `petgraph_alloc` (`+1.1%` ins) / `bigint_modpow` (`+0.3%` ins) attribution.
3. **Attribute `miniz-oxide::decompress_with_limit`'s `-4,912 B` `SROA=0` delta** (missed by all existing SROA sub-knobs).
