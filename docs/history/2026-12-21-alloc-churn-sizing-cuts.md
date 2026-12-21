# Allocation-churn sizing cuts: `dse`, `vmap`/`proots`, `linked_list::collect_vec`, `guardelim`, `Ranges::new`

Date: 2026-12-21
Base: `2d8e925e` (`true_2d8e925e.dylib` sha256 `eeb95f917f314d3458a215b8a24d9c9d7ceaf423e1ae5b333b009412b733abb6`, built before rebase pulled `ce1c9543`)
Candidate: release dylib sha256 `c84344dedfbc2c911025086ce4339960d0646997bdabda4ada1946e73f2cfce7`

## Changes (strictly byte-identical)

1. **`pliron-clif-opt/src/dse.rs` (`dse::run`, `Demands::union`)**:
   - In the fixpoint merge, clone the first successor `inn[s0]` directly (with `d.top_non_stack |= ret_exit`) instead of starting empty and rehashing every entry through `Demands::union` plus `cov.clone()`.
   - Pre-reserve `self.locs` in `Demands::union` when `self.locs.is_empty()`.
2. **`pliron-clif-opt/src/vmap.rs` (`EMap::reserve_slots`) + `pliron-clif-opt/src/proots.rs`**:
   - Added capacity-only `EMap::reserve_slots(&mut self, cap)` (no `resize_with` / zero-init).
   - Called `memo.reserve_slots(func.dfg.num_values().min(4096))` when `memo.is_empty()` in `key_of` and `vhn`.
   - Sized `affine_nf`'s `aff` to `affs.len()` and `nf` to `max_idx + 1`.
   - Sized `facts_cfg`'s `reach`, `stack`, `f.edge`, and `f.detail` from `func.dfg.num_blocks().min(2048)`.
3. **`vendor/pliron/src/linked_list.rs` (`collect_vec`)** (logged in `vendor/pliron/PLIRON_PATCH.md`):
   - Returned `Vec::new()` for empty lists, `vec![head]` for single-element lists, and `Vec::with_capacity(16)` before `extend_vec` for 2+ elements to eliminate `0 -> 4 -> 8 -> 16` `do_rallocx` cascades in `inline::{ops, blocks}` and `BasicBlock::collect_vec`.
4. **`pliron-ir-opt/src/guardelim.rs` (`run_fn`)**:
   - Pre-sized `bops`, `preds`, and `reach` to `bs.len()`.
   - Hoisted `StoreOp`, `LoadOp`, `CallIntrinsicOp`, and `GetElementPtrOp` `OpTypeId`s outside the loop and called `Operation::op_type_id(op, ctx)` once per op.
5. **`pliron-clif-opt/src/ranges.rs` (`Ranges::new`)**:
   - Pre-sized `edge_fact` (`nb / 2`), `fact_vars` (`nb`), `param_src` (`nb / 2`), and `param_incoming` (`nb / 2`) from `func.dfg.num_blocks().min(4096)`.

## Verification

> Note on baseline comparison: `target/tmp/true_2d8e925e.dylib` was captured prior to the previous rebase pulling `ce1c9543` (`Enable PLIRON_MEMCPYOPT_PW_LOOP and PLIRON_DEMANDED_BOR by default`). The identity check and A/B timing below pass `PLIRON_MEMCPYOPT_PW_LOOP=0 PLIRON_DEMANDED_BOR=0` to both sides for an exact apples-to-apples comparison. (The first run without those flags showed 4,291 diffs solely from `ce1c9543`, confirmed by `PLIRON_GUARDELIM=0` and `PLIRON_DSE=0` still diverging at `ss8 = explicit_slot 48 vs 24` in `k_strwork`.)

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

6/6 CPU median wins and 6/6 CPU minimum wins:

| crate | old_w | new_w | dw_med | dw_min | old_c | new_c | dc_med | dc_min |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | 0.340 | 0.320 | -5.88% | -3.03% | 0.810 | 0.790 | **-2.47%** | **-2.50%** |
| `num-bigint` | 0.760 | 0.770 | +1.32% | +1.37% | 3.550 | 3.530 | **-0.56%** | **-1.13%** |
| `serde-json` | 0.450 | 0.450 | +0.00% | +0.00% | 1.570 | 1.540 | **-1.91%** | **-1.94%** |
| `serde-derive` | 2.000 | 1.980 | -1.00% | -1.02% | 11.850 | 11.730 | **-1.01%** | **-1.02%** |
| `syn` | 2.030 | 2.010 | -0.99% | +0.00% | 11.560 | 11.450 | **-0.95%** | **-1.30%** |
| `regex-automata` | 2.430 | 2.430 | +0.00% | -1.24% | 12.610 | 12.480 | **-1.03%** | **-1.12%** |

### `regex-automata` `samply` delta (11,228 -> 11,981 total samples)

- `reserve_rehash` top 3 targets all dropped out of the top 12: `dse::Demands::union` (16 -> gone), `guardelim::run_fn` (11 -> gone), `ranges::Ranges::new` (10 -> gone).
- `reserve_rehash` normalized rate: `344 / 11,228` (3.06%) -> `344 / 11,981` (2.87%).
- `do_rallocx`: 334 -> 283 (-15%).
- `_rjem_malloc`: 139 -> 128 (-8%).
- Remaining `reserve_rehash` tail is now flat (~6–10 samples each): `sroa::accesses_m` (10), `callgvn::run_fn` (10), `edgespec::W::fin_edge` (9), `taildup::run_opts` (8), `loadfwd::isolated_escapes_x` (8), `nocapture::run_with` (7), `loadfwd::transfer` (7), `edgefwd::run` (7), `clifpeep::run` (7), `clifpeep::dem64` (7).

### Gate

- `python3 harness/gate.py --skip debuginfo`: **passed — 159 jobs in 271.2s**.
