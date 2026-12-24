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
## slp's pair planning (the coordinator's question)

- The candidate lookup is already an index. `xpack_block` keeps `byop`,
  the per-opcode positions of the instructions not yet packed, and takes
  the first four later entries. So the cap of four counts same-opcode
  distance, not scan position.
- The quadratic part is planning, not finding. A sample of 1 in 25
  polars functions tried 202,580 pair plans and packed 660 rows, so 99.7%
  of plans fail.
- Logged reasons for the failures:

| reason | count |
|---|---|
| `cost-bound`, `iadd` | 97,720 |
| `cost-bound`, `store` | 17,506 |
| `ld-order`, `store` | 1,590 |
| `cost-bound`, all other opcodes | 2,358 |

- `cost-bound` is the cheap upper bound that `finish_plan` already checks
  before its expensive tail. What remains per failed plan is `X::col`'s
  operand recursion and the `X` tables. A filter that predicts the bound
  before `col` would have to mirror `col`'s pack choices (splat, dup,
  vector, load, gather, op).
- Exact pieces:
  - `loadfwd::isolated` is built on the first plan of a function (2.8G).
    A plan that dies at the bound without touching memory never reads it.
    It can be built on first use instead, provided it is also built before
    the first apply, so it sees the same function state.
  - `PLIRON_XPACK_NOCACHE` is read on every `xpack_block` call (0.27G).

## Peephole family (141.5G)

| item | G | what, kind |
|---|---|---|
| egraph steps (`egraph`, `egraph2`) | 42.2 | Cranelift's egraph pass, 37.1G: `remove_pure_and_optimize` 25.9, `elaborate_block` 11.1, `AliasAnalysis::new` 3.9 per run. Also `resolve_all_aliases` 2.8, `egraph_safe` 1.6, CFG/domtree 1.1. The work is needed; the census rates it 1.0x LLVM. The lever is how many runs a function gets |
| clifpeep | ~32 | see below |
| IR `phisimp` (`phisimp0`, `phisimp`) | 17.6 | round structure, see below |
| IR cleanup | 13.2 incl | `sweep_const_branches`: `fold_const_ops` 5.3, `fold_branches` 4.5 |
| `selknown` | 11.0 | `edgeknown::selects` 8.3 (self 3.7), `lane_loop_headers` 1.4 |
| IR instcombine | 10.4 | `run_fn` 7.0, of which `types::classify` 1.6 and `get_type` 0.9 (pliron accessors); `fold_niche_discr` 1.8 |
| `ivrefold` | 5.5 | |
| `demanded` | 4.7 | |

clifpeep:
- `clifpeep::run` (22.2G) is one linear sweep plus about ten whole-function
  sub-sweeps.
  - self 3.8;
  - `dem64` 7.7 incl (self 4.1);
  - `bitmerge` 4.7: `reap_dead` 2.1 and `use_counts` 1.9. Use counts are
    built again in each sub-pass, 0.9G more in `run`;
  - CFG/domtree rebuilt 1.0;
  - `nonnegative_ivs` 0.6.
- The other clifpeep steps:
  - `sublea` 4.7, all `ovkill`. `ovkill` is 7.1G incl in total:
    `entry_b` 4.0, `inst_bounds` 1.6. `entry_b` recomputes the
    predecessor's `edge_fact` and its `matches` vector for each block
    parameter, not once per edge;
  - `mulcarry` 1.7, `const_sweep` 1.5, `selchain` 1.2.
- This is flat per-instruction work, not superlinear.

phisimp:
- Both runs are module-wide inside `iropt_head`.
- `run_fn_with` is `loop { for every non-entry block, for every argument,
  for every predecessor: compare the operand }` until a round changes
  nothing.
- Self is 8.4G, and every round rescans every argument. A worklist keeps
  the same visiting order and needs no rescan of a block unless something
  changed for it: one of its arguments was folded, or a value one of its
  predecessors passes to it was replaced. Its changes would then be the
  same.

What dominates the peephole family:
- the needed work of the egraph, about 30% of the family;
- flat whole-function sweeps (clifpeep, instcombine, cleanup), each cheap
  but many;
- one round structure (phisimp);
- one per-block re-derivation (`ovkill`/`entry_b`).

## Fixes landed (polars_core, x86-64 Linux, exact insn:u)

Base: 0a27ed78 plus JT_BATCH (off). Three runs: 2031.66, 2030.75, 2031.76G.
The output hash stays 5d67f82f33c9f157 in every build below. std and clcg
codegen hashes are identical to the base for each commit.

| build | runs (G) | vs base |
|---|---|---|
| licm no-loop return + indvars per-loop index | 2027.58, 2030.08 | about -2.4G |
| + licm `addr_arms` memo | 2026.67, 2026.58 | about -4.6G |
| licm return + indvars per-run index | 2028.04, 2028.49 | about -2.9G |
| licm return + dense indvars index | 2025.59, 2026.92 | about -5.1G |
| + phisimp worklist | 2024.48, 2023.56 | about -7.4G |
| + ovkill per-pred hoist (reverted) | 2022.81, 2021.98 | about -9.0G |
| + slp lazy `param_src`/`isolated` (reverted) | 2021.26, 2022.53 | about -9.5G |

A profile of the last build, against fc:

| function | fc | after | change |
|---|---|---|---|
| `s_licm` | 47.50G | 41.41G | -6.1G |
| `indvars::run_loop` | 16.78G | 12.94G | -3.8G |
| `phisimp::run_fn_with` | 16.53G | 15.27G | -1.3G |
| `clifpeep::entry_b` | 4.02G | 4.01G | none |
| `slp::xpack_block` | 22.14G | 22.35G | none |

The profile total is 2031.2 -> 2022.3G (-8.9G); licm, indvars and
phisimp account for 11.2G of it. The last two rows were reverted, and
the stat gaps after phisimp (1.6G, 0.5G) are run noise.

- licm: `s_licm` 47.50 -> 43.06G. 71% of the functions have no loop, and
  each one built the live regions, the escape analysis and the provenance
  analysis before it found an empty loop list.
- indvars: `run_loop` 16.78 -> 14.83G with a hash index per run. The index
  was still 3.26G (`LiveIdx::get`). The dense form is a CSR over value
  numbers: one `used` bit and one user slice per value.
- The `addr_arms` memo was reverted. Its profile showed `clobbers_pre` /
  `addr_arms` at 6.24 / 5.79G, against 6.25G without it. The -4.6G run
  pair was noise on top of the first two fixes. Run-to-run noise on
  polars is about ±1.5G, so a change under 3G needs a profile, not two
  stats.
- phisimp worklist: each round visits only marked blocks. A block is
  marked when a value one of its predecessors passes it is replaced, when
  it folded an argument (its `na` is stale for the rest of the visit),
  and on every round while `scoped_hold` holds one of its arguments
  (that check reads `v`'s address chain). The first version did not mark
  a block after its own fold. 3 of 156 test objects changed (a block with
  two foldable arguments folded one per round in the original). Fixed,
  all 156 are identical.
- ovkill (reverted): `entry_b` built each predecessor's `end_b` map,
  its matching-edge list and its edge fact again for every block
  parameter. Building them once per block was exact: a repeated `end_b`
  returns what the first call returned. It changed nothing, so the
  per-parameter repetition is rare on polars, and the 4.0G is `end_b`'s
  own walk.
- slp (reverted): xpack built `param_src`/`isolated` on its first use
  instead of on the first plan tried, and before its first apply. It
  saved nothing: `X::col` calls `mem_range` for load columns before the
  cost bound rejects a plan, so the maps are still built for almost
  every plan (`col` 4.94 -> 7.54G, `isolated` 2.81 -> 0).
- stepcache, outside this family: `pipeline_lookup` costs 35.6G, and
  26.3G of that is `state_hash`. `stencil_hash` is 23.7G: postcard
  serialization 8.5G and SHA-256 15.3G. The SHA-256 is the software
  version, because the i7-7700 has no SHA-NI. A faster key hash changes
  only the cache keys, not the output.
