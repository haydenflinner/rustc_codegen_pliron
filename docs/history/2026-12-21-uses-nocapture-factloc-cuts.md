# `regex-automata` follow-up CMP cuts: `Uses::build`, `nocapture::run_with`, `Ranges::FactLoc`

Date: 2026-12-21
Base: `a75e9eed` (`true_a75e9eed.dylib` sha256 `aba262cfb41f940604ad615f4eb8bf59953a5a7efc0ffabe03ff16c23973c93b`)
Candidate: release dylib sha256 `6805744277fa4554029e92aaa8297fc024e0efca0dd5c5edd2bffebf5c1ae134`

## Changes (strictly byte-identical)

1. **`pliron-clif-opt/src/uses.rs` (`Uses::build`)**:
   - Replaced the single-pass 12-byte/use `(u32, Block, Inst)` staging `pairs` `Vec` (which grew repeatedly via `RawVecInner::finish_grow`) with a two-pass histogram + direct CSR scatter into `flat`, plus an early return when `total == 0`.
2. **`pliron-ir-opt/src/nocapture.rs` (`run_with`)**:
   - Hoisted all 15 `OpTypeId`s outside the function loop and called `Operation::op_type_id(op, ctx)` once per op instead of up to 14 `is_op::<T>` calls.
   - Removed the per-result `srcs: Vec<Value>` heap allocation by iterating `d.operands(ctx)` directly.
   - Removed duplicate `Operation::get_op::<CallOp>` / `st.intrinsics.get(op)` lookups and `args.clone()`.
3. **`pliron-clif-opt/src/ranges.rs` (`FactLoc`, `at_d`)**:
   - Upgraded `fact_vars: FxHashSet<Value>` to `FxHashMap<Value, FactLoc>` (`One(Block)` / `Many(u32)` using multi-pred `FactVars` intersection).
   - For `One(fb)`, `at_d` skips hashing `edge_fact` / `edge_facts_multi` on intermediate dominator hops and exits as soon as `fb` is handled. For `Many(n)`, `at_d` exits as soon as all `n` distinct fact blocks are handled. Unchanged live fallback when `!fact_vars_valid` (after `clifpeep` mutation).
   - Guarded the 8-hop `param_src` loop on `!self.param_src.is_empty()`.
4. **`docs/history/2026-12-21-r10-decision-invariant-audit.md`**:
   - Added row #11 recording the `clifpeep` / `Ranges` stale-invalidation catch (`a75e9eed`) as an R10-genus mutation-without-invalidation bug.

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
| `kernels` | 0.390 | 0.370 | -5.13% | +6.06% | 0.880 | 0.850 | -3.41% | +2.50% |
| `num-bigint` | 0.840 | 0.850 | +1.19% | -2.53% | 3.670 | 3.640 | -0.82% | -0.28% |
| `serde-json` | 0.540 | 0.490 | **-9.26%** | **-5.77%** | 1.740 | 1.670 | **-4.02%** | **-4.79%** |
| `serde-derive` *(initial)* | 2.210 | 2.450 | +10.86% | +8.54% | 11.880 | 11.960 | +0.67% | -0.08% |
| `serde-derive` *(re-check)* | 2.020 | 2.010 | -0.50% | +0.00% | 11.800 | 11.860 | +0.51% | +0.77% |
| `syn` | 2.470 | 2.270 | **-8.10%** | **-8.00%** | 11.970 | 11.710 | **-2.17%** | **-0.68%** |
| `regex-automata` | 2.450 | 2.390 | **-2.45%** | **-1.26%** | 12.550 | 12.390 | **-1.27%** | **-1.45%** |

### `regex-automata` `samply` self-sample delta (`a75e9eed` 11,703 -> candidate 11,290 total samples)

- `<pliron_clif_opt::ranges::Ranges>::at_d`: 61 -> dropped out of top 30
- `<pliron_clif_opt::uses::Uses>::new`: 81 -> 70 (-14%)
- `_platform_memmove`: 296 -> 245 (-17%)
- `_rjem_malloc`: 143 -> 105 (-27%)
- `pliron_ir_opt::nocapture::run_with`: 65 -> 63 (self largely in `solve_mask_fixpoint` / `slot_loads` / operand walks)

Remaining top `regex-automata`-specific self-time targets: `Flow::{max_flow_bounded, bfs}` (74 + 64 = 138), `Uses::new` (70), `compact_ir_pools` (65), `guardelim::run_fn` (63), `nocapture::run_with` (63).

### Gate

- `python3 harness/gate.py --skip debuginfo`: **passed — 159 jobs in 323.4s**.
