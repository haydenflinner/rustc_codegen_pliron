# `linked_list::{extend_vec, collect_vec}`, `regalloc2` (`Flow` / `postopt`), and `Uses::build` Cuts (2026-12-21)

Task: `task_477789a4cdba` (`haydenflinner/cold-pass-cpu`, base `e1dcbc52`).

## 1. Byte-Identical Waste Cuts Implemented

1. **`vendor/pliron/src/linked_list.rs` + `pliron-ir-opt/src/{inline.rs, memcpyopt.rs}`** (logged in `vendor/pliron/PLIRON_PATCH.md`):
   - Add `ContainsLinkedList::{extend_vec, collect_vec}`, borrowing `T::links_store(ctx)` once for the whole list walk instead of once per hop (zero `unsafe`, exact `tag_hi` + `tail` parity with `Iter::next`).
   - Wire `inline::{blocks, ops, ops_into}` and `memcpyopt::dst_reader_scan`.
   - *(~35 remaining `.iter(ctx).collect()` sites in `cleanup`, `instcombine`, `lower`, `scalarize`, `scan`, `constload` remain easy follow-ups.)*
2. **`vendor/regalloc2/src/ion/regionsplit.rs` (`Flow`)** (logged in `vendor/regalloc2/PLIRON_PATCH.md`):
   - Store `q: Vec<u32>` and `path: Vec<u32>` as reusable fields on `Flow` (plus `self.level.fill(-1)`), eliminating a fresh `Vec<u32>` allocation on every Dinic BFS (`1.2%` of `regex-automata`).
3. **`vendor/regalloc2/src/ion/postopt.rs` (`run_inner`)**:
   - Drop the redundant final `for b in 0..nb { meet_into(&mut ins, &outs, b, false); }` sweep when the forward dataflow converged: in the final `!changed` sweep, `outs` never changed anywhere, so every `ins[b]` is already exact.
4. **`pliron-clif-opt/src/uses.rs` (`Uses::build`)**:
   - Eliminate `let mut cur = off.clone();` by advancing `off[idx]` in place during scatter and shifting `off` right by 1 afterwards (`off[0] = 0`).

*(Note on `big-vps` x86-64: both deferred items in [`2026-12-21-quiet-hours-baseline-a3e55df0.md`](2026-12-21-quiet-hours-baseline-a3e55df0.md) are wall/CPU CMP measurements — `appbench-w11` CMP and `PLIRON_CGU_ACAP=1 vs 8` CPU — not `instructions:u` runtime comparisons, so both remain deferred for true quiet.)*

## 2. Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `e1dcbc52`):
- `HEAD` (`e1dcbc52`): `sha256 508e97d91b774615facf90b31abf05e68bd8329a841840148950ec13b4df9844`
- `NEW` (`e1dcbc52` + cuts): `sha256 47a7cb3ef65d9891bb48bbbe2e85e2ec72f2bea28a3617a533f2580df3721e63`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 95 / 95 | 0 |
| `serde-json` | 228 / 228 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

**Total: 0 diffs across 6,668 symbols.**

### 5-Pair Interleaved Wall-Time A/B (`PLIRON_STEPCACHE=0`, `loadavg 4.70 → 10.86`)

| crate | `min` H → N (Δ%) | `med` H → N (Δ%) |
|---|---:|---:|
| `kernels` | `326.7 → 329.9 ms` (+0.99%) | `331.6 → 330.6 ms` (-0.30%) |
| `serde-json` | `441.8 → 441.1 ms` (-0.16%) | `447.8 → 448.9 ms` (+0.25%) |
| `num-bigint` | `752.0 → 743.9 ms` (**-1.07%**) | `757.0 → 762.2 ms` (+0.68%) |
| `syn` | `2015.4 → 2004.9 ms` (**-0.52%**) | `2031.4 → 2021.5 ms` (**-0.49%**) |
| `regex-automata` | `2395.3 → 2398.7 ms` (+0.14%) | `2442.7 → 2403.5 ms` (**-1.60%**) |
| `serde-derive` | `1998.6 → 1981.6 ms` (**-0.85%**) | `2426.5 → 2441.8 ms` (+0.63%) |

Absolute wall times in this calm window dropped sharply vs `a3e55df0`: `syn` `2,335 → 2,005 ms`, `regex-automata` `2,762 → 2,399 ms`, `num-bigint` `841 → 744 ms`, `kernels` `388 → 330 ms`.

## 3. Cumulative `ctime-v3` at HEAD (`47a7cb3e...`) vs `a3e55df0`

Run: `PLIRON_STEPCACHE=0 python3 harness/ctime.py --v3 --runs 3 --dylib target/release/librustc_codegen_pliron.dylib`.
`loadavg`: `{ 10.55 9.73 12.77 }` (pre) → `{ 12.88 11.16 13.03 }` (post).

| Crate | `a3e55df0` `CMP` | HEAD `CMP` (`med`) | `L / P` s | `L / P` spr% | HEAD `min` ratio | `MEM` | `SIZ` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `1.41x` | **`1.33x`** | `0.284 / 0.377` | `10.1 / 3.6` | `1.316x` | `1.174x` | `1.200x` |
| `kernels-wasm` | `0.80x` | `0.79x` | `0.412 / 0.325` | `36.5 / 1.8` | `0.790x` | `1.188x` | `1.097x` |
| `regex-syntax` | `1.06x` | **`1.03x`** | `1.057 / 1.084` | `2.7 / 19.0` | `1.001x` | `1.243x` | `1.149x` |
| `regex-wasm` | `0.87x` | `0.86x` | `1.900 / 1.636` | `3.1 / 1.9` | `0.860x` | `1.116x` | `1.155x` |
| `syn` | `1.14x` | **`0.99x`** | `2.571 / 2.555` | `0.2 / 1.6` | **`0.981x`** | **`0.835x`** | **`0.699x`** |
| `aho-corasick` | `1.16x` | `1.18x` | `0.666 / 0.785` | `5.9 / 5.2` | `1.171x` | `1.251x` | `1.290x` |
| `regex-automata` | `1.60x` | **`1.43x`** | `1.929 / 2.765` | `12.7 / 15.1` | **`1.411x`** | `1.139x` | `1.315x` |
| `gimli` | `1.06x` | **`1.00x`** | `0.837 / 0.834` | `3.2 / 7.3` | **`0.995x`** | `1.083x` | **`0.855x`** |
| `serde-derive` | `1.17x` | `1.27x` | `1.660 / 2.102` | `21.0 / 11.4` | `1.205x` | `0.993x` | **`0.971x`** |
| `serde-json` | `1.11x` | **`1.09x`** | `0.409 / 0.448` | `3.7 / 3.8` | `1.096x` | `1.111x` | `1.389x` |
| `miniz-oxide` | `1.09x` | **`0.99x`** | `0.438 / 0.435` | `1.8 / 0.5` | **`0.994x`** | `1.225x` | `1.193x` |
| `num-bigint` | `1.25x` | **`1.19x`** | `0.701 / 0.831` | `5.8 / 3.8` | `1.218x` | `1.374x` | `1.390x` |
| `unicode-norm` | `1.04x` | **`0.97x`** | `0.198 / 0.193` | `2.5 / 2.0` | **`0.995x`** | `1.001x` | `1.185x` |
| `futures-util` | `0.98x` | `0.80x`* | `0.764 / 0.610` | `34.8 / 9.2` | `0.974x` | `0.989x` | `1.284x` |

*\*`futures-util` LLVM round spiked (`34.8%` spread); `min` ratio is `0.974x`.*

- **`v3` geomean (`14` inputs): `CMP 1.108x → 1.071x → 1.049x`** (`-5.32%` vs `a3e55df0`; **`min` geomean `1.059x`**).
- **`v1` geomean (`5` inputs): `CMP 1.033x → 0.983x`**.
- **`v2` geomean (`8` inputs): `CMP 1.110x → 1.056x`**.
- **`MEM` geomean: `1.118x → 1.115x`**.
- **`SIZ` geomean: `1.137x`** (`4,250,913 B` total, `-3,088 B` vs `a3e55df0`, `0.9949x` of LLVM total).
- **`syn` crossed parity: `0.994x` med / `0.981x` min** (`L_spr 0.2%`, `P_spr 1.6%`).

### Gate

- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 291.1s**.
