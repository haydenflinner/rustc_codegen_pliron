# Full parity refresh — `b81bc946` (`2026-12-20`)

Refreshed macOS ARM64 (`harness/parity.py` + `bench/appbench-ext`) and
`big-vps` x86-64 (`harness/ctime.py` + `harness/frames.py`) at **`b81bc946`**
(`nightly-2026-12-19`, release dylib), capturing the cumulative effect of
today's landings: `PLIRON_COLMAP_HASH`, `CompactLoc` (8 B tagged `*mut Location`),
ARM64 `PLIRON_EGSAFE_LIVE`, `PLIRON_VRP_LATCH_RANGE`, `PLIRON_ALIGN16_LOCAL`,
`PLIRON_X64_FMADDSUB`, `PLIRON_LOOPVEC_BAND1`, `PLIRON_UNROLL_KEEP_VEC`,
`PLIRON_INLINE_LOOPCOMB`, `PLIRON_INLINE_SINGLE_LIVE`, `PLIRON_LOOPIDIOM_NUW`,
`PLIRON_CARRYCHAIN`, and `PLIRON_BITTEST` / zigzag / `PLIRON_PLACE_MERGE=5`.

## 1. macOS `aarch64-apple-darwin` (`harness/parity.py`, `b81bc946`)

**Overall `101`** (`101.00` across the 5 measured axes, weight 80; `100.80` if
carrying prior `COR 100`, weight 20 — no local `target/crates`/`fuzz`/`verify-out`
saved reports exist in this worktree).

| SPD | CMP | MEM | SIZ | STK |
|---|---|---|---|---|
| **106** | **104** | **93** | **88** | **102** |

| category | weight | pliron/LLVM | rating | from |
|---|---:|---:|---:|---|
| SPD runtime speed | 30 | 0.919 | 106 | native 0.872 (19 kernels) · wasm 0.969 (16 kernels) |
| CMP compile time | 15 | 0.948 | 104 | 14 inputs (`ctime-v3`); v2 0.971, v1 0.915 |
| MEM compile memory | 10 | 1.100 | 93 | peak RSS, 14 inputs (`ctime-v3`); v2 1.111, v1 1.103 |
| SIZ code size | 10 | 1.187 | 88 | machine code, 14 inputs (`ctime-v3`, 1.190 excl. wasm module) + wasm module 1.14 (109 vs 96 KiB); v2 1.124, v1 1.098 |
| STK stack frames | 15 | 0.971 | 102 | `regex-syntax`, 339 shared fns (`46,336` vs `47,728 B`) |

### `ctime-v3` (14 inputs, release, interleaved, med/3)

| input | LLVM | pliron | CMP | MEM | SIZ |
|---|---:|---:|---:|---:|---:|
| `kernels` | 262 ms | 342 ms | 1.31x | 1.18x | 1.28x |
| `kernels-wasm` | 374 ms | 270 ms | 0.72x | 1.13x | 1.18x |
| `regex-syntax` | 890 ms | 756 ms | 0.85x | 1.22x | 1.21x |
| `regex-wasm` | 1661 ms | 1250 ms | 0.75x | 1.15x | 1.17x |
| `syn` | 1953 ms | 2083 ms | 1.07x | **0.87x** | **0.74x** |
| `aho-corasick` | 576 ms | 531 ms | 0.92x | 1.22x | 1.34x |
| `regex-automata` | 1599 ms | 2174 ms | 1.36x | **1.12x** | 1.37x |
| `gimli` | 753 ms | 741 ms | 0.98x | 1.04x | **0.87x** |
| `serde-derive` | 1664 ms | 1593 ms | 0.96x | **0.99x** | **0.98x** |
| `serde-json` | 404 ms | 395 ms | 0.98x | 1.10x | 1.49x |
| `miniz-oxide` | 436 ms | 318 ms | 0.73x | 1.15x | 1.50x |
| `num-bigint` | 648 ms | 600 ms | 0.93x | 1.34x | 1.41x |
| `unicode-norm` | 179 ms | 168 ms | 0.94x | **0.98x** | 1.20x |
| `futures-util` | 493 ms | 495 ms | 1.00x | **0.99x** | 1.22x |
| **geomean `v3` (14)** | | | **0.948x** | **1.100x** | **1.190x** |
| subset `v2` (8) | | | 0.971x | 1.111x | 1.124x |
| subset `v1` (5) | | | 0.915x | 1.103x | 1.098x |

### `bench/appbench-ext` (macOS ARM64, 5 interleaved rounds, 5/5 OK)

| workload | LLVM (ms) | pliron (ms) | wall | ins | cyc |
|---|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | 23.64 | 25.49 | 1.078x | 1.252x | 1.074x |
| `fft_f64` | 26.38 | 28.00 | 1.061x | 1.071x | 1.086x |
| `petgraph_alloc` | 6.99 | 7.62 | 1.091x | 1.190x | 1.072x |
| `bigint_modpow` | 19.33 | 19.36 | **1.001x** | 1.060x | **0.999x** |
| `chacha_arx` | 27.90 | 27.63 | **0.990x** | 1.012x | **0.993x** |
| **GEOMEAN (5)** | | | **1.044x** | **1.113x** | **1.044x** |

### Native & wasm kernel tables (`b81bc946`)

- **Native** (19 kernels, geomean `0.872x`): `arrayvec 1.030`, `chars_alpha 1.873`,
  `chars_ascii 0.127`, `chars_mixed 1.508`, `contains_rng 0.799`, `eqbug 1.201`,
  `fib 0.900`, `hashmap 0.983`, `hmget 0.885`, `iterw 0.623`, `matmul 1.015`,
  `nbody 0.806`, `parse_only 1.064`, `sieve 0.978`, `sortw 1.117`, `strwork 0.971`,
  `tokenize 0.943`, `varint 0.886`, `varint_postcard 0.559`.
- **Wasm** (16 kernels, single-layout, geomean `0.969x`): `chars_alpha 1.519`,
  `chars_ascii 1.562`, `chars_mixed 1.012`, `contains_rng 1.125`, `eqbug 0.992`,
  `fib 0.949`, `hashmap 1.002`, `hmget 0.952`, `iterw 0.773`, `matmul 0.476`,
  `nbody 1.010`, `parse_only 0.970`, `sieve 0.952`, `sortw 0.967`, `strwork 1.118`,
  `tokenize 0.669`.

## 2. `big-vps` `x86_64-unknown-linux-gnu` (`ctime-v3` + `frames.py`, `b81bc946`)

Isolated `/root/parity-refresh-x64` (`nice -n 10`, fresh `target/ctime-deps`).
Load average on 8 cores rose from `14.34` before `ctime-v3` to `50.51` after
`ctime-v3` (`48.53` after `frames.py`), so **`CMP` is noisy**; `MEM`, `SIZ`,
and `STK` are load-independent.

| input | LLVM | pliron | CMP | MEM | SIZ |
|---|---:|---:|---:|---:|---:|
| `kernels` | 397 ms | 632 ms | 1.59x | 1.22x | 1.35x |
| `kernels-wasm` | 671 ms | 634 ms | 0.94x | 1.16x | 1.18x |
| `regex-syntax` | 4387 ms | 5545 ms | 1.26x | 1.73x | 1.33x |
| `regex-wasm` | 5430 ms | 5195 ms | 0.96x | 1.19x | 1.17x |
| `syn` | 19634 ms | 17043 ms | **0.87x** | 1.47x | **0.79x** |
| `aho-corasick` | 6170 ms | 7537 ms | 1.22x | 1.53x | 1.21x |
| `regex-automata` | 15549 ms | 19417 ms | 1.25x | 1.78x | 1.38x |
| `gimli` | 4525 ms | 4539 ms | 1.00x | 1.08x | 1.03x |
| `serde-derive` | 14995 ms | 19917 ms | 1.33x | 1.59x | **0.97x** |
| `serde-json` | 2538 ms | 2882 ms | 1.14x | 1.18x | 1.36x |
| `miniz-oxide` | 1856 ms | 1767 ms | 0.95x | 1.26x | 1.63x |
| `num-bigint` | 3804 ms | 5344 ms | 1.40x | 1.79x | 1.44x |
| `unicode-norm` | 736 ms | 669 ms | 0.91x | 1.05x | 1.19x |
| `futures-util` | 2556 ms | 2650 ms | 1.04x | 1.03x | 1.23x |
| **geomean `v3` (14)** | | | **1.115x** | **1.337x** | **1.215x** |
| subset `v2` (8) | | | 1.117x | 1.373x | 1.164x |
| subset `v1` (5) | | | 1.096x | 1.339x | 1.146x |

- **`STK`** (`regex-syntax`, 337 shared fns): **`43,072 B` vs LLVM `43,824 B` = `0.983x` (`101`)** — now better than LLVM on x86-64 too (was `1.025x` / `98`).
- **Deltas vs previous `f0dee821` x64 `ctime-v3`**: `MEM` **`1.462x (73) → 1.337x (79)`** (**−12.5 pts**), `SIZ` **`1.228x (85) → 1.215x (86)`**, `STK` **`1.025x (98) → 0.983x (101)`**.

## 3. Highlights vs prior scoreboard (`70405d6b` / `f0dee821`)

- macOS **`MEM`** jumped **`88 → 93`** (`1.179x → 1.100x`; `syn 0.87x`, `ra 1.12x`, `serde-derive 0.99x`, `unicode-norm 0.98x`, `futures-util 0.99x`).
- macOS **`CMP`** jumped **`96 → 104`** on `ctime-v3` (`1.053x → 0.948x`; `v2 1.009 → 0.971x`, `v1 0.981 → 0.915x`).
- macOS **`STK`** improved **`101 → 102`** (`0.986x → 0.971x`); x86-64 **`STK`** inverted **`98 → 101`** (`1.025x → 0.983x`).
- macOS **`appbench-ext`** collapsed from `1.242x / 1.271x ins / 1.209x cyc` (`86364df5`) to **`1.044x / 1.113x ins / 1.044x cyc`**, with `bigint_modpow` at **`1.001x` wall / `0.999x` cyc** and `chacha_arx` at **`0.990x` wall / `0.993x` cyc**.
- `big-vps` x86-64 **`MEM`** improved **`1.462x → 1.337x`** (`v2 1.477x → 1.373x`, `v1 1.424x → 1.339x`).
