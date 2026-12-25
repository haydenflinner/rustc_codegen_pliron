# 2026-12-24: compile-time endgame accounting (polars_core)

Why does pliron still take 1.9x stock's instructions to compile polars_core?
This note closes the compile-cost campaign that began with the census
(`2026-12-23-pass-census.md`, tree `306b4904`). It does four things:
- re-runs the census at the end of the campaign (`87a42bdd`);
- totals what the campaign removed;
- sorts what is left into three classes: prices we chose, flat work the
  design implies, and deferred structural items;
- says what each class would take to move.

## Summary

- **polars_core whole rustc:** 2250.2G -> **1811.9G** instructions:u,
  -438G (-19.5%). Both ends were measured tonight on one host; the census
  doc itself read 2259.9G. Against tonight's stock run, 2.31x ->
  **1.86x**. The backend (perf samples) went 2120.5G -> 1684.3G (-436G).
- **The three areas the census flagged at more than 10x LLVM gave up the
  most.** The inliner fell from 426G to 235G. CFG restructuring fell from
  366G to 320G. SROA and slots fell from 136G to 105G. Memory forwarding
  fell from 378G to 301G.
- Every cut in this campaign was meant to leave output unchanged, and
  each was checked by object hash. Generated code is the same as at the
  census, except for the runtime flips that landed in the same days.
- **Of the remaining backend gap of about 850G:**
  - **Chosen prices: about 100-150G.** These are quality work we pay for
    on purpose and keep. The cleanest example is regalloc2's additions,
    about 40G, which buy measured runtime. Others: the second and third
    copies of the forwarding, LICM and unroll steps, and the vectorizers
    beyond what LLVM runs.
  - **Flat work the two-IR design implies: about 300G.** This is mainly
    three things. Lowering pliron to CLIF and building pliron from MIR
    (108G) have no LLVM counterpart. Two whole IRs' worth of memory
    forwarding and CFG cleanup run, one per IR. 156 CLIF steps each pay a
    fixed per-function and per-instruction cost.
  - **Deferred structural items: about 100-150G of exact ceilings**
    *(corrected 2026-12-25: about 70G, with jumpthread's rounds and the
    inliner's cascade death both measured out, see section 3)*. These
    need rewrites that change output or the pass structure:
    - jumpthread's round structure (its support phases, about 55G;
      *2026-12-25: not a ceiling, inherent serialization, see section 3*);
    - the inliner's cascade-death ceiling (17-42G; measured on 2026-12-25 at
      about 1k ops, so effectively zero: see below);
    - per-region incremental facts in the CFG family (about 14G);
    - per-candidate rederivation in the loops and memory families.
- **Tiering is out of scope.** We did not pursue selective or tiered
  optimization (optimizing fewer functions, or less). It trades runtime
  for compile time, which makes it a research question of its own, noted
  for later.

## Setup

The setup is the census's:
- big-vps, x86-64 Linux, `nightly-2026-12-19`;
- the backend built with `-C force-frame-pointers=yes` and line tables;
- one rustc on polars_core 0.55.2 from the captured cargo command line;
- the step cache cold and on, with a fresh `PLIRON_CACHE_DIR` per run, as
  `popctime.py` runs it;
- `perf stat -e instructions:u` twice per build;
- `perf record -e instructions:u -c 8000000 --call-graph fp`, then
  `perf script --no-inline -F period,ip,sym,dso | census.py`, then
  `areas.py`.

The census-era tree was rebuilt and measured the same night on the same
host and command line, so both ends of the campaign are measured alike.
rg was not re-measured, because its captured dependency directory is gone.
Its last measurement was 2.82x stock (`3f486d59`, 2026-12-23).

## Totals (instructions:u)

| build | run 1 | run 2 | vs stock |
|---|---|---|---|
| census tree `306b4904`, census doc | 2259.9G | | 2.34x |
| census tree `306b4904`, rebuilt tonight | 2251.7G | 2248.7G | 2.31x |
| final `87a42bdd` | 1811.8G | 1812.1G | 1.86x |
| stock rustc + LLVM, tonight | 975.7G | | |
| stock, census doc | 964.9G | | |

Tonight stock reads 1.1% higher than in the census, and the rebuilt census
tree reads 0.4% lower, on the same toolchain and command line. Night-to-night
drift of that size is common on big-vps, which is why both ends were measured
tonight. The ratios use each night's own stock run.

## By phase (perf samples, G)

| phase | census | final | change |
|---|---|---|---|
| CLIF pipeline | 1012.9 | 904.4 | -108.5 |
| IR passes | 782.8 | 494.8 | -288.0 |
| Cranelift compile | 182.8 | 175.3 | -7.5 |
| pliron -> CLIF lowering | 92.1 | 66.5 | -25.6 |
| MIR -> pliron | 48.2 | 41.6 | -6.6 |
| frontend (rustc proper) | 139.4 | 127.0 | -12.4 |
| backend total | 2120.5 | 1684.3 | -436.2 |

The frontend moved too, although no change targeted it: its leaves are
36% allocator. This is consistent with the jemalloc arena settings that
changed in the same days (`PLIRON_JEARENA_EPOCH`/`_DECAY`,
`2026-12-23-decay-flip.md`). We claim no frontend saving.

## By area against LLVM

Rows are `areas.py` groups. LLVM's column is the census's leaf-symbol
lower bound, except for the inliner. For the inliner, round 2's samply
measurement (`2026-12-24-inliner-round2-attrib.md`) found that the leaf
attribution understated LLVM by about 3x. That gives LLVM's `InlinerPass`
about 115G on this crate.

| area | census | final | change | LLVM | final ratio |
|---|---|---|---|---|---|
| inliner | 426.3 | 234.5 | -191.8 | ~115 (samply) | ~2.0x |
| memory: loadfwd, dse, memcpyopt, nocapture, IPO summaries, ... | 378.1 | 300.6 | -77.5 | 111.2 | 2.7x |
| CFG restructuring | 365.9 | 320.0 | -45.9 | 19.8 (lower bound) | — |
| loops/vectorization | 156.9 | 135.2 | -21.7 | 69.8 | 1.9x |
| peephole/egraph/instcombine | 143.5 | 142.7 | -0.8 | 137.9 | 1.0x |
| SROA and slots | 135.6 | 105.3 | -30.3 | 9.8 (lower bound) | — |
| isel/emit/vcode | 100.4 | 99.1 | -1.3 | 146.1 | 0.7x |
| regalloc2 | 82.4 | 76.3 | -6.1 | 54.9 | 1.4x |
| pliron -> CLIF lowering | 92.1 | 66.5 | -25.6 | none | |
| MIR -> pliron | 48.2 | 41.6 | -6.6 | (in LLVM's IR core) | |
| ranges/vrp | 36.1 | 33.6 | -2.5 | (in its LVI) | |
| pipeline infra (step cache, knobs, gates) | 49.1 | 25.9 | -23.2 | none | |
| Cranelift IR copies | 24.3 | 24.9 | +0.6 | | |
| unmapped CLIF steps and IR passes | ~81.6 | 76.5 | -5 | | |

The CFG and SROA rows have no ratio, because LLVM's leaf lower bound
there is known to be loose. 31% of LLVM's samples land in IR core, ADT
and analyses that the leaf classifier cannot split. LLVM's CFG work also
lives partly in `SimplifyCFG` utilities, LVI and the dominator-tree
updater. The inliner's 25x turned out to be 2.5x once LLVM was unwound,
so treat any ratio built on a leaf bound with the same suspicion.

Final top buckets:
- `inline` 218.9G;
- jumpthread 92.5G;
- regalloc2 76.3G;
- memcpyopt 65.9G;
- ifconv2 53.7G;
- sroa 49.7G;
- loadfwd 47.0G + loadfwd2 38.7G;
- egraph 42.0G;
- clifpeep 40.1G;
- sameargs 37.7G;
- nocapture 37.4G;
- emit 37.0G;
- FnLower 36.4G.

The backend's buckets reach 50% of its cost at 14 and 90% at 75, out of
265. The CLIF pipeline's largest step is 10.2% of it.

## What the campaign removed

Each line is the polars_core delta its own note measured, against its own
base. The bases differ, and two step-cache settings were in use, so the
lines add up to about 451G, not exactly the 438G above. Runtime flips that
landed in the same days also add some compile cost back. Every change on this
list left the objects identical.

| front | change | polars_core | note |
|---|---|---|---|
| inliner | call-graph bookkeeping (`Adj` distinct callers, purge pacing), per-run callee memo, `lean_cost` early exit, ... | -87.8G | `2026-12-23-inliner-cost.md` |
| inliner, IR helpers | cloning cost, jumpthread rounds, IR helper cost (`fe5b961f`, `fa436c2d`, `e29852a4`) | -59.1G | `2026-12-23-clone-jt-cost.md` |
| inliner | `PLIRON_INLINE_MOVE`: move a callee's last body instead of cloning it | -38.2G | `2026-12-24-inline-move.md` |
| inliner | invoke probe tags | -22.3G | `2026-12-23-invoke-tags-jtdirty-census.md` |
| inliner | `PLIRON_INLINE_CARRY`: the full run's memos carried into `inline2` | -18.4G | `2026-12-24-inline-carry.md` |
| inliner | `MOVEKIND`, `FROZENLA` | -13.0G | `2026-12-24-inline-movekind.md` |
| infra | step-cache keys xxh3 instead of SHA-256; slp doomed pairs | -39.7G | `2026-12-24-stepcache-keyhash.md` |
| CFG family | tailmergep, edgespec, webmerge_ctx, diff_b, jumpthread users, fold_const_branches | -35.8G | `2026-12-24-cfg-family-attrib.md` |
| memory, misc | constant-factor batch | -25.9G | `2026-12-24-constfactor-memfwd-shape.md` |
| lowering | Tarjan `cycle_blocks`, SCC `const_bits`, `rpo_split`, worklist `cold_blocks` | -23.7G | `2026-12-24-sroa-fnlower-attrib.md` |
| sroa, domcheck | Dom successor buffer, `loop_depths`, DCEPAD one walk, accesses pool, ... | -12.7G | same |
| loops family | licm, indvars, unroll per-candidate work | -8.9G | `2026-12-24-loops-family-attrib.md` |
| loadfwd | three rounds | -16.3G | `9d49d272`, `ec8f49a2`, `c959446c` |
| IR infra | callgvn, `compact_ir_pools` radix sort, proots edge facts, `nonnull_values` map, xoridem, uses | -39.7G | commits `2bed5fb9` ... `3842dfad` |
| memcpyopt | shared per-candidate walks | -4.4G | `2026-12-24-memcpyopt-walks.md` |
| regalloc2 | region-split preg walk, Potts index | -5.3G | `2026-12-24-regalloc-attrib.md` |

Three patterns account for most of it:
- **Quadratic bookkeeping.** Per-site sets of a callee's callers, a
  linear search per leaf, an O(n²) DFS per block, sweeps of every table.
- **Rederivation.** The same cost walk or analysis was recomputed per
  site, per candidate, or per inliner run.
- **Cloning a body that was about to die.**

None of the three needed an output change.

## What remains, and why

### 1. Chosen prices (we pay these on purpose)

These are compile-time costs of quality we bought, each with a runtime
measurement on file. Removing one would trade the runtime parity goal for
compile time. That is the tiering question, deferred.

- **regalloc2's additions, about 40G. This is a CHOSEN price.**
  - Stock ion's core costs 30-33G on polars_core, less than LLVM's 54.9G.
  - The 76G total is the core plus three passes we added:
    - region splitting (`PLIRON_RA2_REGION`) 22.4G at measurement;
    - Potts relabelling (`PLIRON_RA2_POTTS*`) 14.2G;
    - postopt (`PLIRON_RA2_POSTOPT`) 8.5G;
    - less 5.3G since (`REGION_WALK`, `POTTS_OIDX`).
  - Each was flipped on for executed-instruction wins on the held-out
    programs. Region split's flip, for example, was compression -3.14%,
    pulldown -1.04%, regex -0.87%, html -0.67%. Potts and its copy and
    piece modes add 0.1-0.45% each.
  - What would reduce this price is selectivity: run region split only
    where splits are contested, or Potts only on functions with edge moves.
    That trades quality for compile time, so it is the deferred tiering
    question.
  - It is not waste. The constant factors inside these passes have been
    worked (`2026-12-24-regalloc-attrib.md`).
- **Repeated steps that exist because a later step re-opens what an
  earlier one closed.**
  - The repeated steps are `loadfwd` + `loadfwd2` (85.7G), `licm` +
    `licm3` (40.3G with the rest of the family), `unroll` + `unroll2`
    (21.1G), `vrp` + `vrp_late`, `memcmpk2`, `selknown0`, `nfold0`,
    `mergethread2`.
  - Each second run was added with a measured runtime win: `unroll2` for
    nalgebra's matrix products, `loadfwd2` for what the late egraph
    exposes.
  - LLVM runs GVN and LICM more than once too. The price is that our
    copies are whole-function steps, not interleaved with an SCC walk.
- **Vectorizers and loop shapes beyond LLVM's default pipeline**, part of
  loops/vec's 135G against LLVM's 70G. These include slp's accumulator and
  recurrence modes, `punroll`, `ivmerge`, `ivsr`'s scratch compiles, and
  loopvec's interleaving. Each has a runtime note in AGENTS.md.
- **The step cache, 25.9G cold (1.4%, was 49.1G).** This is the cost of
  computing keys and storing results on a cold build. Warm rebuilds get it
  back.

Estimate: about 100-150G of the gap, depending on how much of the
loops/memory excess is counted as second copies.

### 2. Flat work the design implies

These costs come from having two IRs and a long CLIF pipeline. They are
already near-linear, and the constant factors have been worked.

- **Building and translating IRs that LLVM does not have, about 133G.**
  - MIR -> pliron is 41.6G. It is what rustc_codegen_llvm's IR building
    costs on LLVM's side, but LLVM's IR core is cheaper per op than
    pliron's ColMap-keyed IR: 28% of the IR passes' leaves are pliron IR
    accessors.
  - pliron -> CLIF lowering is 66.5G. The about 25G of waste the
    attribution found in it is gone. What is left is per-op translation:
    - `lower_op_inner` about 30G;
    - SSA construction for promoted slots, through Cranelift variables
      (`seal_all_blocks` about 4G);
    - per-function setup.
  - Cranelift `Function` copies are 24.9G.
- **Memory forwarding and CFG cleanup done once per IR.**
  - pliron runs memcpyopt, constload, callgvn and the Datalog IPO
    summaries (nocapture 37.4G, guardelim 18.8G, nowrite 9.8G).
  - CLIF runs loadfwd, dse, lcse, slotmerge and slotprom.
  - The pliron side cannot see CLIF's lowered addressing. The CLIF side
    cannot see rustc's aliasing facts, except where they are carried
    (`scopedfwd`, vfacts).
  - LLVM does both jobs in one IR.
  - Folding them into one side is a redesign. It is not a pass fix.
- **156 CLIF step buckets at a flat per-instruction cost**, plus a fixed
  setup per function. Most functions are small: 71% of polars_core's
  functions have no loop, yet licm pays its setup on them.
  - The long tail is the cost: 75 buckets reach 90% of the backend.
  - A shared, version-keyed analysis cache (`pipeline.rs::Analysis`)
    already exists. The rest is each step's own scan.
  - 2026-12-25: 36% of the CLIF pipeline's time (rg corpus replay) is
    step runs that change nothing. That is a different genus from the
    caches: paid cold, on every function, and caching does not touch it.
    Pipeline specialization (per-function step lists, prescreens) would
    act on it (`2026-12-25-rebuild-front.md` §5).
- **SROA's per-split constant**, part of SROA/slots' 105G.
  - Splitting on polars_core is productive: on regex-syntax 4,759 of 8,600
    round-0 split calls rewrite, and refusals are cheap.
  - The constant comes from two places. Each candidate does its own use
    walk; LLVM's SROA partitions all slices of an alloca in one pass.
    Promotion also goes through Cranelift variables, not mem2reg.
  - The census's "14x" compares against LLVM's leaf lower bound of 9.8G,
    which is loose (see above). No chosen price is known here.
  - Matching LLVM here means rewriting SROA around one slice partition
    per alloca (`2026-12-24-sroa-fnlower-attrib.md`). It is not a
    constant factor.

Estimate: about 300G of the gap.

### 3. Deferred structural items (exact ceilings, need a rewrite)

These have measured ceilings. Each needs a change to output or to pass
structure, which the coordinator kept out of this byte-identical campaign.

- **jumpthread's rounds.**
  - jumpthread is 92.5G, still the largest CLIF step.
  - About 60% of it is per-round support: CFG and dominator tree rebuilt,
    the trivp, deadp and domcond scans, and the nested ifconv. 1,315
    capped calls run all 8 rounds and take 37% of the step's time.
  - The threading itself is noise. A thread locks its region, so a chain
    of threads through one region takes one round per link.
  - `PLIRON_JT_BATCH` (opt-in, held) measured only -0.3..-0.5%, and it
    moved the loop-depth-weighted static score by 2-17x in a few dozen
    functions. Batching alone is not the lever.
  - The ceiling, about 55G, needs dominator-tree and facts updates per
    edit instead of per round, which is a rewrite of the step
    (`2026-12-24-cfg-family-attrib.md`).
  - *Correction (2026-12-25): this is inherent serialization, not a
    recoverable ceiling. The rewrite was built and measured
    (`PLIRON_JT_INC`, `2026-12-25-jt-incremental.md`; the code was
    dropped). 44% of the round loop is single-edit rounds after round 0,
    and each is one repair thread whose lock covers most of a loop: every
    other candidate in the loop waits for the next round. A region round
    that keeps output equal must rescan those blocked candidates, so it
    costs a full round: polars_core insn:u unchanged (+0.07G). Leaving
    them out saves 4.1G (-0.23%) and moves the weighted output against us
    (std +2.04%, polars corpus +0.025%). What sets the round count is the
    repair lock, i.e. what is threaded per round, so the support phases
    are a price of this threader, not a deferred item.*
- **The inliner's cascade-death ceiling, 17-42G.** *Correction
  (2026-12-25): measured directly, it is empty. On polars_core 1,110 of
  31.5M inlined ops are a last clone whose callee dies later, all of them
  xcgu copies that go home. The 17-42G was slack in an upper bound
  (`2026-12-25-cascade-death-frozenskip.md`). The rest of this bullet
  stands as written on 2026-12-24.*
  - The move took 38G of the "last copy" volume. The rest is bodies whose
    last caller dies later, by cascade or in the final `free_dead` sweep.
    A byte-identical inliner cannot know that at inline time.
  - Recovering it needs one of these:
    - predicting cascade death;
    - an inline order in which the last site comes first;
    - deciding all of a callee's sites together.
  - All three change output (`2026-12-24-inline-carry.md` §4).
  - Separately, the inliner works on raw IR, LLVM's on simplified IR.
    Simplifying before cloning, as we can do it today
    (`PLIRON_INLINE_SIMP=2`), costs +19.6%. The structural answer is
    LLVM's per-SCC interleaving of simplification and inlining, which is
    a pipeline redesign.
- **Incremental facts in the CFG family, about 14G.**
  - On every call, even dirty rounds, webmerge_ctx rebuilds
    `facts_cfg`/`web_nf_facts`/`canon_map_facts` over the whole function,
    plus `resolve_all_aliases`.
  - Facts kept per dirty region would be exact but a rewrite.
- **Per-candidate rederivation in loops (about 33G) and function-wide
  analyses built per step (about 23G)** (`2026-12-24-loops-family-attrib.md`).
  memcpyopt and loadfwd have the same pattern on a smaller scale.

Estimate: about 100-150G of exact ceilings. None can be had without
changing output, and the large ones need a rewrite. *Corrected
2026-12-25: about 70G (CFG-family regional facts about 14G, loops and
function-wide analyses about 56G, both upper bounds); jumpthread's 55G
and the inliner's 17-42G are measured out.*

### 4. The rest

The classes above cover roughly 500-600G of the 850G backend gap. The
remainder has no one cause. It is the sum of the areas where we are
1.0-1.4x LLVM:
- peephole 1.0x;
- regalloc's core;
- isel/emit 0.7x, below LLVM;
- ranges.

It also includes the leaf-bound uncertainty in LLVM's column, which hides
some of LLVM's own CFG and SROA cost. Some of the "about" figures in
classes 1-3 also overlap. The classes give orders of magnitude, not a
partition.

## Answer: why is compile time still 1.x-1.9x?

polars_core is 1.86x stock in user instructions.
- The frontend is at parity, so all of the gap is in the backend, which
  runs at 2.0x LLVM.
- Of the backend gap:
  - roughly a sixth is quality we chose and keep;
  - roughly a third is the cost of having two IRs and a long CLIF
    pipeline;
  - roughly a sixth is structural work with known ceilings, deferred
    because it changes output (*2026-12-25: about a twelfth, after
    jumpthread's rounds and the inliner's cascade death were measured
    out*);
  - the rest is spread thin over areas already near LLVM's cost.
- Constant-factor and linearity waste is no longer a large term.
  - The campaign removed about 438G (19.5%) of it with output unchanged.
  - Apart from the inliner (12% of the compile), no bucket is above 5.1%.
  - The attributions of the last fronts (regalloc, sroa, FnLower) found
    chosen prices and design costs, not waste. FnLower's waste is the
    exception, and it was removed.

Future compile-time work should start from class 3, the deferred
rewrites with measured ceilings, or from a decision on class 1 (tiering).
Further constant-factor passes over the same profile should not be the
starting point.
