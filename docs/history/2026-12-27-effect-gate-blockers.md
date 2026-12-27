# 2026-12-27: `egraph_effects` Domain Split, `lf2-block` Histogram & Honest Ceiling

Follow-up to
[`2026-12-27-egraph-changed-and-loadfwd3-skips.md`](2026-12-27-egraph-changed-and-loadfwd3-skips.md).

## 1. Changes Landed

1. **`vendor/cranelift-codegen/src/context.rs`** (documented in `PLIRON_PATCH.md`):
   - Added `Context::egraph_effects: u32` with 4 domain bits:
     - `EGRAPH_EFF_CFG` (`cfg_maybe_changed`)
     - `EGRAPH_EFF_MEM` (`alias_analysis_removed_load | idempotent_store | dead_store`)
     - `EGRAPH_EFF_SKEL` (`skeleton_inst_simplified | skeleton_inst_gvn`)
     - `EGRAPH_EFF_PURE` (`!renames.is_empty()`, `pure_inst_deduped`, `pure_inst_subsume`,
       `pure_inst_insert_new`, `union`, `subsume`, `elaborate_remat`,
       `elaborate_licm_hoist`, `elaborate_func_pre_insts != elaborate_func_post_insts`)
   - `egraph_changed` is now `egraph_effects != 0`.
2. **`pliron-clif-opt/src/pipeline.rs`**:
   - Replaced `Analysis::last_changed: Option<bool>` with `Analysis::last_effects: Option<u32>`.
   - `s_egraph` maps `EGRAPH_EFF_CFG -> CFG`, `EGRAPH_EFF_MEM -> MEM`,
     `EGRAPH_EFF_SKEL -> CFG | MEM | ADDR | CONST | CALL | VALUE`,
     `EGRAPH_EFF_PURE -> VALUE`, `undefphi`/`divconst -> VALUE | CONST`,
     `eliminate_unreachable_code -> CFG`, and `egraph_recanon -> VALUE`, while still
     returning `1` for `PLIRON_STATS` coverage denominators.
   - Narrowed three audited top-firing pure-value steps between `loadfwd2` and `loadfwd3`
     to `effect::VALUE`: `splink` (clones existing constants into loops), `dem64`
     (integer width narrowing + `zext_chain`), and `hreassoc` (skips load/store addresses
     by construction — `hreassoc.rs:23`).
   - Dropped redundant `sz0` snapshots for `dirty_lf2` when
     `s.effects & effect::LF_RELEVANT == 0` (kept whenever `lf2_idle` / `licm2_idle` /
     `repeat_gate` still needs them).
   - Added `tracing::info!(target: "pliron::effect", "lf2-block {} {:#x} {}", ...)`
     whenever a step first clears `dirty_lf2`.

## 2. Exact First-Blocker Audit (`PLIRON_EFFECT_CHECK=1`, All 14 `ctime-v3` Inputs)

All **14/14** inputs passed `PLIRON_EFFECT_CHECK=1` (`PLIRON_EFFECT_GATE=0`, skipping
disabled) with **0 violations** and **`390/390` `chk-ok`** across **6,408** functions
reaching `loadfwd3`:

- `942` (**14.7%**): `loadfwd2` fired (or skipped by `shape::LOAD`), so `dirty_lf2` was
  not armed.
- `390` (**6.1%**): `loadfwd2` idle, **zero** `LF_RELEVANT` steps fired — **already 100%
  captured by default-on `PLIRON_LOADFWD3_GATE=1`**.
- `5,076` (**79.2%**): `loadfwd2` idle, first blocked by a step with genuine
  `CFG`/`CONST`/`ADDR`/`MEM` mutations:

| rank | step | first blocks | share of blocks | share of all `loadfwd3` |
|---:|---|---:|---:|---:|
| 1 | `edgespec` | 1,810 | 35.7% | 28.2% |
| 2 | `mergechain` | 1,561 | 30.8% | 24.4% |
| 3 | `csweep2` | 882 | 17.4% | 13.8% |
| 4 | `lcse2` | 552 | 10.9% | 8.6% |
| 5 | `coldedge` | 103 | 2.0% | 1.6% |
| 6 | `taildup2` | 63 | 1.2% | 1.0% |
| 7 | `uload32` | 42 | 0.8% | 0.7% |
| 8 | `dse2` | 20 | 0.4% | 0.3% |
| 9 | `cmp3`, `bittab`, `errcold`, `ivdown`, `slotmerge`, `brchain`, `copypair` | 43 | 0.8% | 0.7% |
| — | `egraph2` | **0** | **0.0%** | **0.0%** |

`coldedge` was verified NOT metadata-only (`clifpeep::coldedges` appends blocks and splits
edges — genuinely `effect::CFG`). `errcold` is metadata-only (`set_cold`), but accounts
for only 7/5,076 first blocks.

The top 5 genuine `CFG`/`CONST`/`ADDR` blockers (`edgespec`, `mergechain`, `csweep2`,
`lcse2`, `coldedge`) account for **4,908 / 5,076 (96.7%)** of all blocks. **`egraph2`
was the first blocker on 0 / 5,076 functions.**

## 3. `ctime-v3` Byte-Identity & Retired Instructions (Release, `sc0`)

| input | `lg0` | `lg1` | `eg1` | `lg1 - lg0` | `eg1 - lg1` | byte-eq |
|---|---:|---:|---:|---:|---:|:---:|
| `kernels` | 7.863G | 7.869G | 7.890G | +0.006G | +0.021G | **Y** |
| `kernels-wasm` | 5.016G | 4.938G | 4.945G | -0.077G | +0.007G | **Y** |
| `regex-syntax` | 53.387G | 53.482G | 53.409G | +0.094G | -0.073G | **Y** |
| `regex-wasm` | 30.381G | 30.403G | 30.430G | +0.022G | +0.027G | **Y** |
| `syn` | 131.717G | 131.597G | 131.693G | -0.120G | +0.097G | **Y** |
| `aho-corasick` | 30.672G | 30.652G | 30.665G | -0.020G | +0.013G | **Y** |
| `regex-automata` | 134.266G | 134.271G | 134.071G | +0.005G | -0.200G | **Y** |
| `gimli` | 17.281G | 17.257G | 17.246G | -0.025G | -0.011G | **Y** |
| `serde-derive` (`.o`) | 66.646G | 66.671G | 66.761G | +0.025G | +0.090G | **Y** |
| `serde-json` | 15.968G | 15.949G | 15.986G | -0.019G | +0.037G | **Y** |
| `miniz-oxide` | 11.242G | 11.217G | 11.196G | -0.025G | -0.020G | **Y** |
| `num-bigint` | 32.240G | 32.253G | 32.269G | +0.013G | +0.016G | **Y** |
| `unicode-norm` | 3.392G | 3.403G | 3.372G | +0.011G | -0.031G | **Y** |
| `futures-util` | 7.975G | 7.977G | 7.961G | +0.002G | -0.016G | **Y** |
| **TOTAL** | **548.046G** | **547.938G** | **547.893G** | **-0.108G** | **-0.045G** | **14/14** |

## 4. Decision: Keep `PLIRON_EFFECT_GATE` Default-Off

Although `eg1 - lg1` printed `-0.045G` here (vs `+0.448G` before dropping redundant
`sz0` snapshots), **`sk-eff` is still `0` across all 6,408 functions**, so `-0.045G` is
within run-to-run noise — it does **not** meet the flip criterion of real net-positive
skips on `ctime-v3`.

## 5. Honest Ceiling & Recommended Next Lever

1. **Coarse pass-level `effect` bits on `loadfwd2 -> loadfwd3` have hit their ceiling**
   once `PLIRON_LOADFWD3_GATE=1` runs: 96.7% of all remaining blocks are genuine
   `CFG`/`CONST`/`ADDR` passes (`edgespec`, `mergechain`, `csweep2`, `lcse2`,
   `coldedge`). Narrowing `egraph2` alone cannot unlock them because `egraph2` is never
   the first blocker.
2. **Scale note**: per
   [`2026-12-26-clif-pipeline-floor-audit.md`](2026-12-26-clif-pipeline-floor-audit.md),
   `loadfwd3` idle time is `1.2 s` of `80.9 s` CLIF pipeline time (`1.48%` — only `4.1%`
   of the `29.5 s` / `36.5%` no-effect budget). To capture a large share of the 36%
   no-effect budget, apply this audit pattern (`lf2-block` + cheap domain/pre-check) to
   **the whole set of top idle passes** (`loadfwd2`, `vrp_coupled`, `unroll`,
   `uninitcopy0`, `scopedfwd`, `loopvec`), not just `loadfwd3`.
3. If pursuing `loadfwd3` specifically, the sound path past the top 5 blockers is an
   **exact structural trigger** (e.g., whether `Load`/`Store`/address expressions or
   dominators of `Load` blocks changed since `loadfwd2`) rather than weakening coarse
   `CFG`/`ADDR` masks.
4. *(Note: `PLIRON_EFFECT_CHECK=1` still guards `EGRAPH_EFF_PURE -> VALUE` with 0
   violations across 14/14 inputs; under `PLIRON_EFFECT_CHECK`, `egraph2` was not
   reached as a clean-until-egraph2 test case because the top 5 steps cleared
   `dirty_lf2` earlier — re-audit `EGRAPH_EFF_PURE` with a standalone unit test or
   structural trigger before trusting it past `edgespec`/`mergechain`/`csweep2`.)*
