# `PLIRON_BCHECK_SKIP_REVSUB` default-on & `TAILDUP` epilogue-duplication attribution (2026-12-21)

Follow-up to `docs/history/2026-12-21-num-bigint-serde-json-siz-and-celim0.md` (on top of `7058d177`, which enabled `PLIRON_TAILMERGE_STORE=1` and brought `ctime-v3` `SIZ` from `1.1706x` down to `1.1636x`).

Build provenance (macOS ARM64, release dylib):
- `bcheck.rs` default-off (`PLIRON_BCHECK_SKIP_REVSUB`): `0725b6ad3fedbac021ec7c353c6344d92fdb6b89595c18938679ca4042135415` (before removing `LazyLock` from `skip_revsub_on()`; re-verified after removing `LazyLock` with `stepcache` on `num-bigint`: `def 169,304 -> revsub 165,336 -> def2 169,304`).

---

## 1. Targeted `slice::reverse` skip in `bcheck.rs` (`PLIRON_BCHECK_SKIP_REVSUB`)

Instead of running full `celim0` globally ahead of `bcheck` (which perturbed `dijkstra::with_dynamic_goal`'s `sift_down` loop for `+2.2%` insns on `petgraph_alloc`), `bcheck.rs` directly skips bounds checks proven unconditionally true by a single-predecessor header test guaranteeing `0 <= iv < bound` (hence `bound >= 1` and zero wrap):
- `(bound - 1) - iv < bound` (`isub(bound, 1)` or `iadd(bound, -1)`)
- `(bound - iv) - 1 < bound` (`isub` or `iadd(-1)`)
- `bound - iv <= bound` (unsigned `<=`)

All types must match; latch-only tests are rejected (`bound == 0` would wrap `(0 - 1) - 0`); `total_checks` is decremented when a skipped check targets a cold block. Regression unit test: `bcheck::tests::bcheck_skips_revsub_tautology` (positive shapes `0..=3`, negative `(bound - 2) - iv < bound` shape `4`, negative latch-only shape `5`).

Also caught and fixed a `stepcache` invalidation bug on `skip_revsub_on()`: caching `pliron_cfg::env_is(...)` in a `static LazyLock<bool>` prevented `stepcache`'s per-function `reads` recorder from seeing the env read after the first function in the process. Calling `pliron_cfg::env_is` directly fixed invalidation (`num-bigint`: `def 169,304 -> revsub 165,336 -> def2 169,304`). *(Note: `ubound_on()` and `diamond_on()` in `bcheck.rs` use the same `LazyLock` pattern and should be un-cached separately.)*

### 14-crate `ctime-v3` exact text bytes (`--runs 1`, `PLIRON_STEPCACHE=0`)

| Crate | LLVM B | `def` B | `revsub` B | Δ B | `def/L` | `rs/L` |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 36,456 | 35,880 | **`-576`** | `1.2371` | `1.2176` |
| `kernels-wasm` | 27,483 | 31,093 | 30,156 | **`-937`** | `1.1314` | **`1.0973`** |
| `regex-syntax` | 218,052 | 260,520 | 259,544 | **`-976`** | `1.1948` | `1.1903` |
| `regex-wasm` | 207,567 | 240,235 | 239,406 | **`-829`** | `1.1574` | `1.1534` |
| `syn` | 1,013,504 | 753,792 | 753,792 | `+0` | `0.7437` | `0.7437` |
| `aho-corasick` | 120,824 | 158,444 | 158,236 | **`-208`** | `1.3114` | `1.3096` |
| `regex-automata` | 503,816 | 679,954 | 678,530 | **`-1,424`** | `1.3496` | `1.3468` |
| `gimli` | 60,348 | 52,376 | 52,376 | `+0` | `0.8679` | `0.8679` |
| `serde-derive` | 1,865,008 | 1,826,416 | 1,826,416 | `+0` | `0.9793` | `0.9793` |
| `serde-json` | 60,048 | 86,656 | 86,656 | `+0` | `1.4431` | `1.4431` |
| `miniz-oxide` | 37,756 | 48,848 | 48,848 | `+0` | `1.2938` | `1.2938` |
| `num-bigint` | 121,428 | 169,304 | 165,336 | **`-3,968`** | `1.3943` | **`1.3616`** |
| `unicode-norm` | 3,852 | 4,596 | 4,596 | `+0` | `1.1931` | `1.1931` |
| `futures-util` | 3,692 | 4,580 | 4,580 | `+0` | `1.2405` | `1.2405` |
| **Total / geomean** | **4,272,846** | **4,353,270** | **4,344,352** | **`-8,918`** | **`1.1636`** | **`1.1569`** |

- All **17/17** `bcheck` versionings in `num-bigint` were skipped (`0` remaining). Zero crates grew.
- `v1` SIZ `1.076 -> 1.064x`, `v2` SIZ `1.104 -> 1.096x`.

### Runtime verification
- **`bench/appbench-ext` 5/5 (8 rounds interleaved):** geomean `wall 1.025 -> 1.027x`, `ins 1.084 -> 1.085x`, `cyc 1.022 -> 1.026x`; **`petgraph_alloc` `1.139 -> 1.137x` ins** (`1.079 -> 1.084x` wall, `1.052 -> 1.054x` cyc — zero perturbation!).
- **`bench/heldout` 7/7 (5 rounds interleaved):** geomean `wall 0.993x`, `ins 1.000x`, `cyc 0.995x` (`pulldown-cmark 1.001x`, `regex 1.000x`, `rust-compression 1.000x`, `rust-json 1.000x`, `rust-protobuf 1.000x`, `rust-html-rewriter 0.998x`, `blind-sig 1.002x` ins).
- **`wasmbench.wasm`:** `108,517 -> 107,580 B` (**`-937 B`, `-0.86%`**). 16-kernel V8 (`--perturb=4`, vs default): `0.999 -> 1.001x` (`sortw +1.6% [0.1%..2.8%]`, `strwork -0.7%`, `tokenize -0.7%`; 14/16 within `[-0.2%, +0.4%]`).

Off switch: `PLIRON_BCHECK_SKIP_REVSUB=0`.

---

## 2. `TAILDUP` size-cost attribution (`+27,588 B` across 3 crates)

Sub-knob sweep at `7058d177 + revsub off` (`PLIRON_STEPCACHE=0`, exact `__text` bytes):

| Knob | `num-bigint` | `serde-json` | `regex-automata` | `miniz-oxide` |
|---|---:|---:|---:|---:|
| `base` | `169,304` | `86,632` | `679,954` | `48,848` |
| `PLIRON_TAILDUP=0` | **`-5,268`** | **`-3,308`** | **`-19,012`** | **`-720`** |
| `PLIRON_TAILDUP_BRIF=0` | `+0` | `+0` | `+0` | `+0` |
| `PLIRON_TAILDUP_ESCAPE=0` | `+0` | `+0` | `+0` | `+0` |
| `PLIRON_TAILDUP_EDGE=0` | `+0` | `+0` | `+0` | `+0` |
| `PLIRON_TAILDUP_STORE=0` | `+0` | `+0` | `+0` | `+0` |
| `PLIRON_TAILDUP_LATCH=0` | `+0` | `+0` | `+0` | `+0` |
| `PLIRON_TAILDUP_COLD=1` | `-540` | `+208` | `+0` | `+0` |
| `PLIRON_TAILDUP_BUDGET=16` | `-48` | `-16` | `-1,120` | `-64` |
| `PLIRON_TAILDUP_BUDGET=32` | `-12` | `+0` | `-432` | `-16` |
| `PLIRON_TAILDUP_BUDGET=64` | `+0` | `+0` | `-96` | `+0` |

**Root cause: callee-saved epilogue duplication on plain `jump -> return` blocks.**
- `PLIRON_TAILDUP_{BRIF,ESCAPE,EDGE,STORE}` are all off by default. `PLIRON_TRACE=pliron::taildup=debug` confirmed **100%** of clones are `edge 0` (`jump -> return`): `429` clones in `num-bigint`, `483` in `serde-json`, `2,550` in `regex-automata`.
- Measuring ARM64 instruction counts (`TD=1` vs `TD=0`):

| Crate | Δ bytes | Δ insns | Δ `ret` | Δ `ldp` | Δ `stp` | Δ `b` | B / extra `ret` | `ldp` / extra `ret` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-automata` | **`+19,012`** | `+4,422` | **`+1,047`** | **`+3,149`** | `-170` | `-690` | **`18.2 B`** | **`3.01`** |
| `num-bigint` | **`+5,268`** | `+1,271` | **`+253`** | **`+908`** | `+12` | `-205` | **`20.8 B`** | **`3.59`** |
| `serde-json` | **`+3,308`** | `+864` | **`+213`** | **`+556`** | `+7` | `-191` | **`15.5 B`** | **`2.61`** |
| **3-crate total** | **`+27,588`** | **`+6,557`** | **`+1,513`** | **`+4,613`** | `-151` | `-1,086` | **`18.2 B`** | **`3.05`** |

Each duplicated `return` block replaces one `b .Lret` (`4 B`) with up to 4 non-`iconst` insts **plus** a full callee-saved register restore epilogue (`~3.05 ldp`s + `add sp` + `ret` = **`18.2 B` net per extra `ret`**).

### Clean next step for `TAILDUP`
1. **Preferred (post-regalloc, target-aware):** merge identical non-trivial epilogue tails (`ldp ...; add sp; ret`) in `vcode.rs` after regalloc, when the exact callee-saved restore sequence is known — preserves `tailrec` (`fib`) and leaf `ret` duplication (where `ret` is `4 B`, equal to `b`).
2. **Alternative (CLIF-side in `taildup.rs`):** skip `return` duplication in non-leaf functions (`has_call`, preserving self-recursive `call; return` blocks for `tailrec`) when `!target.is_wasm()` (wasm `return` has zero epilogue).
