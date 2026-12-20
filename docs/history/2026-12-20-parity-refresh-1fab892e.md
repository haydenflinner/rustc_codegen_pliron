# Parity refresh at `1fab892e` (macOS `aarch64`)

Date: 2026-12-20
Measured backend: **`1fab892e`** (`nightly-2026-12-19`, release dylib `cargo build --release`, macOS `aarch64-apple-darwin`)
Previous scoreboard: [`2026-12-20-parity-refresh-b81bc946.md`](2026-12-20-parity-refresh-b81bc946.md) (`b81bc946`)

> **Commit boundary note:** `4b7b573b` and `4ba8f608`..`e6beeb7a` (20 B
> `UseSlot`/`NodeLinks` packing + `PLIRON_COLMAP_HASH_HOT=1`) landed on
> `origin/main` while this measurement was running. All numbers below measure
> **`1fab892e`** (before those commits).

## Default-on flips included since `b81bc946`

- `6d66a46d`: `PLIRON_LOADFWD_SLOTPROV`, `PLIRON_DSE_SLOTPROV`, `PLIRON_VECSLOTFWD_DSE` (`fft` trinity)
- `cc4d6646`: `PLIRON_ADDRDIST_INV` (under x86-64 `PLIRON_ADDRDIST`)
- `dafb3cbe`: `PLIRON_INLINE_SWITCHSHAPE`
- `2321f818`: `PLIRON_INLINE_TRAMPOLINE`, `PLIRON_LOOPVEC_BAND1_ALLTRUE`
- `716cec87`: `PLIRON_SLP_PAIR_INV`

## Summary vs `b81bc946`

| Metric | `b81bc946` | **`1fab892e`** | Delta |
|---|---:|---:|---:|
| Overall (5-axis, w=80) | `101.00` (**101**) | `100.65` (**101**) | `-0.35` (within noise) |
| Overall (6-axis incl. carried `COR 100`) | `100.80` (**101**) | `100.52` (**101**) | `-0.28` |
| `CMP` (`ctime-v3`, 14 inputs) | `0.948x` (104) | **`0.971x` (102)** | `+2.4%` (`syn 1.07x -> 0.92x`) |
| `MEM` (`ctime-v3`, 14 inputs) | `1.100x` (93) | **`1.104x` (93)** | `+0.4%` (flat) |
| `SIZ` (`ctime-v3`, 14 inputs, excl. wasm mod) | `1.190x` (87) | **`1.190x` (87)** | `0.0%` (incl. carried wasm mod `1.142`: `1.187x`, **88**) |
| `appbench-ext` 5/5 `wall / ins / cyc` | `1.044x / 1.113x / 1.044x` | **`1.048x / 1.112x / 1.042x`** | `fft_f64 1.071x -> 1.063x` ins |
| `heldout` 8/8 `wall / ins / cyc` (`ab.py`) | — | **`1.036x / 1.007x / 1.030x`** | total `__text 3,825,984 B` vs `3,352,704 B` (**`1.141x`**) |

Carried unchanged from `b81bc946`: `SPD 0.919x (106)`, `STK 0.971x (102)`,
`COR 1.000x (100)`, wasm module `1.142x` (`109 KiB` vs `96 KiB`).

## `ctime-v3` (14 inputs, interleaved med/3, release dylib)

| Input | LLVM | pliron | CMP | MEM | SIZ |
|---|---:|---:|---:|---:|---:|
| `kernels` | 277 ms | 342 ms | 1.24× | 1.17× | 1.28× |
| `kernels-wasm` | 393 ms | 299 ms | 0.76× | 1.17× | 1.18× |
| `regex-syntax` | 924 ms | 819 ms | 0.89× | 1.21× | 1.21× |
| `regex-wasm` | 1,754 ms | 1,306 ms | 0.74× | 1.10× | 1.17× |
| `syn` | 2,085 ms | 1,926 ms | **0.92×** | **0.90×** | **0.74×** |
| `aho-corasick` | 575 ms | 704 ms | 1.22× | 1.21× | 1.34× |
| `regex-automata` | 1,691 ms | 2,342 ms | 1.39× | 1.14× | 1.37× |
| `gimli` | 816 ms | 840 ms | 1.03× | 1.05× | **0.87×** |
| `serde-derive` | 1,677 ms | 1,840 ms | 1.10× | 1.00× | **0.98×** |
| `serde-json` | 416 ms | 388 ms | 0.93× | 1.11× | 1.49× |
| `miniz-oxide` | 446 ms | 346 ms | 0.78× | 1.15× | 1.50× |
| `num-bigint` | 656 ms | 604 ms | 0.92× | 1.34× | 1.41× |
| `unicode-norm` | 183 ms | 168 ms | 0.92× | **0.98×** | 1.20× |
| `futures-util` | 511 ms | 502 ms | 0.98× | **0.99×** | 1.22× |
| **Geomean (14)** | — | — | **0.971×** | **1.104×** | **1.190×** |
| Subset `v1` (5) | — | — | 0.895× | 1.105× | 1.098× |
| Subset `v2` (8) | — | — | 1.000× | 1.116× | 1.124× |

(`9/14` inputs `<= 1.00×` CMP; `syn` inverted from `1.07×` to `0.92×`.)

## `bench/appbench-ext` (5 interleaved rounds, 5/5 OK)

| Workload | LLVM ms | pliron ms | wall | ins | cyc |
|---|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | 24.01 | 26.09 | 1.087× | 1.252× | 1.076× |
| `fft_f64` | 25.84 | 28.04 | 1.085× | **1.063×** | 1.081× |
| `petgraph_alloc` | 7.10 | 7.67 | 1.081× | 1.190× | 1.062× |
| `bigint_modpow` | 19.35 | 19.40 | 1.003× | 1.060× | 1.003× |
| `chacha_arx` | 28.42 | 28.19 | **0.992×** | 1.012× | **0.993×** |
| **Geomean (5)** | — | — | **1.048×** | **1.112×** | **1.042×** |

## `bench/heldout` 8/8 (`ab.py`, 5 interleaved rounds, release dylib)

| Program | wall | ins | cyc | LLVM `__text` | pliron `__text` | SIZ |
|---|---:|---:|---:|---:|---:|---:|
| `blake3-scalar` | 1.037× | 1.004× | 1.015× | 231,088 B | 233,648 B | 1.011× |
| `blind-sig` | 0.984× | 0.998× | 1.018× | 381,040 B | 443,760 B | 1.165× |
| `pulldown-cmark` | 1.141× | 1.021× | 1.056× | 333,040 B | 394,608 B | 1.185× |
| `regex` | 1.086× | 0.983× | 1.052× | 598,064 B | 669,936 B | 1.120× |
| `rust-compression` | 1.056× | 0.997× | 1.043× | 652,208 B | 780,592 B | 1.197× |
| `rust-html-rewriter` | 1.049× | 1.073× | 1.070× | 587,120 B | **676,656 B** | **1.153×** |
| `rust-json` | 0.984× | 1.008× | 0.999× | 316,336 B | 355,312 B | 1.123× |
| `rust-protobuf` | 0.960× | 0.974× | 0.989× | 253,808 B | 271,472 B | 1.070× |
| **Geomean / Total** | **1.036×** | **1.007×** | **1.030×** | **3,352,704 B** | **3,825,984 B** | **1.141×** |

(Note: initial `run.py` 5-round wall-only pass gave geomean `0.981x` with wider
noise bounds on `rust-html-rewriter` and `rust-compression`; `ab.py` above is
the cleaner wall/ins/cyc pass. `rust-html-rewriter` `__text` is down from
`716,208 B` at `2551dcca` to **`676,656 B`** — **`-39,552 B`, `-5.5%`**.)
