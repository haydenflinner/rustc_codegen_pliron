# Inliner, round 2: what it does, what LLVM's costs, where clones go (2026-12-24)

Tree `d7346ed5`. This round measured only; no code changed. Earlier rounds:
`2026-12-23-inliner-cost.md`, `2026-12-23-clone-jt-cost.md`.

## Summary

- **The 25x ratio was a measurement artifact.** The census attributed LLVM
  by leaf symbol, because libLLVM has no frame pointers on big-vps. We tried
  perf's dwarf unwinding there (`--call-graph dwarf`), and it gets no chains
  in LLVM's codegen threads. samply on macOS unwinds both compilers. On the
  same polars_core 0.55.2 build, LLVM's `InlinerPass::run` is 11,873
  samples inclusive and our `inline::run` is 29,420: **2.5x** (2.9x when
  each is scaled by its compiler's retired instructions). The gap on
  polars_core is about 170G, not 390G. On smaller crates the ratio is
  smaller still: syn 1.3x (1,235 against 946), regex-syntax 3.9x (377
  against 97).
- **Cloning is not where we lose to LLVM.** Our clone step costs less than
  LLVM's `InlineFunction` on polars_core (`clone_blocks_into_pairs` 3,774
  samples against 6,593) and on syn (352 against 415). The excess is the
  cost model, about 3.6x LLVM's `getAdviceImpl`/`getInlineCost`, and
  call-graph bookkeeping, about 3x.
- **Our inliner does see rawer IR (hypothesis b-3 holds).**
  - LLVM's passes before the inliner (SROA, early-cse, instcombine and
    simplifycfg) halve rustc's raw IR.
  - Each SCC is simplified again before its callers score and clone it.
  - Our `inline::run` runs on IR as lowered, before phisimp, instcombine and
    sroa (`cgupool::iropt_head`).
  - We clone 95–118 ops per inline site. LLVM clones about 13 instructions
    per site on regex-syntax, at a similar number of sites.
- **But simplifying before cloning, done the way we can today, costs more
  than it saves.** `PLIRON_INLINE_SIMP=2` gives the same inline decisions
  and runs `cleanup::simplify_fn` on each caller that received code. It
  cuts ops cloned by 27%, but whole-compile instructions go up 6.5% on
  regex-syntax and **19.6%** on polars_core. `sroa::run_fn` inside it costs
  about 6x the cloning it saves.
- **Most clone work copies bodies that die.** On polars_core:
  - 66% of the ops cloned land in bodies the inliner erases later. These
    are intermediate copies that are only cloned on into their own callers.
  - **78% of ops cloned are a callee's last copy before that callee is
    erased.**
  - 21.7% of cloned ops are still in the IR when the IR passes end.
  - Of the clones that land in a surviving body, 35% are removed by later
    passes.

The lever is therefore neither "clone faster" nor "simplify first". It is:

1. **Move a body instead of cloning it at its last call site.**
2. The cost model's per-callee and per-site walks, which run on raw bodies.

## 1. What the inliner does in its 286G (polars_core, x86-64, fresh)

Setup:
- Host: big-vps.
- Backend: `d7346ed5` built with `-C force-frame-pointers=yes`.
- Recording: `perf record -e instructions:u -c 2000000 --call-graph fp`,
  then `census.py --leafdetail inline`.
- Totals: backend 1,905.9G, `inline` bucket 285.90G (14.0%).

Inclusive frames below `inline` overlap, so the groups below are approximate.

| group | G | frames |
|---|---|---|
| clone and rewrite | ~90 (31%) | `inline_call_impl` 89.9: `clone_blocks_into_pairs` 53.7 (op shells 19.8, `fill_operation_buf` 15.8), `ptr_base_memo` 13.2, `store_src` 6.3 |
| erase | ~30 (10%) | `erase_body` 18.9, `free_dead` 18.4 (overlaps), `drop_all_uses` 11.2 + 9.1 |
| cost model | ~120 (40%) | `callee_info` 27.7, `cost_of_ref_cap` 23.4, `callee_tags` 16.3, `clean_cost_ref_with` 15.7, `ref_setup` 12.8, `param_uses` 11.5, `loop_blocks` 10.3, `lean_cost_le` 7.7, `CalleeMemo::get` 6.9 |
| call graph and dead-function bookkeeping | ~70 (25%) | `direct_callee` 15.7, `call_counts` 13.4, `dead_fns` 10.9, `address_taken_ex` 10.3, `String`-keyed maps 9.6 + 6.8, `mark_dead_unopt` 7.0, `Adj::build` 6.6, `callees` 6.4 |

Repartitioning is not in the inliner: `repart` is 4.6G, in codegen-front.

About 108G of the bucket scales with the number of ops cloned: cloning,
`callee_tags` (one walk per callee body), `ptr_base_memo`, `store_src` and
`erase_body`. The rest scales with sites and callers.

## 2. Against LLVM, inclusive (macOS aarch64, samply, same crates)

Method:
- Both compilers were run from the cargo command lines, with deps built by
  `nightly-2026-12-19`. The pliron side used the release dylib with
  `PLIRON_STEPCACHE=0`.
- samply took wall samples of running threads, and `harness/sprof.py
  --under` split them.

| crate | ours `inline::run` | LLVM `InlinerPass::run` | ratio | ours clone | LLVM `InlineFunction` | ours cost model | LLVM advice/cost |
|---|---|---|---|---|---|---|---|
| polars_core | 29,420 | 11,873 | 2.48x | 8,056 (`clone_blocks_into_pairs` 3,774) | 6,593 | ~13,000 | 3,587 |
| syn 2 (full) | 1,235 | 946 | 1.31x | 352 | 415 | ~570 | 395 |
| regex-syntax 0.8 | 377 | 97 | 3.9x | 128 | 49 | ~154 | 33 |

The polars_core cost-model figure (about 13,000) is these frames:

| frame | samples |
|---|---|
| `callee_tags` | 4,403 (3,818 self) |
| `callee_info` | 2,457 |
| `clean_cost_ref_with` | 1,529 |
| `loop_blocks` | 1,282 |
| `ref_setup` | 1,046 |
| `CalleeMemo` | 861 |
| `ref_consts_in` | 698 |
| `spec_cost_ref_with` | 417 |
| `callee_has_loop` | 261 |

Bookkeeping adds about 4,400 more: `Adj::build` 1,364, `erase_body` 1,233,
`purge_dead` 1,116 and `String` maps.

Retired instructions for polars_core on this machine:

| | instructions | wall |
|---|---|---|
| stock | 1,590.3G | 67.6 s |
| pliron | 2,328.7G (1.46x) | 37.0 s |

By sample share, LLVM's inliner is 7.7% of stock, about 123G. Ours is 15.1%,
about 351G.

Inline sites, from `-Cremark=inline` against our own count:

| crate | LLVM | ours |
|---|---|---|
| polars_core | 199,964 | 247,624 (1.24x) |
| syn | 14,178 | 16,850 (1.19x) |
| regex-syntax | 3,987 | 5,338 |

We do not inline at many more sites than LLVM. What differs is what each
site costs.

## 3. Raw input: what LLVM's inliner sees

rustc's IR before optimization (`-Csave-temps`, `*.no-opt.bc`, 16 CGUs) for
regex-syntax was run through LLVM's pre-inliner module passes,
`function(lower-expect,simplifycfg,sroa,early-cse),ipsccp,globalopt,function(mem2reg,instcombine,simplifycfg)`.
Instruction counts:

| | total | alloca | load | store | lifetime | br |
|---|---|---|---|---|---|---|
| raw | 114,348 | 6,836 | 13,008 | 11,691 | 12,622 | 11,897 |
| before LLVM's inliner | 57,324 | 3,167 | 4,604 | 3,851 | 6,439 | 5,395 |
| after `default<O3>` | 57,039 | | | | | |

For comparison, our IR before inlining is 132,949 ops; that count includes
constants as ops.

LLVM clones about 50k instructions over its 3,987 sites. That estimate is
each inlined callee's size in the pre-inliner module, so it undercounts a
little; the largest of a callee's two sizes gives 52.7k. We clone 504,681
ops over 5,338 sites.

## 4. Where cloned ops go

A temporary counter, since reverted, recorded each op `inline_call_impl`
clones: its category, whether its source was itself a clone, and the body it
went into. `irstat::report` then said which clones were still in the module
at "post-inline" and "final" (`PLIRON_IR_HIST`).

| | regex-syntax | syn | polars_core |
|---|---|---|---|
| ops before inlining | 132,949 | 379,774 | 5,198,111 |
| ops after inlining (module) | 293,675 | 864,116 | 11,879,684 |
| ops at end of IR passes | 202,293 | 516,376 | 9,242,360 |
| inline sites | 5,338 | 16,850 | 247,624 |
| ops cloned | 504,681 | 1,252,104 | 29,257,563 |
| cloned per site | 95 | 74 | 118 |
| clones of clones | 73% | 73% | 79% |
| cloned into bodies erased later | 53% | 47% | 66% |
| last copy of a callee erased afterwards | 68.5% | 62% | **78%** |
| cloned ops alive after inlining | 47% | 52% | 33% |
| cloned ops alive at end of IR passes | 27.5% | 25.7% | 21.7% |

Clones that land in a body that survives the inliner nearly all survive it.
`clean_fn` removes 1–2% of them. The inliner's losses are whole
intermediate bodies.

After the inliner, the later IR passes remove 41% of the surviving clones
on regex-syntax and 35% on polars_core. On polars_core the categories die
at similar rates: alloca, load and store each about 40%, lifetime and other
intrinsics 51%, control 14%. So the later cleanup is not mainly memory
promotion of cloned code.

## 5. Simplifying before cloning, measured

`PLIRON_INLINE_SIMP=2`: same verdicts, with each caller that received code
simplified after scoring and before it is cloned onward. Output changes.

| | regex-syntax | polars_core |
|---|---|---|
| ops cloned | 504,681 → 365,773 (-27.5%) | |
| `inline::run` samples | 377 → 632 (`simplify_fn` 319, of which `sroa::run_fn` 155) | |
| later IR passes | sroa -56, memcpyopt -55, phisimp -22 samples | |
| CLIF pipeline | +4% (final IR +7% ops) | |
| whole compile, instructions | 56.37G → 60.03G (+6.5%) | 2,328.7G → 2,784.3G (+19.6%) |

The bottom-up order means every intermediate body is simplified once more
for each level of inlining. The simplifier we have, sroa above all, costs
more per op than cloning does.

## 6. Recommendations

1. **Move the body at a callee's last call site.**
   - When the site is a `Local`, non-address-taken callee's only remaining
     caller, the inliner already erases the body right afterwards
     (`deadfree`, `inline.rs` near the `erase_body` in the site loop).
   - Splicing its blocks into the caller instead, and rewriting arguments
     and returns in place, would skip both the clone and the erase.
   - Bound: 78% of the clone volume on polars_core. Of the about 108G that
     scales with ops cloned, that is about 55–80G there, about 3% of the
     compile. It also saves the peak-memory churn of 22.8M transient ops.
   - What must carry over is what `inline_call_impl` does through `pairs`:
     side tables, profile scaling, debug `inlined_at`, scoped facts and
     invoke unwinds.
   - The objects must come out byte-identical. Ptr identity changes, so
     this also tests whether any IR pass depends on table order; the
     2026-12-24 loadfwd fix is that kind of bug.
2. **Cost model.** It is the largest part, at 3.6x LLVM's.
   - `callee_tags` is a walk of every callee body that tests about 25 side
     tables per op and per value; on polars_core it is 3,818 self samples
     of 4,403.
   - `callee_info`, `cost_of_ref_cap`, `clean_cost_ref` and `ref_setup`
     redo walks per site on raw bodies.
   - A cheaper tags representation (op ranges instead of per-op probes),
     and per-site walks that reuse the per-callee one, are the
     constant-factor items. They are output-neutral.
3. **Do not run `simplify_fn` before cloning.** A cheap pre-clone cleanup
   may still pay: promoting single-store allocas, or dropping blocks the
   site's constants make unreachable (12.1% of polars_core's cloned ops,
   2026-12-23). The full simplifier, measured above, costs 6–20% of the
   whole compile.
4. **Correct the census.** Use inclusive LLVM numbers (from macOS samply,
   say), not leaf symbols, for areas whose LLVM cost is spread over IR-core
   leaves. Leaf attribution put LLVM's inliner at 21G + 14.7G; inclusive it
   is about 115–125G.
