# 2026-12-24: loops family, compile-cost attribution (polars_core)

The census (`2026-12-23-pass-census.md`) put the loops/vectorization area
at 156.9G, 2.2x LLVM's 69.8G. Question from the coordinator: what
dominates, and is it per-op scans, round structures like jumpthread's, or
work that is needed?

**Answer: neither of the first two dominates.**
- On polars_core the area is diffuse and close to linear. In every loop
  step the largest 1% of functions hold 9-15% of the step's time, with
  b = 0.87-1.18 (time ~ insts^b).
- Only two places loop over rounds: unroll's round loop (the use index
  is rebuilt after each unroll) and xpack's rescan of a block after each
  pack. Neither is large.
- The cost is mostly three kinds of work:
  - per-candidate work that is derived again for each candidate (about
    33G);
  - function-wide analyses that each step builds for itself (about 23G);
  - fixed setup on the 71% of functions that have no loop (about 5G in
    licm).
- clcg is different. There, licm, slp and unroll are concentrated in a few
  giant functions, and their ns/inst grows with function size: licm takes
  76 ns/inst at 256 instructions and 633 at 16k. The two SHA-2 block
  functions alone take 22% of slp's time.

## Method

- Profile: polars_core at `0a27ed78`, perf `instructions:u`, fp
  callchains, 8M period (`rec-polars_core-fc`, 2031G total, output hash
  `5d67f82f`).
- Splits: `census.py` + `areas.py` (loops/vec = 137.2G of the backend
  now) and `under.py` for inclusive children.
- Shape: a corpus of the same compile (`PLIRON_CORPUS`, 28,639 functions,
  9.94M instructions; recording leaves the output hash unchanged), then
  `clif-check bench` with `CLIF_CHECK_FNDUMP` and `shape.py`.
- Loopless functions: a function whose CLIF text has no branch to a block
  at or above it. This test is approximate.

## Where the 137G goes

| step family | G | what |
|---|---|---|
| licm (licm, licm2, licm3) | 47.5 | see below |
| slp (slp, slp2) | 41.7 | straight-line SLP, not a loop pass |
| unroll (unroll, unroll2) | 22.3 | `run_round` 20.6 |
| indvars | 6.4 | plus 7.8 inside licm (indvars2) and 0.6 inside loopvec |
| loopvec | 10.2 | `plan_with_band1` 8.3 |
| looprot | 5.2 | |
| loopidiom | 3.9 | |

### licm (47.5G)

| part | G | kind |
|---|---|---|
| `run_loop` | 15.3 | per loop |
| - `clobbers_pre` -> `loadfwd::addr_arms` | 6.2 | the same store's arms are recomputed for every candidate location: N per-item walks |
| - `proots::facts_cfg` | 2.6 | whole-function facts rebuilt for each loop |
| - `promote` | 1.7 | |
| indvars2 (`indvars::run` after a hoist) | 7.8 | see indvars |
| `loadfwd::isolated_escapes_x` | 6.2 | function-wide escape analysis, once per licm call |
| `loadfwd::provescapes` | 2.9 | function-wide, once per call |
| `live_regions` | 2.4 | built before `run_spec` knows whether there is a loop |
| `fold_dominated_conds_at` (`LICM_DOMCOND`) | 2.0 | |
| `Analysis::lf_inputs` | 1.5 | |
| loop sort (`max` loop level over all blocks, per loop) | ~0.7 | O(loops x blocks) |

licm and licm2 spend 12-13% of their time on loopless functions.
`run_spec` builds `lf_inputs`, `isolated_escapes` and `provescapes`, and
`s_licm` builds `live_regions`, before the loop list is known to be empty.
licm3 is already gated.

### slp (41.7G)

| part | G |
|---|---|
| `xpack_block` | 22.1 |
| - pair plans (`{closure#7}`) | 18.7 |
| - - `X::col` | 4.9 |
| - - `loadfwd::isolated` (lazy, once per function) | 2.8 |
| - - `finish_plan` | 2.8 |
| - - `mem_range` | 2.3 |
| - `Analysis::uses` | 1.2 |
| `try_block` | 8.1 |
| `run_acc` | 3.3 |
| `vecsel::merge_nested_eq_selects` | 2.5 |

- A pair is planned for each instruction against up to 4 later
  same-opcode candidates, in both lane orders. Failed pairs are cached;
  store pairs are always planned again.
- 31% of slp's time is on loopless functions.
- `clif-check bench` reports slp changing the function in 48.5% of polars
  functions. Which sub-transform does that is not yet split.

### unroll (`run_round` 20.6G)

| part | G | kind |
|---|---|---|
| `trip` | 7.1 | the symbolic trip walk: the work itself |
| `Analysis::uses` | 4.7 | rebuilt each round after an unroll invalidates it |
| `NonNull::new_ext` | 2.7 | whole-function fixpoint, once per `run_round` call |
| `cfg_dt` | 1.4 | |
| `loopvec::wants_loop` | 1.1 | |

unroll2 also reruns loadfwd/egraph/slotprom/dse when it unrolled (about
3.5G): follow-up work.

### indvars (17.3G over its three call sites)

| part | G | kind |
|---|---|---|
| `base_live` | 5.3 | two whole-function scans per call: a set of every used value, then every instruction checked against `base`. Called per key per loop |
| `run_loop` self | 4.2 | |
| `scaled` | 2.7 | |
| `mem_addr_uses` | 1.8 | |
| `elim_shadowed` | 1.6 | |

## Byte-identical candidates, in order

1. licm: return before the function-wide setup when `LoopAnalysis` finds
   no loop. Run it after `LICM_DOMCOND`, which may fold branches; the
   result of `domcond` is kept. Expected about 5G.
2. indvars `base_live`: answer from a use index instead of two
   whole-function scans. Expected most of 5.3G.
3. licm `addr_arms`: memoize per store inside one `run_loop` while the
   function is not mutated. 6.2G is the ceiling.

Not byte-identical as they stand:
- `facts_cfg` per loop: the comment says each iteration needs the fresh
  CFG.
- slp's planning: it is a profitability search, and caching store-pair
  plans changes which pairs are tried.
EOF