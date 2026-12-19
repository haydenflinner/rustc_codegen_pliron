# 2026-12-19 (Round 14) — `lutcorr` `copy_trampoline` (`gimli` `-21.6%` total), `MEMFAST_SMALLFN_MAX=2` rejected, Linux single-arena decay proof, `TAILDUP` cold-gate closed

## 1. `PLIRON_MEMFAST_SMALLFN_MAX=2` — Validated and **NOT** flipped (`d77093ee` stays default-off)

`are-we-fast-yet`/sightglass sources are not checked out in this worktree, so we validated `PLIRON_MEMFAST_SMALLFN_MAX=2` against the 8 real-app PMU suite on `big-vps` (`/persist/pliron/appbench`, `perf stat` median of 3 interleaved runs, exact `instructions` + checksums):

- `base .text = 3,253,959 B` → `max2 .text = 3,251,639 B` (`-2,320 B`, `-0.07%`)

| workload | insns delta | cycles delta (load 6.0) | checksum |
|---|---:|---:|---|
| `syn_parse` | `+0.002%` | `+3.05%` | OK |
| **`serde_json`** | **`+0.738%`** | `-18.02%` | OK |
| `toml_roundtrip` | `-0.008%` | `-11.02%` | OK |
| `regex_search` | `+0.008%` | `+13.40%` | OK |
| `flate2_deflate` | `-0.004%` | `+5.60%` | OK |
| `sha256` | `+0.002%` | `-3.06%` | OK |
| `tiny_skia_2d` | `-0.021%` | `+0.80%` | OK |
| **`hashbrown_100k`** | **`+0.459%`** | `+3.72%` | OK |

(`kernels` and `kernels-wasm` are `+0 B` byte-identical at `max2`.) Exact instruction regressions on `serde_json` (`+0.738%`) and `hashbrown_100k` (`+0.459%`) prove `small_fn` is load-bearing when a small hot function has `> 2` runtime-size `memcpy`/`memmove` calls. Kept `PLIRON_MEMFAST_SMALLFN_MAX` default-off; scratch `/root/appbench-mfmax` removed.

## 2. `lutcorr::copy_trampoline` — Landed (`9e5802e3`, default-on via `PLIRON_LUTCORR`, gate 159/159 green)

`PLIRON_SROA_WHYFN=static_string` showed all 5 remaining `gimli` `static_string` functions (`DwOp`, `DwAt`, `DwForm`, `DwLang`, `DwTag`) had their 16-byte `&str` temp alloca refused by `sroa`'s `perslice (all passthrough)` heuristic, leaving:
- case arms: `store *tmp <- ptr; gep(tmp, 8); store *(tmp+8) <- len; br ^copy_blk()`
- `^copy_blk`: `load *tmp; load *(tmp+8); store *out0; store *out1; llvm.lifetime.end(tmp); br ^join()`
- `^default`: `store *out0 <- null; store *out1 <- 0; llvm.lifetime.end(tmp); br ^join()`

Added `copy_trampoline` (plus `slot_of` / `addr_op_local_to` / `is_lifetime_end_of`) in `pliron-ir-opt/src/lutcorr.rs`:
- Requires every bypassed source base to be a local `AllocaOp` ended by `llvm.lifetime.end` inside `copy_blk`.
- Rejects any `LoadOp` from `src_bases` after a potentially aliasing non-alloca store (`seen_may_alias_store`).
- Added unit test `lutcorr::tests::folds_copy_trampoline` (5/5 `lutcorr` tests pass).

**Results**:
- **`gimli`: `70,844 -> 65,836 B` (`-5,008 B` on top of R13's `-13,078 B`; `-18,086 B` / `-21.55%` total from `83,922 B`, `1.390x -> 1.090x`!)** — newly folding `DwOp::static_string`, `DwAte::Display::fmt`, `DwEhPe::Display::fmt`, `DwCfa::Display::fmt` (11 total folded functions in `gimli`).
- Other 7/8 `ctime-v2` inputs: byte-identical (`+0 B` vs R13), zero panics.
- `DwForm::static_string` and `DwLang::static_string` have the same trampoline shape, only exceeding `MAX_N = 4096` because of sparse `i16` vendor ranges (`0x1f20..`, `0x2001..`).
- `PLIRON_PROFILE=release python3 harness/gate.py`: **159/159 green in 759.5 s**.

**Fresh macOS `ctime-v2` (`9e5802e3`, `--runs 2`)**:

| input | CMP | MEM | SIZ |
|---|---:|---:|---:|
| `kernels` | `2.440` (`773/317ms`) | `1.233` (`183.4/148.8M`) | `1.285` (`37,596/29,260B`) |
| `kernels-wasm` | `0.849` (`327/386ms`) | `1.187` (`152.5/128.4M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | `0.998` (`1069/1071ms`) | `1.294` (`374.8/289.7M`) | `1.236` (`277,936/224,792B`) |
| `regex-wasm` | `0.833` (`1539/1848ms`) | `1.183` (`300.7/254.1M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.086` (`2576/2372ms`) | **`1.012`** (`620.0/612.9M`) | **`0.815`** (`819,400/1,005,456B`) |
| `aho-corasick` | `0.993` (`725/730ms`) | `1.330` (`342.5/257.4M`) | `1.291` (`169,400/131,220B`) |
| `regex-automata` | `1.347` (`2938/2181ms`) | `1.349` (`739.5/548.2M`) | `1.454` (`745,740/512,956B`) |
| `gimli` | `1.043` (`1135/1089ms`) | **`1.024`** (`340.1/332.0M`) | **`1.090`** (`65,836/60,396B`) |
| **`v2` geomean** | `1.127` | **`1.195`** (worst axis) | **`1.177`** (was `1.188` R13, `1.216` R12) |
| **`v1` geomean** | `1.133` | `1.178` | **`1.125`** |

## 3. Linux dirty-page retention attribution (`big-vps`) — Closed as architectural trade

Measured `tcache:false`, `PLIRON_PAR=1`, `PLIRON_PAR=1 PLIRON_CGU_INFLIGHT=1`, `± MALLOC_CONF=dirty_decay_ms:0`, and `PLIRON_FNPOOL_CAP=1` (`wait4` `ru_maxrss`):

| crate | `llvm` | `base` | `tc0` | `par1-inf1` | `par1-inf1-d0` | `d0` (parallel) | `fnpool1` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` | `234.7` | `403.3` (`1.718x`) | `399.3` (`-4.1`) | `377.4` (`-25.9`) | `267.8` (`-135.5`, `1.141x`) | `273.2` (`-130.2`, `1.164x`, `5.06s`) | `376.6` (`-26.8`) |
| `regex-automata` | `387.2` | `663.2` (`1.713x`) | `669.5` (`+6.3`) | `644.2` (`-19.0`) | `452.8` (`-210.4`, `1.170x`) | `452.4` (`-210.7`, `1.169x`, `14.41s`) | `616.0` (`-47.2`) |
| `syn` | `309.2` | `589.2` (`1.905x`) | `595.8` (`+6.6`) | `521.7` (`-67.4`) | `413.9` (`-175.2`, `1.339x`) | `429.7` (`-159.5`, `1.390x`, `10.99s`) | `546.9` (`-42.3`) |

- **`tcache:false` is noise (`-4.1 / +6.3 / +6.6 MiB`)** — not jemalloc tcache.
- **Even fully serial `par1-inf1` retains `109.6 MiB` (`regex-syntax`), `191.4 MiB` (`regex-automata`), and `107.8 MiB` (`syn`)** of dirty pages vs `par1-inf1-d0` — matching full-parallel `d0` (`273.2` vs `267.8`, `452.4` vs `452.8`, `429.7` vs `413.9`).
- **Conclusion**: it is single-arena 10 s `dirty_decay_ms` retention of sequential freed transient allocations across passes/lowering/Cranelift/`regalloc2`, **not** cross-thread arena fragmentation. A worker-local scratch-pool allocator *could* reclaim most of `-108..-191 MiB` without `d0`'s `madvise` cost, but routing transient `Vec`/`FxHashMap`/Cranelift/`regalloc2` allocations through custom pools spans 4 crates and has zero macOS payoff — documented and closed.

## 4. `PLIRON_TAILDUP_COLD` / `PLIRON_TAILDUP_BUDGET` (`ctime-v2`) — Closed

`PLIRON_TAILDUP_COLD=1` already exists (default-off) in `pliron-clif-opt/src/taildup.rs:977`. Sweep across all 8 `ctime-v2` inputs:

| input | `def` | `cold1` | `bud48` | `bud32` | `bud16` | `off` |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | `37,596` | `+16` | `+0` | `+0` | `+0` | `-668` |
| `kernels-wasm` | `32,082` | `-4` | `+0` | `+0` | `+0` | `-8` |
| `regex-syntax` | `277,936` | `+16` | `+0` | `+0` | `-32` | `-4,984` |
| `regex-wasm` | `241,662` | `-15` | `+0` | `+0` | `+0` | `+375` |
| `syn` | `819,400` | `-192` | `+0` | `+0` | `-112` | `-22,228` |
| `aho-corasick` | `169,400` | `-112` | `+0` | `+0` | `+0` | `-4,144` |
| `regex-automata` | `745,740` | `-160` | `-368` | `-752` | `-1,536` | `-21,028` |
| `gimli` | `65,836` | `-64` | `+0` | `+0` | `-80` | `+1,184` |

`cold1` captures `<1%` (`-160 B`) of `TAILDUP=0`'s `-21,028 B` on `regex-automata`; even `bud16` captures only `7.3%` (`-1,536 B`). The size comes from non-cold small-budget sites across many functions (and `TAILDUP=0` grows `gimli +1,184 B` and `regex-wasm +375 B`). Closed without changes.

## Remaining Endgame Picture

- **Worst `v2` axis is `MEM 1.195x`** (`regex-automata 1.349x`, `aho-corasick 1.330x`, `regex-syntax 1.294x`; `syn 1.012x`, `gimli 1.024x`).
- **`SIZ` improved to `1.177x`** (`v1 1.125x`, `gimli 1.090x`). The lone outlier is `regex-automata` (`1.454x`, `+233 KB`, dominated by `PikeVM::search_imp`, `dfa::search::find_fwd`, `hybrid::search::find_{fwd,rev}`, `BoundedBacktracker::search_imp`).
- Next worthwhile SIZ lever: range-splitting `lutcorr` for sparse `i16` enums exceeding `MAX_N = 4096` (catches `DwForm`/`DwLang::static_string` + `Display::fmt`, `~2.6–4 KB` on `gimli`, plus similar crates) and examining `regex-automata`'s `PikeVM`/`dfa`/`hybrid` matched-function gap.
