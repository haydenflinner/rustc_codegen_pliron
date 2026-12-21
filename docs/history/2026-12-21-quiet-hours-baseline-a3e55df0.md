# Quiet-Hours Baseline Measurements at `a3e55df0` (2026-12-21)

Follow-up to [`2026-12-21-eqtree-switchmap-and-tight-region-scoped.md`](2026-12-21-eqtree-switchmap-and-tight-region-scoped.md).
`PLIRON_EQTREE_SWITCHMAP` was flipped default-on in `a3e55df0` (macOS ARM64 gate `--skip debuginfo`: `158` jobs passed in `230.7s`).

Build provenance (macOS ARM64, `a3e55df0`):
- `target/release/librustc_codegen_pliron.dylib`: sha256 `038d563cd73b24b17bea42d6b7b1d02ee7ef48784c17cf6d658099ac39eea1fd`.

## 1. Host-load status & deferred `big-vps` x86-64 runs

| Host | CPUs | Load samples during window | Status |
|---|---:|---|---|
| macOS ARM64 (local) | 14 | `3.17/7.23/9.20` (pre-gate) → `39.05` spike immediately after `cargo build --release` → `17.50` (post `ctime-v3`) → `7.35` (post `ACAP`) → `6.92` (`kernels` re-check) | **Measured** (13/14 `ctime-v3` crates `< 4.3%` spread; `kernels` confirmed standalone `1.41x`) |
| `big-vps` Linux x86-64 | 8 | `15.16/15.82/17.05` → `4.32/10.38/14.62` → `3.81/7.36/12.69` → `3.48/6.15/11.68` | **DEFERRED** (sister jobs continuously saturating 3–5/8 cores: `lina 99.5%`, `min 99.2%`, `3x rustc 81.9–97.6%`, earlier `pliron-fft-x64` / `pliron-tsk-x64` / `literate_eval`) |

Deferred until `big-vps` is actually idle (no competing `rustc`/`lina`/`min`):
1. x86-64 `appbench-w11` CMP re-measurement at `a3e55df0`.
2. x86-64 `PLIRON_CGU_ACAP=1` vs `8` endpoint re-measurement (checking the earlier `-19.9%` `syn-cgu16` CPU delta from `docs/history/2026-12-20-x64-cgu16-live-heap.md` §6.2, which was measured under load `15.4 -> 44.0`).

## 2. Full `ctime-v3` at `a3e55df0` (macOS ARM64, `--runs 3`, interleaved, `PLIRON_STEPCACHE=0`)

| Crate | LLVM s | pliron s | `CMP` | L spr% | P spr% | `RSS` | LLVM B | pliron B | `SIZ` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `0.275` | `0.388` | `1.41x` | `3.2%` | `144.3%`* | `1.20x` | `29,468` | `35,104` | `1.1913` |
| `kernels-wasm` | `0.395` | `0.315` | `0.80x` | `7.5%` | `4.3%` | `1.20x` | `27,483` | `30,156` | `1.0973` |
| `regex-syntax` | `0.931` | `0.991` | `1.06x` | `2.1%` | `3.3%` | `1.18x` | `218,052` | `250,606` | `1.1493` |
| `regex-wasm` | `1.722` | `1.496` | `0.87x` | `2.0%` | `1.9%` | `1.14x` | `207,567` | `239,665` | `1.1546` |
| `syn` | `2.057` | `2.335` | `1.14x` | `1.1%` | `0.5%` | **`0.83x`** | `1,013,504` | `713,432` | **`0.7039`** |
| `aho-corasick` | `0.553` | `0.641` | `1.16x` | `2.9%` | `0.9%` | `1.33x` | `120,824` | `155,896` | `1.2903` |
| `regex-automata` | `1.724` | `2.762` | `1.60x` | `1.7%` | `2.2%` | `1.14x` | `503,816` | `662,294` | `1.3146` |
| `gimli` | `0.772` | `0.816` | `1.06x` | `1.5%` | `4.2%` | `1.03x` | `60,348` | `51,608` | **`0.8552`** |
| `serde-derive` | `1.758` | `2.055` | `1.17x` | `6.3%` | `2.4%` | `1.02x` | `1,865,008` | `1,810,096` | **`0.9706`** |
| `serde-json` | `0.417` | `0.463` | `1.11x` | `5.9%` | `1.2%` | `1.13x` | `60,048` | `83,100` | **`1.3839`** |
| `miniz-oxide` | `0.441` | `0.481` | `1.09x` | `3.2%` | `2.2%` | `1.20x` | `37,756` | `45,036` | `1.1928` |
| `num-bigint` | `0.672` | `0.841` | `1.25x` | `0.0%` | `1.5%` | `1.39x` | `121,428` | `167,704` | `1.3811` |
| `unicode-norm` | `0.185` | `0.192` | `1.04x` | `2.7%` | `3.1%` | `1.00x` | `3,852` | `4,564` | `1.1848` |
| `futures-util` | `0.517` | `0.508` | `0.98x` | `3.4%` | `0.4%` | `0.99x` | `3,692` | `4,740` | `1.2839` |
| **TOTAL / geomean** | — | — | **`1.108x`** | — | — | **`1.118x`** | **`4,272,846`** | **`4,254,001`** | **`1.1360x`** (`0.9956x` total) |

Subsets: `v1` (5 inputs) `CMP 1.033x / MEM 1.099x / SIZ 1.041x`; `v2` (8 inputs) `CMP 1.110x / MEM 1.122x / SIZ 1.074x`.
*\*`kernels` round 1 hit the transient post-build load spike (`144.3%` spread); standalone clean re-check at load `6.92`: `264ms` vs `372ms` (`1.407x`, `MEM 1.235x`, `SIZ 1.191x`) — matching the full-suite median.*

## 3. `PLIRON_CGU_ACAP=1` vs `8` endpoints (macOS ARM64, `med/3` interleaved, `PLIRON_CGU_INFLIGHT=8` fixed)

Load `15.21` (start, decaying from `ctime-v3`) → `7.35` (end).

| Crate | `cap=1` wall | `cap=8` wall | `cap=8 vs 1` wall | `cap=1` CPU | `cap=8` CPU | `cap=1 vs 8` CPU | `cap=1` RSS | `cap=8` RSS | `cap=8 vs 1` RSS |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `syn` | `6.784s` | `2.428s` | `-64.2%` | `12.580s` | `14.020s` | **`-10.3%`** (`+11.4%` at 8) | `477.8 MB` | `539.1 MB` | `+12.8%` |
| `regex-automata` | `6.635s` | `2.719s` | `-59.0%` | `13.120s` | `14.280s` | **`-8.1%`** (`+8.8%` at 8) | `555.0 MB` | `621.1 MB` | `+11.9%` |
| `serde-derive` | `5.524s` | `2.051s` | `-62.9%` | `11.270s` | `12.870s` | **`-12.4%`** (`+14.2%` at 8) | `474.2 MB` | `533.3 MB` | `+12.5%` |
| `serde-json` | `0.878s` | `0.458s` | `-47.8%` | `1.610s` | `1.660s` | **`-3.0%`** (`+3.1%` at 8) | `226.4 MB` | `245.7 MB` | `+8.5%` |
| `num-bigint` | `1.955s` | `0.840s` | `-57.0%` | `3.580s` | `3.970s` | **`-9.8%`** (`+10.9%` at 8) | `270.6 MB` | `338.3 MB` | `+25.0%` |

Findings:
- On macOS ARM64, the lower-CPU effect at `cap=1` is **real** (`-8.1%..-12.4%` CPU on large crates, `-3.0%` on `serde-json`; consistent with §6.1's `-5.0%..-7.7%` under `INFLIGHT=ACAP`), **smaller than the `-19.9%` x64 `syn` figure** measured under load `15.4 -> 44.0`.
- `cap=8` still wins decisively on interactive single-crate wall time (`1.9x–2.8x` faster, `-47.8%..-64.2%`) for `+8.5%..+25.0%` RSS.
- Note: this sweep held `PLIRON_CGU_INFLIGHT=8` constant and varied `PLIRON_CGU_ACAP` only (`1` vs `8`).
