# `jumpthread` Compile-Cost Audit (2026-12-21)

Task: `task_dd5b30e76ecd` (`haydenflinner/cold-pass-cpu`, base `a6dfbec7`).

## Summary

`jumpthread` is the single most expensive CLIF pass on every `ctime-v3` crate (`8.1%–12.7%` of `*pipeline*`, roughly 2× #2 `loadfwd`):

| crate | `*pipeline*` | `jumpthread` | share |
|---|---:|---:|---:|
| `kernels` | 404.1 ms | 51.3 ms | 12.7% |
| `serde-json` | 832.6 ms | 77.1 ms | 9.3% |
| `num-bigint` | 2,650.9 ms | 261.4 ms | 9.9% |
| `syn` | 7,312.9 ms | 681.2 ms | 9.3% |
| `regex-automata` | 8,755.2 ms | 743.6 ms | 8.5% |
| `serde-derive` | 7,778.7 ms | 626.4 ms | 8.1% |

**Verdict:** `jumpthread` does **not** have a runaway O(n²) loop — roughly 90–95% of its time is inherent transformational work (CFG/DomTree rebuilds after real mutations, `round_reuse` body evaluation, `ifconv::resolve_arm`, `deadp` liveness scan, `domcond` DFS). However, the audit uncovered six concrete, 100% instruction-identical waste cuts (redundant `DominatorTree` builds in `NonNull::with_sites`, discarded `fnn0` work, `regions` cloning and dead `edge_facts` in `round_reuse`, eager `Msets` construction in `ifconv`, per-block `Vec<Block>` allocations in `scc_ids`, and late `pure_op` filtering in `bypass_forwarders`).

Implementing those six cuts produced:
- **0 instruction diffs across 6,666 symbols in all 6 crates** (`llvm-objdump -d --no-show-raw-insn`).
- **6/6 median and 6/6 min wins** in 5-pair interleaved `PLIRON_TIMING=1` (`PLIRON_STEPCACHE=0`) runs under host load ~11.9: **`-2.7%` to `-9.8%` median `jumpthread` time**.
- **-17.9% to -22.9% `trivp cand` time** (isolated trace comparison with identical `cones` counts).

## Sub-phase Decomposition

Measured with `PLIRON_TRACE=pliron::jumpthread=info PLIRON_STEPCACHE=0` on release dylib (tracing adds ~20% overhead uniformly):

| phase | `kernels` (102 fns, 310 iters) | `regex-automata` (1,445 fns, 3,897 iters) | `syn` (1,836 fns, 4,393 iters) |
|---|---:|---:|---:|
| `nn+round` | 22.10 ms (31.2%) | 330.68 ms (37.1%) | 322.71 ms (36.5%) |
| `ifconv+bypass` | 20.44 ms (28.9%) | 199.71 ms (22.4%) | 159.58 ms (18.1%) |
| `trivp` | 11.57 ms (16.3%) | 158.99 ms (17.8%) | 184.09 ms (20.8%) |
| `domcond` | 5.33 ms (7.5%) | 61.90 ms (6.9%) | 58.42 ms (6.6%) |
| `merge_chains` | 5.24 ms (7.4%) | 62.38 ms (7.0%) | 74.39 ms (8.4%) |
| `deadp` | 5.15 ms (7.3%) | 61.75 ms (6.9%) | 70.26 ms (8.0%) |
| `fold_null_tests` | 0.99 ms (1.4%) | 17.07 ms (1.9%) | 13.82 ms (1.6%) |
| **sum** | **70.8 ms** | **892.5 ms** | **883.3 ms** |

Additional deterministic counters (pre-fix):
- **`trivp-detail`:**
  - `kernels`: `scan=0.88ms` (3,833 blks), `cand=1.75ms` (`one=1,781`, `rp=1,551`, `cones=1,482`, `rm=259` in `71/310` calls).
  - `regex-automata`: `scan=10.70ms` (46,279 blks), `cand=39.33ms` (max `7.95ms`! `one=27,771`, `rp=21,660`, `cones=16,678`, `rm=6,146` in `862/3,897` calls). Top 4 calls took `5.80 + 4.47 + 1.81 + 1.38 = 13.46ms` (`34%` of `cand` on functions with only 90–109 blocks).
  - `syn`: `scan=12.21ms` (55,017 blks), `cand=22.78ms` (`one=30,513`, `rp=19,394`, `cones=18,902`, `rm=11,338` in `1,107/4,393` calls).
  - The gap between `trivp` total (`158.99ms` / `184.09ms`) and `scan + cand` (`50.03ms` / `34.99ms`) is primarily `cd.get(func)` rebuilding `CFG` + `DominatorTree` at the top of each iteration after `merge_chains`/`ifconv`/`bypass`/`round` mark `cd.stale()`, plus `rm` and tracing overhead.
- **`ifconv` hit rate (`PLIRON_TRACE=pliron::ifconv=info`):**
  - `kernels`: `319/393` calls (`81.2%`) returned `conv=0` (`55.1%` of block scans).
  - `regex-automata`: `4,175/4,907` calls (`85.1%`) returned `conv=0` (`63.9%` of block scans).
  - `syn`: `4,866/5,714` calls (`85.2%`) returned `conv=0` (`67.4%` of block scans).
- **`round_reuse` hit rate:**
  - `kernels`: `212/401` calls with `edits=0`; `6,138` edges evaluated for `632` edits.
  - `regex-automata`: `3,356/5,089` calls (`66%`) with `edits=0`; `73,035` edges evaluated for `4,953` edits (`6.8%`). `1,749/5,300` calls had `edge==0` (exited cleanly).
  - `syn`: `4,192/6,050` calls (`69%`) with `edits=0`; `56,847` edges evaluated for `4,693` edits (`8.3%`).
- **`nnnew > 1ms`:** `8` calls (`13.92ms`, max `3.26ms`) on `regex-automata`; `5` calls (`9.79ms`, max `3.09ms`) on `syn`.

## Knob Ablation (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`)

| knob | `kernels` `jt` (`Δ`) | `kernels` `pipe` | `regex-automata` `jt` (`Δ`) | `regex-automata` `pipe` |
|---|---:|---:|---:|---:|
| default | 49.0 ms | 389.5 ms | 632.3 ms | 7,901.1 ms |
| `PLIRON_TRIVPARAM=0` | 44.2 ms (-4.8) | 390.5 ms | 757.2 ms (+125.0) | 9,614.2 ms |
| `PLIRON_DEADPARAM=0` | 44.7 ms (-4.3) | 449.5 ms | 704.5 ms (+72.2) | 9,206.0 ms |
| `PLIRON_DOMCOND=0` | 42.3 ms (-6.8) | 378.0 ms | 692.3 ms (+60.0) | 9,796.8 ms |
| `PLIRON_IFCONV=0` | 33.3 ms (-15.7) | 379.5 ms | 598.0 ms (-34.3) | 7,643.7 ms |
| `PLIRON_INLINENN=0` | 45.4 ms (-3.7) | 378.1 ms | 830.7 ms (+198.4) | 10,242.3 ms |
| `PLIRON_KBITS=0` | 48.9 ms (-0.2) | 387.1 ms | 657.3 ms (+25.0) | 7,723.9 ms |

Note: single-run timings under contention have noise, but the directional picture is clear: `trivp`, `deadp`, `domcond`, and `inlinenn` are all net compile-time wins on large crates (turning them off slows down the rest of `jumpthread` and the pipeline by leaving dead params/blocks alive). Only `ifconv` costs more inside `jumpthread` than it saves downstream (`ic2` rose only `17.0 -> 20.5ms` on `kernels` and dropped `352.4 -> 343.8ms` on `regex-automata`).

## Waste Cuts Implemented

All six changes are pure waste elimination in `pliron-clif-opt/src/jumpthread.rs` and `pliron-clif-opt/src/ifconv.rs` with zero behavioral change:

1. **Reuse caller's `DominatorTree` in `NonNull` (`jumpthread.rs`).** `NonNull::with_sites` previously built a brand-new `DominatorTree::with_function(func, cfg)` whenever `!sites.is_empty()`. `round_reuse` never calls `is_m_at`, and both `fnn` and `fold_nulls_late_cd` already hold a fresh `(c, d)` from `cd.get(func)` (and `fold_null_tests_cd` already extracted `dt_ext`). Added `NonNull::with_sites_nodt` and `dt_ext: Option<&DominatorTree>` forwarding through `is_m_at_dt` / `is_deps_at` / `site_covers`. Public `NonNull::with_sites` and `is_m_at` signatures are unchanged.
2. **Reuse `fnn0` proof set and skip duplicate exit `fnn` (`jumpthread.rs`).** When `PLIRON_INLINENN` runs `fnn0` with `k0 == 0` and `merge_chains` makes no changes (`!cd.is_stale()`), `run_rnn_cd` seeds `nn_params` from `fnn0`'s moved `nn.params` (avoiding a rebuild on iter 0's `round`). If the loop also converges with zero mutations (`!mutated_since_fnn0`), exit `fnn` is skipped (`fnn_cur = Some(0)`).
3. **`round_reuse` borrow + dead `edge_facts` skip (`jumpthread.rs`).** Borrow `&[Block]` from `regions` instead of cloning `Vec<Block>` on every candidate edge (only `.to_vec()` when constructing `repair`). Skip `edge_facts` / `facts_at` / `urange` when `argv.len() <= env.len()` (no non-constant incoming args — `fs` is only read inside `if !env.contains_key(&p)`).
4. **Lazy `Msets` in `ifconv.rs`.** Defer populating `children: FxHashMap<Block, Vec<Block>>` until the first `msets.get(func, domtree, m)` call (`ready: bool` flag), avoiding the full-function `domtree.idom` pass on the ~85% of calls that never reach a matching diamond.
5. **Flat `pred_buf` in `scc_ids` (`jumpthread.rs`).** Replace per-block `cfg.pred_iter(b).map(|p| p.block).collect::<Vec<Block>>()` inside Tarjan's stack with one reusable `pred_buf: Vec<Block>` and `(lo, hi)` slice bounds.
6. **Pre-check `pure_op` in `bypass_forwarders` (`jumpthread.rs`).** Require `pure_op` in `has_fwd` (skips `escaping` + `uses` `SecondaryMap` allocation and full-function scan when no `jump` block is pure) and before allocating `body: Vec<Inst>` / `local: FxHashMap`.

## Verification

Dylibs (release profile, macOS arm64):
- `HEAD` (`a6dfbec7`): `sha256 f59df36e161d4aaa7581c26b0a7ef3f64c8135cf1071c807ccd32f1dfbd1a389`
- `NEW` (`a6dfbec7` + fixes): `sha256 91ef386fb7775d4e49975da22da732d37ae3d3cec7a2f3dbb194dce947f5b8ff`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 94 / 94 | 0 |
| `serde-json` | 227 / 227 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

*(Note: an earlier comparison against a pre-existing `target/release` dylib `038d563c...` built at `a3e55df0` showed `bidirectional_merge` inlined differently because `a2112a13` (`PLIRON_INLINE_TWOPASS_ZERO_WARM`) had landed between `a3e55df0` and `a6dfbec7`. Rebuilding true `HEAD` `a6dfbec7` confirmed 0/6,666 diffs.)*

### 5-Pair Interleaved Timing (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`, load avg 11.90)

| crate | `jt` HEAD (min/med) | `jt` NEW (min/med) | `med%` | `min%` | `jtr` H→N | `pipe` `med%` |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 46.8 / 47.5 ms | 44.0 / 45.3 ms | -4.6% | -6.1% | 3.0 → 2.8 ms | -0.47% |
| `serde-json` | 74.2 / 78.0 ms | 68.6 / 73.9 ms | -5.3% | -7.6% | 7.5 → 7.1 ms | +0.39% |
| `num-bigint` | 222.5 / 240.5 ms | 198.7 / 217.1 ms | -9.8% | -10.7% | 27.7 → 25.5 ms | -1.16% |
| `syn` | 552.9 / 601.5 ms | 550.7 / 562.3 ms | -6.5% | -0.4% | 68.8 → 69.6 ms | -0.13% |
| `regex-automata` | 643.7 / 741.6 ms | 639.7 / 669.3 ms | -9.7% | -0.6% | 72.7 → 72.6 ms | -6.46% |
| `serde-derive` | 493.3 / 558.7 ms | 490.9 / 543.7 ms | -2.7% | -0.5% | 69.1 → 70.4 ms | -3.53% |

### Isolated `trivp cand` Trace Check (`cones` exact-equal)

| crate | `cones` | `cand` HEAD | `cand` NEW | delta | max call |
|---|---:|---:|---:|---:|---:|
| `num-bigint` | 2,946 | 5.12 ms | 4.06 ms | -20.7% | 0.15 → 0.15 ms |
| `regex-automata` | 16,690 | 34.51 ms | 26.61 ms | -22.9% | 8.60 → 3.64 ms |
| `syn` | 18,910 | 19.78 ms | 16.24 ms | -17.9% | 0.30 → 0.28 ms |

In `PLIRON_TRACE=pliron::jumpthread=info` HEAD→NEW comparisons, `nnnew > 1ms` dropped `6 (15.7ms) → 4 (8.6ms)` on `regex-automata`, `fold_null_tests` dropped `17.86 → 15.41ms` (-13.7%), and `ifconv+bypass` dropped across all 3 traced crates (`kernels` -6.4%, `num-bigint` -14.3%, `regex-automata` -21.8%).

### Unit Tests & Gate

- `cargo test -p pliron-clif-opt --lib -- jumpthread ifconv`: 14/14 passed.
- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 244.9s** (incl. `unit`, `unit:waffle`, `wasm_smoke`, `fuzzreg`, `rafuzz`).
- x64 (`big-vps`): deferred (coordinator is monitoring load).

## Remaining Follow-ups (Out of Scope for Byte-Identical Round)

1. **`reads_param_cone` DAG revisits (`jumpthread.rs:5189`):** currently returns `Cone::Overflow` on *any* revisit (`sc.marks[wi] == e`), not just cycles. Fixing this to distinguish DAG diamonds from cycles changes codegen and requires a default-off knob + corpus/runtime evaluation.
2. **Tighter `ifconv` `ic_dirty`:** `trivp` / `deadp` currently set `changed = true`, retriggering `ifconv::run` even when no arm became pure (only `remove_unused_notrap_loads`, `domcond`, `bypass`, `round`, or `unreach` can enable a diamond). Could cut more of the ~85% zero-conv calls, but needs a careful proof that no fold is missed.
3. **`trivp` `cones` / `trivp_inc` retention:** `ifconv` clears `trivp_inc` wholesale whenever `ic > 0`, contributing to the 109-block `regex-automata` outlier (`cones=806`).
4. **`Users::build` scoping:** `round_reuse` builds a full-function block-to-block def-use index even when only 1–3 merge blocks `b` are queried per round.
