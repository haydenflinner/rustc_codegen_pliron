# regex-automata CMP cuts: `Ranges::FactVars` + `regalloc2::regionsplit` bounded flow

Date: 2026-12-21
Base: `dc7c4dfe` (`true_dc7c4dfe.dylib` sha256 `7bc3ba636bccec53df87b848f32afbf12d10422fff11c9032ce631926644afd8`)
Candidate: release dylib sha256 `aba262cfb41f940604ad615f4eb8bf59953a5a7efc0ffabe03ff16c23973c93b`

## Changes (strictly byte-identical)

1. **`pliron-clif-opt/src/ranges.rs` (`FactVars`, `fact_vars`, `invalidate_fact_vars`) + `pliron-clif-opt/src/clifpeep.rs`**:
   - Precomputes `FactVars` (`[Value; 5]`, `u8`) per `edge_fact` / `edge_facts_multi` edge covering the exact superset of values `Ranges::fact` can constrain (`map(c)`, `map(rx)`, `map(ry)`, and the `base` of any `Isub(base, const)` / `Iadd(base, const)` compare operand), plus the per-function union `fact_vars: FxHashSet<Value>`.
   - `Ranges::at_d` skips the `MAX_FACT_HOPS` dominator walk for any value outside `fact_vars`, and skips individual edges whose `FactVars` does not contain `v`.
   - `Ranges::fact` skips `arg_map.get` when `arg_map.is_empty()`.
   - **Correctness catch during 6-crate verification:** the initial draft produced 1 diff in `serde-json` (`Error::io_error_kind`) and 24 in `serde-derive` because `clifpeep` mutates `func` in place while holding a live `Ranges` (`icmpred` rewrote `v619 = icmp eq v435, 0` in place to `v44`, leaving the precomputed `FactVars` filter stale). Added `Ranges::invalidate_fact_vars(&mut self)` and called it in `clifpeep`'s cursor loop whenever `n != prev_n`, restoring exact live inspection on mutated functions while keeping the full speedup on unmutated callers.
2. **`vendor/regalloc2/src/ion/regionsplit.rs` (`Flow::reset`, `Flow::max_flow_bounded`, `try_region_split`)** (logged in `vendor/regalloc2/PLIRON_PATCH.md`):
   - Reuses a single `Flow` across candidate registers via `reset(n)`.
   - Computes `forced` before building edges and skips candidates with `!(forced < limit)` (`limit = best.min(total_s * region_ratio)`).
   - Aborts Dinic early via `max_flow_bounded` once `!(flow as f32 / 4.0 + forced < limit)`.
   - Reuses `free` as `in_r` and updates `best` directly when `cost < limit`.

## Verification

### 6-crate instruction identity (full `.rlib` archives + proc-macro `.dylib`)

| crate | symbols | diffs |
|---|---:|---:|
| `kernels` | 94 | 0 |
| `num-bigint` | 204 | 0 |
| `serde-json` | 228 | 0 |
| `serde-derive` | 2521 | 0 |
| `syn` | 2091 | 0 |
| `regex-automata` | 1529 | 0 |
| **total** | **6667** | **0** |

### 5-pair interleaved wall + CPU A/B (`/usr/bin/time -p`, `PLIRON_STEPCACHE=0`)

| crate | old_w | new_w | dw_med | dw_min | old_c | new_c | dc_med | dc_min |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | 0.340 | 0.370 | +8.82% | +3.03% | 0.850 | 0.860 | +1.18% | +4.94% |
| `num-bigint` | 0.830 | 0.840 | +1.20% | +0.00% | 3.660 | 3.640 | -0.55% | -0.28% |
| `serde-json` | 0.480 | 0.470 | -2.08% | -2.13% | 1.630 | 1.620 | -0.61% | -2.47% |
| `serde-derive` | 2.150 | 2.090 | -2.79% | -0.99% | 11.970 | 11.940 | -0.25% | -1.26% |
| `syn` | 2.520 | 2.560 | +1.59% | -6.10% | 12.650 | 12.570 | -0.63% | -1.13% |
| `regex-automata` | 2.800 | 2.640 | **-5.71%** | **-3.56%** | 13.620 | 13.090 | **-3.89%** | **-2.24%** |

### `regex-automata` `samply` self-sample delta (11,061 -> 11,703 total samples)

- `<pliron_clif_opt::ranges::Ranges>::fact`: 64 -> dropped out of top 30
- `<pliron_clif_opt::ranges::Ranges>::fact::{closure#0}`: 46 -> dropped out of top 30
- `<alloc::collections::btree::map::BTreeMap<LiveRangeKey, LiveRangeIndex>>::range`: 48 -> dropped out of top 30
- `<regalloc2::ion::regionsplit::Flow>::bfs`: 79 -> 58 (-27%)
- `<regalloc2::ion::regionsplit::Flow>::max_flow[_bounded]`: 74 -> 50 (-32%)

Remaining top `regex-automata`-specific self-time targets surfaced by the post-cut profile: `Uses::new` (81), `nocapture::run_with` (65), `Ranges::at_d` (61), `guardelim::run_fn` (56), `Flow::{bfs, max_flow_bounded}` (108 combined).

### Gate

- `python3 harness/gate.py --skip debuginfo`: **passed — 159 jobs in 430.3s**.
