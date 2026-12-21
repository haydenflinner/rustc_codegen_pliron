# Interim `ctime-v3` Measurement at `bbdae9e8` (Noon Report Snapshot)

Date: 2026-12-21
HEAD: `bbdae9e8` (release dylib sha256 `c84344dedfbc2c911025086ce4339960d0646997bdabda4ada1946e73f2cfce7`)
Command: `PLIRON_STEPCACHE=0 python3 harness/ctime.py --v3 --runs 5 --dylib target/release/librustc_codegen_pliron.dylib`
Host: macOS ARM64 (14 cores), `loadavg`: `{ 19.80 22.84 19.31 }` (pre) → `{ 24.21 24.29 20.44 }` (post).

Note: `e80d9e30` (immediately before `bbdae9e8` on `origin/main`) is docs-only, so the release dylib matches `bbdae9e8` exactly. Four byte-identical cold-CPU rounds landed since `dc7c4dfe`:
- `a75e9eed` — `Ranges::FactVars` + `clifpeep` invalidation + `regalloc2::regionsplit` bounded/reused `Flow`
- `7b7543e0` — `Uses::build` two-pass scatter + `nocapture::run_with` hoisted `OpTypeId`s / no `srcs` `Vec` + `Ranges::FactLoc`
- `2d8e925e` — `regalloc2::regionsplit::Flow` 16B `#[repr(C)] struct Arc`, `fill`-based `reset`, hoisted caps, drop redundant `bfs(s)`
- `bbdae9e8` — allocation-churn sizing (`dse`, `vmap`/`proots`, `pliron::linked_list::collect_vec`, `guardelim`, `Ranges::new`)

Also landed on `main` between `dc7c4dfe` and `bbdae9e8`: `f083a857` (`PLIRON_CHUNK` default-on for `>=4096`-item `cgu-1` crates) and `ce1c9543` (`PLIRON_MEMCPYOPT_PW_LOOP` + `PLIRON_DEMANDED_BOR` default-on).

## Per-Crate Table (`a3e55df0` → `dc7c4dfe` → `bbdae9e8`)

| Crate | `a3e55df0` `CMP` | `dc7c4dfe` `CMP` | `bbdae9e8` `CMP` (`med/5`) | `L / P` s (`med`) | `L / P` s (`min`) | `L / P` spr% | `bbdae9e8` `min` ratio | `MEM` | `SIZ` | `P / L` bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `1.41x` | `1.25x` | **`1.18x`** | `0.282 / 0.333` | `0.274 / 0.327` | `8.8 / 5.9` | `1.19x` | `1.216x` | `1.200x` | `35,360 / 29,468` |
| `kernels-wasm` | `0.80x` | `0.72x` | **`0.76x`** | `0.393 / 0.300` | `0.372 / 0.277` | `37.5 / 9.6` | `0.74x` | `1.187x` | `1.104x` | `30,334 / 27,483` |
| `regex-syntax` | `1.06x` | `1.04x` | **`0.96x`** | `0.906 / 0.869` | `0.894 / 0.837` | `8.6 / 9.1` | **`0.94x`** | `1.256x` | `1.148x` | `250,414 / 218,052` |
| `regex-wasm` | `0.87x` | `0.76x` | **`0.80x`** | `1.681 / 1.353` | `1.649 / 1.326` | `2.9 / 11.5` | `0.80x` | `1.116x` | `1.152x` | `239,137 / 207,567` |
| `syn` | `1.14x` | `0.95x` | **`0.96x`** | `2.168 / 2.082` | `2.049 / 2.047` | `46.5 / 8.7` | `1.00x` | **`0.849x`** | **`0.691x`** | `699,944 / 1,013,504` |
| `aho-corasick` | `1.16x` | `1.04x` | **`1.04x`** | `0.549 / 0.571` | `0.543 / 0.566` | `11.5 / 7.1` | `1.04x` | `1.221x` | `1.292x` | `156,088 / 120,824` |
| `regex-automata` | `1.60x` | `1.42x` | `1.48x`\* | `1.674 / 2.480` | `1.654 / 2.326` | `3.1 / 14.5` | `1.41x` | `1.174x` | `1.316x` | `663,098 / 503,816` |
| `gimli` | `1.06x` | `0.97x` | **`0.99x`** | `0.765 / 0.759` | `0.751 / 0.750` | `5.1 / 3.4` | `1.00x` | `1.093x` | **`0.855x`** | `51,608 / 60,348` |
| `serde-derive` | `1.17x` | `1.14x` | `1.15x` | `1.779 / 2.051` | `1.685 / 1.870` | `21.8 / 12.9` | **`1.11x`** | `1.016x` | **`0.970x`** | `1,808,240 / 1,865,008` |
| `serde-json` | `1.11x` | `1.10x` | **`1.05x`** | `0.412 / 0.433` | `0.403 / 0.427` | `10.8 / 9.8` | `1.06x` | `1.112x` | `1.378x` | `82,764 / 60,048` |
| `miniz-oxide` | `1.09x` | `0.99x` | **`0.97x`** | `0.423 / 0.410` | `0.421 / 0.407` | `3.8 / 6.9` | **`0.97x`** | `1.221x` | `1.192x` | `44,988 / 37,756` |
| `num-bigint` | `1.25x` | `1.14x` | **`1.13x`** | `0.700 / 0.794` | `0.694 / 0.783` | `11.5 / 10.8` | `1.13x` | `1.373x` | `1.394x` | `169,236 / 121,428` |
| `unicode-norm` | `1.04x` | `0.98x` | **`0.93x`** | `0.191 / 0.177` | `0.183 / 0.175` | `9.0 / 3.6` | **`0.96x`** | `1.002x` | `1.185x` | `4,564 / 3,852` |
| `futures-util` | `0.98x` | `1.01x` | **`0.94x`** | `0.527 / 0.498` | `0.502 / 0.495` | `8.6 / 9.2` | **`0.99x`** | **`0.991x`** | `1.284x` | `4,740 / 3,692` |

\*`regex-automata` per-round timings: LLVM `[1.674, 1.706, 1.695, 1.654, 1.665]`, pliron `[2.333, 2.326, 2.686, 2.604, 2.480]` (rounds 3–5 drifted with `loadavg` climbing `19.8 → 24.2`; min improved `2.348s → 2.326s`, `1.439x → 1.41x`).

## Summary Geomeans

| Metric | `a3e55df0` | `dc7c4dfe` | `bbdae9e8` (`med/5`) | `bbdae9e8` (`min`) | Δ vs `dc7c4dfe` | Δ vs `a3e55df0` |
|---|---:|---:|---:|---:|---:|---:|
| **`v1` `CMP` (5 inputs)** | `1.033x` | `0.925x` | **`0.922x`** | `0.923x` | `-0.3%` | **`-10.7%`** |
| **`v2` `CMP` (8 inputs)** | `1.110x` | `0.996x` | **`1.002x`** | **`0.997x`** | `+0.6%` (`-1.0%` min) | **`-9.7%`** |
| **`v3` `CMP` (14 inputs)** | `1.108x` | `1.023x` | **`1.013x`** | **`1.012x`** | **`-1.0%`** (`-0.9%` min) | **`-8.6%`** |
| **`v3` `MEM` (14 inputs)** | `1.118x` | `1.115x` | `1.123x` | — | `+0.7%` | `+0.4%` |
| **`v3` `SIZ` (14 inputs)** | `1.136x` | `1.135x` | `1.136x` | — | `+0.1%` | `0.0%` |
| **Total code bytes (14 inputs)** | `4,254,001 B` | `4,238,851 B` | `4,240,515 B` | — | `+1,664 B` (`ce1c9543`) | `-13,486 B` (`0.9924x` LLVM `4,272,846 B`) |

`v3_med` (`1.0126x`) and `v3_min` (`1.0122x`) agree to **0.04%**. Eight of fourteen crates now compile faster than stock LLVM on median (`kernels-wasm` `0.76x`, `regex-wasm` `0.80x`, `unicode-norm` `0.93x`, `futures-util` `0.94x`, `regex-syntax` `0.96x`, `syn` `0.96x`, `miniz-oxide` `0.97x`, `gimli` `0.99x`).

Standing by for the final definitive measurement at HEAD once `mem-siz`'s K-tune and the remaining wasm items land.
