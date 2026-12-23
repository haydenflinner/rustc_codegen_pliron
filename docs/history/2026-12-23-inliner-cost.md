# 2026-12-23: compile cost of the inliner, jumpthread and SROA

The census (`2026-12-23-pass-census.md`) named three concentrated targets:
1. the IR inliner, 16.6% of polars_core;
2. the CLIF CFG family, jumpthread first, which is superlinear;
3. SROA.

This note covers each in that order.

**Measurement.**
- The input is the polars_core compile (polars 0.55.2), Linux x86-64 on
  big-vps, with a frame-pointer release backend.
- The metric is exact `instructions:u` under `perf stat`, with a fresh
  `PLIRON_CACHE_DIR` per run.
- Each change in the table is meant to leave the output alone. To check
  that, every run unpacks the rlib and hashes its 16 objects.

| build | insn:u | delta | object hash |
|---|---|---|---|
| main `1b7a51ea` | 2258.89G | | `535213ace20d5c4f` |
| + `Adj` distinct-caller counts, purge pacing | 2211.40G | -47.49G (-2.10%) | same |
| + per-run callee memo | 2201.15G | -10.25G (-0.46%) | same |
| + `cost_of_ref` slot memory per alloca | 2199.04G | -2.10G (-0.10%) | same |
| + `lean_cost` early exit at its bound | 2175.75G | -23.29G (-1.06%) | same |
| + `BlockCall::args` O(1) `nth`, cone early overflow | 2171.97G | -3.78G (-0.17%) | same |
| + `store_src` backward window | 2171.74G | -0.23G | same |
| + lazy dominator tree in SROA's single-store forward | 2171.10G | -0.64G (-0.03%) | same |

Total: -87.79G (-3.89%) with output unchanged.

## 1. Inliner

Attribution under `inline::run`, main, 374.2G:

| part | share |
|---|---|
| cloning and erasing bodies (`inline_call_impl`, `erase_body`) | 37% |
| per-callee analyses (`callee_info`, `lean_cost`/`cost_of_ref`, `callee_tags`, `ref_setup`, `loop_blocks`) | ~35% |
| quadratic or repeated bookkeeping (`caller_fns`, `purge_dead`, `callees`, `Adj::build`, String maps) | ~23% |

The three hypotheses:
- **(a) Callee cost re-analysed per site without caching.** Not as
  stated. `callee_info`, `lean_cost`, `callee_tags` and `ref_setup` are
  cached per callee. But each callee pays about five whole-body walks, and
  none stopped early: LLVM's `CallAnalyzer` stops at the threshold.
  `lean_cost` was asked only "at most 32 lean ops and one call?" (x86-64
  `PLIRON_INLINE_LEAN_X64`) and still walked every callee to the end.
- **(b) The repartitioner re-walks functions after each decision.** It
  does not appear under the inliner.
- **(c) Cleanup passes inside the inline loop.** `simplify_fn` and
  `clean_fn` run once per caller and are negligible.

What was quadratic, and the fixes (all output-neutral):
- `Adj::caller_fns` built a `HashSet` of a callee's caller list at every
  candidate site, which is quadratic in a callee's site count: 28.6G.
  `Adj` now keeps distinct callers with site counts, updated with
  `callers_of` (`remove_site`/`add_site`).
- `State::purge_dead` swept every side table every 20,000 freed ops:
  26.6G. The pace now follows the tables' size (the next sweep comes after
  `max(20000, live entries / 2)` freed ops). `Ptr` keys carry a version
  and `ColMap` iterates by ordinal, so a stale entry never matches a reused
  slot. The pace changes no lookup.
- `callees()` walked every body three times per run, for self-recursion,
  SCC ids and the bottom-up order. Nothing changes a body between those,
  so one lazy memo per run serves all three.
- `cost_of_ref`'s store-to-load forwarding kept one flat
  `(alloca, offset, width)` map. Every store and copy retired entries with
  a `retain` over all of it. It is now kept per alloca (`SlotMem`).
- `lean_cost_le`: the walk gives up once the callee is known to be over
  the bound. Calls only increase, and the final dead-op pass takes back at
  most the pure ops counted so far, so the remaining count is a lower
  bound. Callees proven over are remembered with their bound
  (`lean_over`), dropped with `lean_memo`. This saved 23G of `lean_cost`'s
  31.6G.
- `store_src_in` collected the load's whole block and searched it for the
  load, once per cloned load, though it reads at most 400 ops back. It now
  walks back over the list links.

After the fixes, the profile of the fix4 backend:
- The inliner is 293.4G (-21.6%).
- Cloning is 117G of that: `clone_blocks_into` 77G, plus the frozen-arg
  tagging of cloned loads (`ptr_base_memo`) 14.7G.
- Then `callee_info` 30G, `erase_body` 21G, twopass `clean_cost_ref` 17G,
  `callee_tags` 16G and `loop_blocks` 15G.

None of these is quadratic. Halving the inliner from here means cloning
fewer ops (a policy change) or a cheaper clone in vendored pliron.

## 2. jumpthread

clcg corpus (`clif-check bench`, 37,011 functions): jumpthread is the
largest step, 4.2 s of 49.2 s. Nanoseconds per input instruction, by
function size:

| size | 2^6 | 2^8 | 2^10 | 2^12 | 2^13 |
|---|---|---|---|---|---|
| default (up to 8 rounds) | 222 | 488 | 828 | 1671 | 2188 |
| `PLIRON_JT_ROUNDS=1` | 202 | 316 | 389 | 769 | 905 |

The superlinearity has two factors:
- **Rounds.** `run_rnn_cd` repeats its phases up to 8 times while
  anything changes. Each round rescans the function: trivial and dead
  params, dominated conditions, the nested ifconv, bypass, a fresh
  `NonNull`, and the threading scan. On a 12.7k-instruction function every
  round after the first made about one edit for about 6 ms. Small
  functions converge in one or two rounds; large ones always use all 8.
- **Each phase.** From a 1k- to a 12.7k-instruction function (14x), round
  1's phases grow 27x (ifconv + bypass) to 57x (dead params). Even a
  single round is about n^1.3.

Found and fixed, output-neutral:
- `bc.args(..).nth(k)` is O(k): std's `Map` has no `nth`. There are seventy
  such reads in pliron-clif-opt, and the dead-param worklist was quadratic
  in a block's parameter count. `BlockCall::args` (vendored) now returns
  an iterator with O(1) `nth`.
- `reads_param_cone` pushed every argument of every in-edge before testing
  its 256-member bound. Every pushed value is popped later, and each pop
  either adds a member or overflows on a revisit. So members plus pending
  values over 256 already decide `Overflow`, and the walk now stops there.

On the 12.7k function jumpthread went from 63.4 to 57.3 ms; the clcg
total did not move.

**A round bound.** This is the shape the dispatch suggested, measured as
two opt-in probes:
- `PLIRON_JT_ROUNDS=<n>`: at most `n` rounds.
- `PLIRON_JT_TAIL=<k>`: from the third round on, stop once a round
  changed fewer than one thing per `k` blocks.

| | clcg jumpthread | clcg pipeline | polars_core insn:u | clcg insts | clcg weighted insts |
|---|---|---|---|---|---|
| default | 4.2 s | 49.21 s | 2171.97G | 2,012,149 | 99,291,618 |
| `ROUNDS=3` | 3.1 s | 49.05 s | -10.0G (-0.46%) | +0.06% | +0.10% |
| `TAIL=64` | 3.4 s | 48.86 s | -6.3G (-0.29%) | +0.04% | +0.28% |

The later steps absorb the work the bound leaves, so pipeline time moves
within noise. Code gets worse, so neither probe is a default. What would
fix it is per-phase dirty regions, so a round after the first costs what
it changes. That means incremental dead-param liveness, `NonNull` kept
across trivial-param removal (today any removal drops it), and ifconv
restricted to the edited blocks. Each of these changes which proofs
survive, so it is a measured transform, not an output-neutral rewrite.
Not done here.

## 3. SROA

polars_core fix4: `sroa::run` is 69.5G (3.2%):
- `split` 30G: `accesses` 8.6G, `Dom::new` 3.4G, knob reads 0.7G;
- `forward_single_store_d` 20.9G, of which `Dom::new` is 8.0G;
- `irunroll` 17.9G.

`forward_single_store_d` built a dominator tree for every function with an
alloca, before looking for a single-store candidate. It now builds the tree
at the first candidate. The second call in `run_fn` then builds it after
`split`, not before. `split` moves no edge without flagging `cfg_dirty`
(which already dropped the tree), so the answers are the same, and the
object hash is unchanged. It saved only 0.64G: most calls do find a
candidate, so the tree was needed anyway. `irunroll` and `split`'s
`accesses` were not taken up.

## Determinism

Eight polars_core compiles (main and the seven builds above) gave one
object hash. The open 4-byte `.text` item is now filed in
`docs/determinism.md`, "Open items".
