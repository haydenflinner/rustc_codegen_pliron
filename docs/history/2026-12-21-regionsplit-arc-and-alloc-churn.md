# `regalloc2::regionsplit::Flow` AoS cut + allocation-churn attribution

Date: 2026-12-21
Base: `7b7543e0` (`true_7b7543e0.dylib` sha256 `6805744277fa4554029e92aaa8297fc024e0efca0dd5c5edd2bffebf5c1ae134`)
Candidate: release dylib sha256 `eeb95f917f314d3458a215b8a24d9c9d7ceaf423e1ae5b333b009412b733abb6`

## Change landed (strictly `ops`- and byte-identical)

**`vendor/regalloc2/src/ion/regionsplit.rs`** (logged in `vendor/regalloc2/PLIRON_PATCH.md`):
- Packed `(to: u32, next: u32, cap: i64)` into a single 16-byte `#[repr(C)] struct Arc`, turning every BFS/DFS edge step from 3 separate `Vec` loads (`to`, `next`, `cap`) into 1 cache line.
- Updated `Flow::reset(n)` to `fill` `head`/`level`/`it` in place when lengths already match.
- Hoisted `node_cap` and `edge_caps` outside the candidate register loop (skipping repeated `to_cap` float rounding).
- Dropped the redundant post-`max_flow_bounded` `fl.bfs(s)` call in `try_region_split` (`max_flow_bounded` exits after a complete BFS that did not reach `t`, so `fl.level` already holds the exact minimal source-side cut).

### Rejected variant (kept out to preserve strict 0/6,667 diffs)

A fuller variant adding `t_lvl` early-exit BFS, `first_sat` DFS backtrack, zero-cap edge dropping, parallel `k -> t` collapsing, and `s -> k -> t` pre-saturation (sha256 `c8d7715dd7ffa39b94e3d168895bf341f71a3d88bf67b240d4db531b90c5c4d5`) cut `Flow` leaf samples from 138 -> 61 (-56%) but:
- Lowered Dinic `ops` below `budget`, changing 2 functions (`regex-automata` `Builder::build_from_nfa` 890 -> 889 insns; `serde-derive` `Field::from_ast` 2,161 -> 2,165 insns, verified via `PLIRON_RA_EXPLAIN` on `LiveBundleIndex(1301)` `PReg(hw=26)` where old timed out and new found `cost 790651.75 < all-stack 849801.06`; `PLIRON_RA2_REGION=0` returned 0 diffs on both).
- Moved total CPU less (`regex-automata` -0.16%, `serde-derive` -0.09%, `syn` -0.17%) than the simpler `ops`-identical cut below because per-candidate `to_s`/`to_t` preflow setup partially offset the BFS/DFS savings.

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
| `regex-automata` | 2.520 | 2.420 | -3.97% | +0.42% | 12.630 | 12.520 | **-0.87%** | **-0.24%** |
| `serde-derive` | 2.400 | 2.390 | -0.42% | -5.21% | 12.680 | 12.590 | **-0.71%** | **-2.56%** |
| `syn` | 2.900 | 2.330 | -19.66% | -0.45% | 12.250 | 12.130 | **-0.98%** | **-1.26%** |

`regex-automata` `Flow` leaf samples (`samply`): 138 (`74 max_flow_bounded` + `64 bfs`) -> 124 (`63 max_flow_bounded` + `55 bfs` + `6 add`, -10%).

### Gate

- `python3 harness/gate.py --skip debuginfo`: **passed — 159 jobs in 294.1s**.

## Allocation-churn attribution (`regex-automata`, 11,228 samples)

Breakdown of the top allocator/rehash/realloc costs for the next structural pass:

- **`hashbrown::RawTable::reserve_rehash` (344 leaf samples, 3.1% of CPU):**
  - `pliron_clif_opt::dse::Demands::union` (16) + `dse::run` memmove (10) + `Demands::union` memmove (9) + `dse::run` malloc (8) + `Demands::union` malloc (3) = **46 samples**
  - `pliron_ir_opt::guardelim::run_fn` (11) + malloc (5) = **16 samples** (+ 44 self)
  - `pliron_ir_opt::callgvn::run_fn` (11)
  - `pliron_clif_opt::ranges::Ranges::new` (10) + malloc (3) + free (3) = **16 samples**
  - `pliron_clif_opt::loadfwd::isolated_escapes_x` (9), `loadfwd::transfer` (6)
  - `pliron_clif_opt::indvars::base_live` (7), `bittab::run` (6), `IrMapping::map_op` (6), `nocapture::run_with` (6)
- **`do_rallocx` / jemalloc realloc (334 inclusive samples; accounts for 153 / 290 = 53% of all `_platform_memmove`):**
  - `pliron_clif_opt::proots::{key_of::go (16), vhn::go (12), affine_nf (7), facts_cfg (5)}` = **40 samples**
  - `core::fmt::write` (24)
  - `pliron_ir_opt::inline::{ops (14), blocks (9)}` = **23 samples**
  - `BasicBlock::collect_vec` (10), `nocapture::run_with` (8), `edgespec::W::fin_edge` (6), `sroa::accesses_m` (6), `compact_ir_pools` (6)
- **`RawVecInner::finish_grow` (50 leaf samples):** spread thinly (`inline::ops` 4, `types::leaves_into` 3, `live_regions` 3, `proots::facts_cfg` 3).

Next structural sizing/pooling targets by total attributable samples: `dse::Demands` / `dse::run` (46), `proots` buffers/maps (40), `inline::{ops, blocks}` (23), `guardelim::run_fn` (16 + 44 self), `Ranges::new` map sizing (16).
