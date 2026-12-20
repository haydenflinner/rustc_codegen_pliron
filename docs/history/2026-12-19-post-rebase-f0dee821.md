# 2026-12-19 — Post-Rebase Reference Card (`f0dee821`, `nightly-2026-12-19`, LLVM 23.1.8)

First full measurement baseline after merging the `rustc 1.103.0-nightly`
(`f80689d74 2026-12-18`, LLVM 23.1.8) rebase at **`f0dee821`**. All stale
`target/{release,backends,ctime-deps}` directories were wiped before building so
both sides ran purely on the new nightly. The pre-rebase capstone
([`2026-12-19-capstone-8c670220.md`](2026-12-19-capstone-8c670220.md),
`8c34f688`/`10b12731`) stands as the historical `nightly-2026-10-22` record.

## 1. Headline Card: Pre-Rebase (`8c670220`/`8c34f688`) → Post-Rebase (`f0dee821`)

| platform | `ctime-v3` CMP (`r1` cold) | `ctime-v3` MEM | `ctime-v3` SIZ | `appbench-ext` wall / ins / cyc |
|---|---:|---:|---:|---|
| **macOS `aarch64`** (`med/5`) | `0.921x` → **`0.890x (108)`** (`1.158 → 1.500x`*) | `1.150x` → **`1.201x (87)`** ⚠️ | `1.200x` → **`1.206x (87)`** | `1.099/1.126/1.079` → **`1.205/1.144/1.183`** ⚠️ |
| **`big-vps` x86-64** (`med/5`) | `1.022x` → **`0.974x (102)`** (`1.101 → 1.305x`*) | `1.400x` → **`1.462x (73)`** ⚠️ | `1.231x` → **`1.228x (85)`** | `1.270/1.330/1.265` → **`1.310/1.328/1.307`** ⚠️ |
| **Windows x86-64 MSVC** (`13/14`, `med/3`) | `1.119x` → **`1.703x (62)`** ⚠️† | `1.239x` → **`1.241x (84)`** | `1.230x` → **`1.217x (86)`** | `1.342x` → **`1.453x`** (wall only) ⚠️‡ |

\*macOS cold `r1` ex-`kernels`: `1.042x → 1.299x`.
†Windows `CMP` regression is dominated by **`PLIRON_STEPCACHE=1` bimodal ~1.2 s NTFS stalls** plus upstream LLVM 23.1.8 speeding up 18–32% across every input; see §5.
‡Windows `fft_f64` `1.115 → 2.522x` is upstream LLVM 23.1.8 getting 2.5× faster (`121.87 → 49.10 ms`) while pliron got slightly faster (`135.94 → 123.86 ms`).

## 2. Flagged Regressions (Pliron vs Upstream LLVM 23.1.8 Attribution)

1. **⚠️ `bigint_modpow` (`appbench-ext`) — CROSS-PLATFORM pliron regression**:
   - **macOS `aarch64`**: `wall 0.975 → 1.664x` (LLVM `20.8 → 20.1 ms`, **pliron `20.3 → 33.5 ms`**, `+65%`), `ins 1.130 → 1.216x` (`+7.6%`), `cyc 0.971 → 1.615x`.
   - **`big-vps` x86-64**: `wall 1.329 → 1.612x` (LLVM `33.5 → 33.6 ms`, **pliron `44.6 → 54.1 ms`**, `+21%`), `ins 1.358 → 1.361x` (flat), `cyc 1.321 → 1.627x`.
   - Upstream LLVM was completely flat on both platforms.
2. **⚠️ `ctime-v3` `MEM` (peak RSS) — CROSS-PLATFORM pliron regression (NOT `PLIRON_STEPCACHE`)**:
   - **macOS `aarch64`**: `1.150x (90) → 1.201x (87)` (`v1 1.143→1.228`, `v2 1.163→1.232`). Largest pliron jumps: `syn 644→826 MB (+182 vs L +38)`, `serde-derive 613→756 MB (+143 vs L +44)`, `regex-syntax 380→448 MB (+68 vs L +7)`, `regex-automata 753→813 MB (+60 vs L +4)`.
   - **`big-vps` x86-64**: `1.400x (76) → 1.462x (73)` (`v1 1.377→1.460`, `v2 1.435→1.516`). Largest pliron jumps: `regex-automata 886→1,003 MB (+117 vs L +1)`, `num-bigint 463→541 MB (+78 vs L +5)`, `serde-derive 780→852 MB (+72 vs L +26)`, `regex-syntax 460→530 MB (+70 vs L +5)`, `syn 796→852 MB (+56 vs L +20)`.
   - Control check on macOS with `PLIRON_STEPCACHE=0`: `syn` still **`1.28x` RSS** (`652 → 832 MB`, `1.07x` CMP) and `serde-derive` still **`1.38x` RSS** (`551 → 760 MB`, `1.11x` CMP) — confirming the RSS jump is the rebase itself, not `stepcache`.
3. **⚠️ Cold `r1` `CMP` (`ctime-v3`)**: jumped `1.158 → 1.500x` on macOS (`1.042 → 1.299x` ex-`kernels`) and `1.101 → 1.305x` on x86-64, even though warm `med/5` `CMP` improved on both (`0.921 → 0.890x` macOS, `1.022 → 0.974x` x86-64).
4. **Attributed to upstream LLVM 23.1.8 (NOT pliron regressions)**:
   - macOS `aho-corasick` `SIZ` `1.25 → 1.36x`: LLVM shrank `−7.9%` bytes while pliron shrank `−0.3%`.
   - x86-64 `fft_f64` `wall 1.397 → 1.521x`: LLVM ran `5%` faster (`32.5 → 30.9 ms`), pliron exact instructions unchanged (`1.937x`).

## 3. `ctime-v3` Subsets & Per-Input Table (`f0dee821`, `med/5` interleaved)

| subset | macOS CMP / MEM / SIZ (ratings) | `big-vps` x64 CMP / MEM / SIZ (ratings) |
|---|---|---|
| `v1` (5) | `0.823 / 1.228 / 1.101` (114/85/93) | `0.972 / 1.460 / 1.149` (102/73/90) |
| `v2` (8) | `0.895 / 1.232 / 1.131` (108/85/91) | `0.977 / 1.516 / 1.170` (102/70/89) |
| **`v3` (14)** | **`0.890 / 1.201 / 1.206` (108/87/87)** | **`0.974 / 1.462 / 1.228` (102/73/85)** |

| input | macOS CMP / MEM / SIZ (L→P RSS MB) | `big-vps` x64 CMP / MEM / SIZ (L→P RSS MB) |
|---|---|---|
| `kernels` | 1.22 / 1.16 / 1.28 (156→181) | 1.43 / 1.23 / 1.34 (171→211) |
| `kernels-wasm` | 0.68 / 1.17 / 1.18 (134→157) | 0.74 / 1.17 / 1.18 (151→177) |
| `regex-syntax` | 0.76 / **1.46** / 1.21 (307→448) | 1.10 / **1.88** / 1.34 (282→530) |
| `regex-wasm` | 0.75 / 1.16 / 1.18 (269→311) | 0.81 / 1.27 / 1.18 (272→345) |
| `syn` | 0.79 / **1.21** / 0.75 (682→826) | 0.91 / **1.93** / 0.80 (442→852) |
| `aho-corasick` | 0.94 / 1.25 / 1.36 (276→345) | 0.84 / 1.65 / 1.21 (280→463) |
| `regex-automata` | 1.16 / **1.45** / 1.39 (559→813) | 1.15 / **2.26** / 1.40 (443→1003) |
| `gimli` | 1.00 / 1.04 / 0.88 (341→356) | 1.00 / 1.13 / 1.03 (339→381) |
| `serde-derive` | 0.87 / **1.36** / 0.99 (554→756) | 1.01 / **2.08** / 0.97 (409→852) |
| `serde-json` | 0.96 / 1.15 / 1.50 (230→263) | 1.04 / 1.22 / 1.40 (241→295) |
| `miniz-oxide` | 0.70 / 1.17 / 1.58 (164→193) | 0.73 / 1.28 / 1.69 (173→221) |
| `num-bigint` | 0.93 / 1.38 / 1.50 (253→349) | 1.17 / **2.05** / 1.50 (264→541) |
| `unicode-norm` | 0.90 / 0.98 / 1.20 (179→176) | 0.92 / 1.05 / 1.19 (185→195) |
| `futures-util` | 0.97 / 0.99 / 1.22 (285→282) | 1.01 / 1.04 / 1.23 (284→297) |

## 4. `bench/appbench-ext` (`f0dee821`, `med/5` interleaved, 5/5 OK on both)

| workload | macOS wall / ins / cyc (L / P ms) | `big-vps` x64 wall / ins / cyc (L / P ms) |
|---|---|---|
| `lz4_roundtrip` | 1.067 / 1.249 / 1.066 (24.57 / 26.22) | 1.078 / 1.223 / 1.085 (46.36 / 49.96) |
| `fft_f64` | 1.080 / 1.070 / 1.080 (26.80 / 28.95) | 1.521 / 1.937 / 1.519 (30.85 / 46.94) |
| `petgraph_alloc` | 1.341 / 1.193 / 1.257 (7.04 / 9.44) | 1.411 / 1.308 / 1.379 (9.13 / 12.88) |
| **`bigint_modpow`** | **1.664 / 1.216 / 1.615 (20.12 / 33.48)** | **1.612 / 1.361 / 1.627 (33.56 / 54.10)** |
| `chacha_arx` | 0.987 / 1.011 / 0.989 (28.80 / 28.43) | 1.034 / 0.979 / 1.033 (41.46 / 42.87) |
| **GEOMEAN (5)** | **1.205 / 1.144 / 1.183** | **1.310 / 1.328 / 1.307** |

Artifacts: `target/capstone/f0dee821-{arm64-darwin,x86_64-linux,AMD64-win32}/`.

## 5. Windows x86-64 MSVC Post-Rebase Leg (`f0dee821`, `DESKTOP-E1ABTHN`, NVMe `C:\pliron-win-post`)

Installed `nightly-2026-12-19-x86_64-pc-windows-msvc` (`rustc 1.103.0-nightly`) + `wasm32-unknown-unknown`, built fresh `rustc_codegen_pliron.dll` (`49.6 MB`, 9m 14s, `BelowNormal`), and ran `capstone.py --per-input --runs 3 --rounds 5` (`7m 26s`). Archived to `D:\pliron-win-card\target\parity\post-rebase-f0dee821\`; `C:\pliron-win-post` cleaned (`45.6 GB` free).

### Key Windows Findings
1. **⚠️ `PLIRON_STEPCACHE=1` bimodal ~1.2 s NTFS stall**: `unicode-norm` ran `P_ts=[1913, 1996, 485] ms` (`3.86x` med), `kernels-wasm` `[1718, 775, 1620] ms`, and `kernels` `[2056, 1944, 1790] ms`. Control run with **`PLIRON_STEPCACHE=0`**:
   - **`unicode-norm`**: `1,913 ms (3.86x)` → **`493 ms (0.96x)`** (`3.9×` faster!)
   - **`kernels`**: `1,944 ms (2.73x)` → **`1,155 ms (1.63x)`** (`1.7×` faster!)
   Consider gating `PLIRON_STEPCACHE` off on Windows until the NTFS stall is fixed.
2. **Upstream LLVM 23.1.8 got 18–32% faster on every Windows compile** (`syn 12178→9905 ms`, `regex-automata 9146→7064 ms`, `gimli 3439→2347 ms`, `num-bigint 3091→2255 ms`, `unicode-norm 665→496 ms`, `kernels 913→713 ms`) and **2.5× faster on `fft_f64` (`121.87→49.10 ms`)** while pliron improved slightly (`135.94→123.86 ms`).
3. **Same cross-platform rebase `MEM` jump on largest crates**: `syn 1.52 → 1.72x`, `serde-derive 1.71 → 1.87x`.
4. **`bigint_modpow` flat on Windows MSVC**: `1.541 → 1.555x` wall (`L 40.86→38.79 ms`, `P 62.98→60.31 ms`).

### Windows `ctime-v3` (`13/14`, `futures-util` missing cached dep) & `appbench-ext`

| subset | n | CMP (rating) | MEM (rating) | SIZ (rating) |
|---|---:|---:|---:|---:|
| `v1` | 5 | 1.512x (70) | 1.259x (83) | 1.109x (93) |
| `v2` | 8 | 1.522x (70) | 1.244x (84) | 1.148x (90) |
| **`v3`** | **13** | **1.703x (62)** | **1.241x (84)** | **1.217x (86)** |

| workload | L ms (`8c67→f0de`) | P ms (`8c67→f0de`) | wall (`8c67→f0de`) | chk |
|---|---:|---:|---:|---|
| `lz4_roundtrip` | 58.34 → 89.46 | 107.48 → 106.67 | 1.842 → 1.192x | OK |
| `fft_f64` | 121.87 → **49.10** | 135.94 → 123.86 | 1.115 → **2.522x** | OK |
| `petgraph_alloc` | 16.05 → 15.06 | 20.47 → 18.77 | 1.276 → 1.246x | OK |
| `bigint_modpow` | 40.86 → 38.79 | 62.98 → 60.31 | 1.541 → 1.555x | OK |
| `chacha_arx` | 51.72 → 48.12 | 55.77 → 53.41 | 1.078 → 1.110x | OK |
| **GEOMEAN (5)** | — | — | **1.342 → 1.453x** | **5/5 OK** |
