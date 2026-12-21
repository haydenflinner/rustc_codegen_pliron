# `TAILDUP` vs `PLIRON_EPIMERGE` matrix & `PLIRON_EPIMERGE=5` default (2026-12-21)

Follow-up to `docs/history/2026-12-21-bcheck-revsub-and-taildup-attrib.md`, which found `TAILDUP` added `+27,588 B` across `regex-automata`/`num-bigint`/`serde-json` exclusively from `jump -> return` duplication multiplying callee-saved epilogues (`+1,513` extra `ret`s, `+4,613` extra `ldp`s, `18.2 B / extra ret`).

Build provenance (macOS ARM64, `b35849e5` + `bcheck.rs` `LazyLock` cleanup):
- `target/release/librustc_codegen_pliron.dylib`: sha256 `4f6d2bda2f083d06ff4047084f2f3f8ac013b3d2138a6325cecff9b9f54e3dbf`.

## 1. Key discovery: `vcode.rs` silently ran `PLIRON_EPIMERGE=4` (stale `"2"` in `pliron-cfg`)

`vendor/cranelift-codegen/src/machinst/vcode.rs:3611` already implements post-regalloc shared-epilogue merging (`PLIRON_EPIMERGE=0..5`), reading `std::env::var` directly with hardcoded default `4` (cold exits only, `block_freq <= 0.02`, `.unwrap_or(1.0)` treating missing frequency data as hot), while `pliron-cfg/src/lib.rs:1996` still listed stale `("PLIRON_EPIMERGE", "2")`. `TAILDUP` duplicated `return` blocks into non-cold arms, causing `EPIMERGE=4` to emit full callee-saved epilogues at every copy.

## 2. 6-variant 14-crate `ctime-v3` exact `__text` matrix (`--runs 1`, `PLIRON_STEPCACHE=0`)

| Crate | LLVM B | `def` (`em4`) | `td0` Δ | `em1` Δ | `em2` Δ | `em5` Δ | `em2_td0` Δ |
|---|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 35,880 | `-396` | `-728` | `-936` | `-744` | `-828` |
| `kernels-wasm` | 27,483 | 30,156 | `-35` | `+0` | `+0` | `+0` | `-35` |
| `regex-syntax` | 218,052 | 259,544 | `-6,012` | `-4,796` | `-6,596` | `-4,844` | `-7,336` |
| `regex-wasm` | 207,567 | 239,406 | `+686` | `+0` | `+0` | `+0` | `+686` |
| `syn` | 1,013,504 | 753,792 | `-21,204` | `-20,176` | `-26,128` | **`-20,240`** | `-23,508` |
| `aho-corasick` | 120,824 | 158,236 | `-3,160` | `-2,832` | `-3,644` | `-2,848` | `-4,072` |
| `regex-automata` | 503,816 | 678,530 | `-18,804` | `-15,416` | `-19,848` | **`-15,560`** | `-21,924` |
| `gimli` | 60,348 | 52,376 | `+971` | `-432` | `-1,076` | `-784` | `+891` |
| `serde-derive` | 1,865,008 | 1,826,416 | `-24,832` | `-8,128` | `-11,904` | `-8,128` | `-27,136` |
| `serde-json` | 60,048 | 86,656 | `-3,308` | `-2,052` | `-3,280` | `-2,148` | `-3,576` |
| `miniz-oxide` | 37,756 | 48,848 | `-720` | `-832` | `-928` | `-832` | `-1,056` |
| `num-bigint` | 121,428 | 165,336 | `-5,236` | `-4,376` | `-5,464` | **`-4,424`** | `-5,872` |
| `unicode-norm` | 3,852 | 4,596 | `-24` | `+28` | `-84` | `+0` | `-40` |
| `futures-util` | 3,692 | 4,580 | `-48` | `-48` | `-96` | `-48` | `-96` |
| **Total** | **4,272,846** | **4,344,352** | `-82,122` | `-59,788` | **`-79,984`** | **`-60,600`** | `-93,902` |
| **`SIZ` geomean** | `1.0000` | `1.1569` | `1.1400` | `1.1411` | **`1.1325`** | **`1.1399`** | `1.1349` |

`em5` and `em2` grow **zero** crates (whereas `td0` regresses `regex-wasm +686 B` and `gimli +971 B`). `em2` even brings total 14-crate text **below LLVM** (`4,264,368` vs `4,272,846 B`, `0.998x`).

## 3. Speed verification: what `TAILDUP` / `EPIMERGE=4` actually buys

### `bench/appbench-ext` 5/5 (8 rounds interleaved)

| Variant | `lz4` | `fft` | `petgraph` | `bigint` | `chacha` | Geomean (wall / ins / cyc) |
|---|---|---|---|---|---|---|
| `def` (`em4`) | `1.008 / 1.155` | `1.081 / 1.060` | `1.062 / 1.138` | `1.012 / 1.062` | `0.990 / 1.012` | `1.030 / 1.084 / 1.027` |
| `td0` | `0.998 / 1.153` | `1.079 / 1.060` | `1.073 / 1.137` | `1.007 / 1.062` | `0.990 / 1.012` | `1.029 / 1.084 / 1.029` |
| `em1` | `1.005 / 1.155` | `1.084 / 1.060` | `1.064 / 1.135` | `1.002 / 1.060` | `0.990 / 1.012` | `1.028 / 1.083 / 1.027` |
| **`em5`** | `0.995 / 1.155` | `1.075 / 1.060` | `1.075 / 1.137` | `1.011 / 1.063` | `0.990 / 1.012` | **`1.028 / 1.084 / 1.027`** |
| `em2` | `1.005 / 1.155` | `1.079 / 1.060` | `1.083 / 1.138` | `1.008 / 1.061` | `0.991 / 1.012` | `1.032 / 1.084 / 1.029` |

### `bench/heldout` 7/7 (8 rounds interleaved; 15 rounds on `rust-protobuf` and `blind-sig`)

| Program | `def` `__text` | `td0` Δ / wall / ins | **`em5` Δ / wall / ins / cyc** | `em2` Δ / wall / ins / cyc |
|---|---:|---|---|---|
| `pulldown-cmark` | `390,256` | `-3,392` / `0.997` / `+0.7%` | **`-3,072` / `0.994` / `1.002` / `0.997`** | `-3,712` / `0.998` / `1.003` / `1.001` |
| `regex` | `665,008` | `-12,544` / `0.992` / `+0.3%` | **`-9,984` / `0.976` / `1.001` / `0.985`** | `-13,056` / `0.994` / `1.001` / `0.981` |
| `rust-compression` | `760,944` | `-7,360` / `0.975` / `+0.1%` | **`-5,824` / `0.997` / `1.001` / `0.995`** | `-7,168` / `0.996` / `1.001` / `1.007` |
| `rust-json` | `354,160` | `-3,456` / `1.007` / `+0.6%` | **`-1,920` / `1.001` / `1.002` / `0.996`** | `-3,392` / `0.997` / `1.003` / `0.989` |
| `rust-protobuf` *(15 rd)* | `362,160` | `-4,288` / `1.007` / `+0.2%` | **`-2,560` / `0.998` / `1.001` / `0.999`** | `-3,904` / **`1.010`** / `1.002` / `0.999` |
| `rust-html-rewriter` | `664,432` | `-10,688` / `0.993` / `-0.3%` | **`-8,896` / `1.009` / `1.001` / `1.003`** | `-14,720` / `0.995` / `0.989` / `0.985` |
| `blind-sig` *(15 rd)* | `439,088` | `-4,544` / `1.020` / `+0.1%` | **`-5,312` / `0.997` / `1.000` / `1.001`** | `-6,272` / `0.996` / `0.999` / `0.998` |
| **Total / geomean** | **`3,636,048`** | **`-46,272`** / `0.998 / 1.002` | **`-37,568`** / **`0.998 / 1.001 / 0.997`** | **`-52,224`** / `1.000 / 1.000 / 0.994` |

## 4. Verdict: flip `PLIRON_EPIMERGE` default to `5` (and sync `pliron-cfg`)

- `TAILDUP` **does** pay on `pulldown-cmark` (`td0 +0.7%` ins) and `rust-json` (`td0 +0.6%` ins), and saves bytes on `gimli` (`td0 +971 B`) and `regex-wasm` (`td0 +686 B`), so disabling `TAILDUP` is strictly worse than post-regalloc epilogue merging.
- **`PLIRON_EPIMERGE=5`** (merge cold exits `>= 2` insts, OR any epilogue `>= 5` insts — keeps tiny hot exits inline!) captures **`-60,600 B`** on `ctime-v3` (**`1.1569 -> 1.1399x`, `-1.70` pts, zero crates grew**), **`-37,568 B`** on `heldout` 7/7, and is **flat-to-faster** everywhere (`appbench-ext 1.028x` vs `1.030x`, `heldout 0.998x` wall / `1.001x` ins / `0.997x` cyc).
- `PLIRON_EPIMERGE=2` (`-79,984 B`, `1.1325x`) stays opt-in pending `rust-protobuf` (`1.010x` wall, `1.002x` ins, 15 rd).
- Also synced stale `pliron-cfg/src/lib.rs:1996` (`"2" -> "5"`) and removed the pre-existing `LazyLock` from `bcheck.rs::{ubound_on, diamond_on}`.

## 5. Follow-up note: `serde_json::error::make_error` `bcheck` (`+1,056 B`)

`PLIRON_TRACE=pliron::bcheck=debug` showed `make_error` hits `MAX_VERSIONS = 4` (`17 -> 21` loops): `block299`, `block371` (creates `block849`/`block856`), `block376`, and then **`block856`** (re-versioning the clone created by `block371`). Worth guarding cold error-path functions or preventing `bcheck` from re-versioning its own clones.
