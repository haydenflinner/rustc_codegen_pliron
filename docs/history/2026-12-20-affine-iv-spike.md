# 2026-12-20 — Scoped Affine-IV Range-Proving Spike

Measurement-only spike (no new pass implemented) evaluating whether to build a
demand-driven affine induction-variable (IV) range prover for in-loop bounds checks.

## 1. What Already Exists

- **`vendor/cranelift-codegen/src/`**: **zero** SCEV / `ScalarEvolution` hits.
- **`pliron-clif-opt/src/scev.rs`** (717 lines): already implements a compact
  affine SCEV-lite analysis on top of `ivptr::lin`:
  - `LoopScev` (header, region, entries, latches, params, `recs: Vec<Rec>`,
    `exits: Vec<ExitTest>`, `n_exits`),
  - `Rec::{Inv, Add(Step::K(i64) | Step::V(Value)), Other}`,
  - `LoopScev::affine`, `step_of`, `at_entry`, `trip -> Option<Trip { count, guard }>`,
  - `exit_values` consumer (`PLIRON_IVEXIT`),
  - read-only `census` step (`PLIRON_SCEV=1`, `PLIRON_TRACE=pliron::scev`).
- **`pliron-clif-opt/src/ranges.rs`**: `PLIRON_VRP_LATCH_RANGE` (now `DEFAULT_ON`)
  runs `vrp_post_iv`, computing inductive `[0, hi]` upper bounds for loop-carried
  params via `compute_latch_bounds` and handling `iadd`/`isub`/`ishl`/`uextend`.

## 2. Ceiling Measurements (`big-vps`, `/root/pliron-wt-carb-x64/target/corpus/`)

> **Scope note**: saved corpora for the 12 `ctime-v3` crates were not present on
> this machine or `big-vps`; measurements cover `std` (`4,350` fns) and `smoke`
> (`4,547` fns) — `8,897` real functions total.

### `PLIRON_SCEV=1` Loop & Exit Census

| Metric | `std` (`4,350` fns) | `smoke` (`4,547` fns) |
|---|---:|---:|
| Loops analyzed | 1,756 | 2,499 |
| Depth breakdown | `{1: 1239, 2: 413, 3: 91, 4: 13}` | — |
| Nested loops | 517 (29.4%) | — |
| Multi-exit loops | 1,415 (80.6%) | 1,456 (58.3%) |
| Loops with ≥1 affine exit | **1,152 (65.6%)** | **1,723 (68.9%)** |
| Loops with unit-step `Trip` | **648 (36.9%)** | **880 (35.2%)** |
| Loops with `same_step_pairs` | 27 (1.5%) | 65 (2.6%) |
| Total exits / affine / trip | 9,456 / 1,639 (17.3%) / 758 (8.0%) | 8,538 / 2,312 (27.1%) / 1,055 (12.4%) |

### `bcheck` Bail-Reason Histogram (`PLIRON_TRACE=pliron::bcheck`)

| Bail reason | `std` | `smoke` | Total | Share |
|---|---:|---:|---:|---:|
| `no counting iv` | 595 | 695 | **1,290** | **37.5%** |
| `too big` | 321 | 736 | **1,057** | **30.7%** |
| `no foldable checks` | 261 | 466 | **727** | **21.1%** |
| `len V not invariant` | 142 | 90 | **232** | **6.7%** |
| `region too big` | 65 | 70 | **135** | **3.9%** |

Key takeaway: out of `3,441` `bcheck` bail events across `8,897` functions,
**only `232` (`6.7%`)** fail because the bound isn't loop-invariant, whereas
**`1,290` (`37.5%`)** fail because `bcheck` doesn't recognize the loop's counting
IV and **`1,192` (`34.6%`)** hit size caps (`too big` / `region too big`).

## 3. Cost Model (`clif-check bench`, `std` 4,350 fns, release build)

| Step | Wall time | Share |
|---|---:|---:|
| `licm` | 634.3 ms | — |
| `vrp_late` | 623.0–678.6 ms | — |
| `vrp` | 527.9–568.8 ms | — |
| `vrp_late2` | 354.5–382.1 ms | 1.1% |
| `vrp_post_iv` (`PLIRON_VRP_LATCH_RANGE`) | **351.0–379.8 ms** | **1.1%** |
| `bcheck` | **39.4–44.5 ms** | — |
| **`scev` (full census, every loop)** | **18.1 ms** | **0.07%** |

`scev::analyze` is already linear-ish in loop size and **21× cheaper** than
`vrp_post_iv`. A demand-driven query invoked only on loops that contain cold/panic
bounds-check `brif`s would cost single-digit milliseconds per 4.3k functions
(no superlinear blowup risk, because `LoopScev` bails immediately on non-affine
forms and does not iterate to a fixpoint over arbitrary CHRECs).

## 4. Overlap with `PLIRON_VRP_LATCH_RANGE`

- `PLIRON_VRP_LATCH_RANGE` (inductive `[0, hi]` upper bounds in `vrp_post_iv`)
  already captures simple counted loops (`i += 1`, single-exit/latch upper bound)
  plus `iadd`/`isub`/`ishl`/`uextend`.
- It does **not** solve:
  1. multi-exit or non-unit-step loops (`bcheck` bail `no counting iv`: 1,290 hits),
  2. loops where `bcheck` skips early on `too big` / `region too big` (1,192 hits),
  3. affine-offset relations (`i + k < len`, `a*i + b < len`) spanning multiple IVs.

## 5. Recommendation: **Do NOT build a full affine range prover / LLVM-style SCEV**

1. **No new framework needed**: `pliron-clif-opt/src/scev.rs` already covers
   `65.6–68.9%` of loops' affine exits and `35.2–36.9%` of loops' trip counts at
   **`18.1 ms` (`0.07%`)** over `4,350` functions.
2. **Highest-ROI narrow follow-up (if pursued)**: wire existing `LoopScev::affine` /
   `step_of` / `trip` into `bcheck`'s IV discovery (replacing/supplementing its
   narrow counting-IV matcher to address the `1,290` `no counting iv` bails) and
   re-measure the `too big` / `region too big` caps (`1,192` bails), rather than
   building a general CHREC/range solver.
3. **Leave full affine proving unbuilt**: `PLIRON_VRP_LATCH_RANGE` + narrow
   `scev.rs` reuse covers the tractable headroom without paying LLVM SCEV's
   complexity or compile-time cost.
