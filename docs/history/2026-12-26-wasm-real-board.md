# Wasm Real-Program Board (`2026-12-26`, `e1175c20`)

Greenfield baseline measuring stock LLVM vs `rustc_codegen_pliron` (`target/release/librustc_codegen_pliron.dylib` + `tools/pliron-wasm-ld`) on `wasm32-unknown-unknown` (`-Zbuild-std=std,panic_abort`, `opt-level=3`, `panic=abort`) under Node `v26.12.1` (V8).

- **Coverage:** **9 of 10** `bench/popular/*` crates compile and run with zero WASI imports (`rayon` excluded: OS threads). `tokio` compiles using `new_current_thread()` (`rt`, `sync`).
- **Methodology:** Each crate wraps the exact `bench/popular/<crate>/src/main.rs` workload as a `cdylib` (`k_setup()` + `k_run(iters) -> u64`) under `target/wasm-pop/`. Timed interleaved with **`--perturb=4 --rounds=5`** using the exact `perturb()` transform from `bench/wasm/run.mjs` (`fns ∈ {0, 8}` × `pad ∈ {false, true}`), cross-checking `k_run(iters)` checksums against LLVM on every variant.
- **Existing `tests/wasm/real` baseline (same build, `real.sh --wasm-only`):** 11 programs, geomean **`1.121x`** (`0` mismatches), `162,190 B` vs `141,321 B` (`1.15x`).

## 1. Scalar Board (`wasm32-unknown-unknown`, `--perturb=4 --rounds=5`)

Ranked worst-to-best by median perturbation ratio (`pliron / LLVM`):

| Rank | Crate | LLVM ms | pliron ms | Ratio | `[min..max]` | LLVM B | pliron B | Size x | Checksum |
|---:|---|---:|---:|---:|---|---:|---:|---:|---|
| 1 | **`image`** | `38.38` | `49.98` | **`1.286x`** | `[1.277..1.312]` | `368,622` | `412,880` | `1.12x` | **MISMATCH** † |
| 2 | **`httparse`** | `65.96` | `81.93` | **`1.248x`** | `[1.173..1.275]` | `37,678` | `36,941` | **`0.98x`** | OK |
| 3 | **`ripgrep`** | `90.77` | `107.80` | **`1.222x`** | `[1.156..1.259]` | `1,750,526` | `1,934,408` | `1.11x` | OK |
| 4 | **`zstd`** | `36.72` | `42.13` | **`1.144x`** | `[1.129..1.160]` | `190,118` | `215,480` | `1.13x` | OK |
| 5 | **`tokio`** | `42.72` | `45.36` | **`1.097x`** | `[0.970..1.130]` | `190,331` | `214,208` | `1.13x` | OK |
| 6 | **`csv`** | `53.35` | `54.77` | **`1.049x`** | `[0.943..1.092]` | `144,163` | `163,848` | `1.14x` | OK |
| 7 | **`arrow`** | `24.94` | `25.03` | **`0.997x`** | `[0.947..1.056]` | `14,597,966` | `14,802,335` | `1.01x` | OK |
| 8 | **`blake3`** | `41.09` | `38.94` | **`0.959x`** | `[0.848..0.963]` | `48,135` | `56,653` | `1.18x` | OK |
| 9 | **`sha2`** | `14.15` | `11.87` | **`0.841x`** | `[0.836..0.851]` | `48,203` | `49,532` | `1.03x` | OK |
| — | **Geomean (8/9 OK)** | — | — | **`1.062x`** | — | — | — | **`1.085x`** | `8/9 OK` |

† **P0 miscompile (`image`, lossless PNG round-trip corruption):** `picture`, `lanczos3`, `triangle`, `gray`, `rgb` (`-8956438952539144806`), and `blur` are all bit-exact with LLVM; PNG encode+decode corrupts `png_len` (`462,586 -> 502,625 B`, `+40 KB`) and `png_dec` (`-8956438952539144806 -> -2040689186968832997`) without triggering a CRC panic (pointing at PNG encoding/filtering before CRC, e.g., `png::filter` or `fdeflate`).

## 2. `+simd128` Board (`-Ctarget-feature=+simd128`, `--perturb=4 --rounds=5`)

| Rank | Crate | LLVM ms | pliron ms | Ratio | `[min..max]` | LLVM B | pliron B | Size x | Checksum |
|---:|---|---:|---:|---:|---|---:|---:|---:|---|
| 1 | **`image`** | `27.87` | `45.73` | **`1.650x`** | `[1.524..1.943]` | `372,117` | `424,767` | `1.14x` | **MISMATCH** ‡ |
| 2 | **`httparse`** | `42.86` | `52.89` | **`1.240x`** | `[1.156..1.302]` | `37,793` | `37,330` | **`0.99x`** | OK |
| 3 | **`ripgrep`** | `82.03` | `96.65` | **`1.185x`** | `[1.171..1.204]` | `1,751,533` | `1,885,503` | `1.08x` | OK |
| 4 | **`zstd`** | `37.66` | `42.36` | **`1.134x`** | `[1.110..1.163]` | `191,561` | `223,469` | `1.17x` | OK |
| 5 | **`sha2`** | `17.59` | `18.71` | **`1.067x`** | `[0.983..1.218]` | `30,960` | `34,864` | `1.13x` | OK |
| 6 | **`arrow`** | `31.35` | `30.48` | **`1.035x`** | `[0.768..1.130]` | `14,559,263` | `14,625,461` | **`1.00x`** | OK |
| 7 | **`blake3`** | `24.06` | `24.44` | **`1.016x`** | `[0.983..1.428]` | `46,196` | `56,690` | `1.23x` | OK |
| 8 | **`csv`** | `55.48` | `53.08` | **`1.000x`** | `[0.936..1.039]` | `144,032` | `169,126` | `1.17x` | OK |
| 9 | **`tokio`** | `23.51` | `22.75` | **`0.978x`** | `[0.869..1.142]` | `189,875` | `215,382` | `1.13x` | OK |
| — | **Geomean (8/9 OK)** | — | — | **`1.079x`** | — | — | — | **`1.109x`** | `8/9 OK` |

‡ `+simd128` `image` also mismatches LLVM (`-2500653534321302922` vs `-5998188127830312724`, different wrong hash from scalar `-7497581582085739538`). Note `iters` varies across runs because calibration targets ~80 ms (`sha2`: `2` scalar → `7.08 / 5.94 ms/iter`, `3` simd → `5.86 / 6.24 ms/iter`; `tokio`: `2` scalar → `21.36 / 22.68 ms/iter`, `1` simd → `23.51 / 22.75 ms/iter`).

## 3. Compile Times (clean `-Zbuild-std=std,panic_abort` release builds, seconds)

| Crate | Scalar LLVM | Scalar pliron | `+simd128` LLVM | `+simd128` pliron |
|---|---:|---:|---:|---:|
| `httparse` | `12.3s` | **`11.3s`** | `11.1s` | `17.3s` |
| `sha2` | `20.2s` | `29.1s` | `24.1s` | `35.5s` |
| `blake3` | `12.5s` | `13.0s` | `24.3s` | `30.5s` |
| `csv` | `17.6s` | **`13.1s`** | `34.7s` | `40.4s` |
| `zstd` | `13.0s` | **`11.9s`** | `40.4s` | `40.6s` |
| `image` | `18.8s` | `22.2s` | `40.9s` | **`39.5s`** |
| `ripgrep` | `21.8s` | `24.3s` | `17.5s` | `20.3s` |
| `tokio` | `39.2s` | **`22.1s`** | `32.1s` | **`27.9s`** |
| `arrow` | `58.6s` | `82.6s` | `54.7s` | `99.6s` |

## 4. Static Wasm Opcode Census (`wasm2wat`, `arrow` 14.6 MB skipped)

| Crate | Mode | `fns` (L / P) | `memory.copy` (L / P) | `memory.fill` (L / P) | SIMD ops (L / P) | `br_table` (L / P) | `i64.*` (L / P) | `call_indirect` (L / P) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `httparse` | scalar | `83 / 84` | `7 / 3` | `0 / 0` | `0 / 0` | **`19 / 2`** | `318 / 382` | `26 / 26` |
| `httparse` | simd | `83 / 84` | `7 / 3` | `0 / 0` | `264 / 369` | **`19 / 2`** | `156 / 107` | `26 / 26` |
| `sha2` | scalar | `72 / 77` | `20 / 15` | `4 / 6` | `0 / 0` | `3 / 1` | `4966 / 4540` | `24 / 23` |
| `sha2` | simd | `71 / 77` | `20 / 15` | `4 / 6` | `345 / 454` | `3 / 1` | `522 / 672` | `24 / 23` |
| `blake3` | scalar | `102 / 116` | `16 / 8` | `2 / 1` | `0 / 0` | `3 / 2` | `1237 / 1449` | `29 / 55` |
| `blake3` | simd | `102 / 116` | `16 / 8` | `2 / 1` | `539 / 662` | `3 / 2` | `449 / 565` | `29 / 55` |
| `csv` | scalar | `225 / 235` | `46 / 55` | `33 / 34` | `0 / 0` | `66 / 32` | `2711 / 3326` | `110 / 116` |
| `csv` | simd | `225 / 235` | `46 / 55` | `33 / 29` | `393 / 646` | `66 / 32` | `2408 / 3097` | `110 / 116` |
| `zstd` | scalar | `294 / 353` | `103 / 125` | `23 / 26` | `0 / 0` | `51 / 50` | `3150 / 2657` | `107 / 111` |
| `zstd` | simd | `294 / 353` | `103 / 125` | `23 / 25` | `761 / 1138` | `51 / 50` | `2528 / 2272` | `107 / 111` |
| `image` | scalar | `535 / 560` | `151 / 132` | `81 / 77` | `0 / 0` | `139 / 150` | `5499 / 5753` | `208 / 215` |
| `image` | simd | `535 / 561` | `151 / 132` | `81 / 77` | `2199 / 2631` | `140 / 150` | `4540 / 4353` | `208 / 215` |
| `ripgrep` | scalar | `1752 / 1987` | `716 / 603` | `58 / 37` | `0 / 0` | `495 / 642` | `19382 / 18276` | **`371 / 482`** |
| `ripgrep` | simd | `1754 / 1963` | `723 / 608` | `54 / 31` | `8102 / 8092` | `493 / 603` | `11506 / 13019` | **`371 / 477`** |
| `tokio` | scalar | `419 / 514` | `20 / 20` | `0 / 1` | `0 / 0` | `120 / 104` | `2314 / 3453` | `332 / 266` |
| `tokio` | simd | `419 / 514` | `20 / 20` | `0 / 1` | `373 / 959` | `120 / 104` | `1881 / 2748` | `332 / 266` |

## 5. Ranked Attribution Targets (Next Steps)

1. **P0 Correctness — `image` PNG encode/decode miscompile (both scalar and `+simd128`):** lossless PNG round-trip fails (`+40 KB` PNG, corrupted pixels, no CRC error). Isolate in `png::filter` / `fdeflate` inside `target/wasm-pop/crates/image_diag/`.
2. **P1 Perf — `image` `+simd128` (`1.650x`, `[1.524..1.943]`):** LLVM gets `-27%` from `+simd128` (`38.38 -> 27.87 ms`), pliron only `-8.5%` (`49.98 -> 45.73 ms`) despite `+432` more static SIMD ops (`2,631` vs `2,199`).
3. **P1 Perf — `httparse` (`1.248x` scalar / `1.240x` simd, `0.98x` size):** `br_table` **`19` vs `2`** — missing jump-table emission in the HTTP parser dispatch is the prime suspect.
4. **P1 Perf — `ripgrep` (`1.222x` scalar / `1.185x` simd):** `fns` `+235`, `call_indirect` **`371` vs `482`** (`+111`), `br_table` `495` vs `642`, and `+simd128` `i64` `11,506` vs `13,019`.
5. **P2 Perf — `zstd` (`1.144x` scalar / `1.134x` simd):** `fns` `+59`, `memory.copy` `103` vs `125` (`+22`), scalar-bound (neither side speeds up with `+simd128`).
6. **P2 Perf — `sha2` `+simd128` (`0.841x` scalar → `1.067x` simd):** LLVM speeds up `7.08 -> 5.86 ms/iter` and shrinks `48 -> 31 KB` (`i64` `4,966 -> 522`); pliron slightly regresses `5.94 -> 6.24 ms/iter` (`i64` `672`, SIMD ops `454` vs `345`).
7. **P3 Note — `tests/wasm/real` (`1.121x`):** `sort` `1.30x`, `bsearch` `1.27x`, `sort_stable` `1.20x`, `nbody` `1.19x`, `sort_unstable` `1.18x`, `matmul` `1.14x`.

All 36 built `.wasm` modules and the reusable harness remain in `target/wasm-pop/` (gitignored) for immediate V8 profiling and bisection (`harness/v8/cpuprof.sh`, `hotw.sh`).
