# Shared analyses across CLIF passes: scope and ceiling (2026-12-21)

This is a design scope only; nothing was built. The question: how much
CLIF pipeline time goes to recomputing analyses (CFG, dominators,
loops, `Uses`, ranges, proots facts) that a shared cache with exact
invalidation would not rebuild, and what that cache would cost to
build.

**Answer.** Rebuilds of an IR state the same analysis already
described are **4.3–5.7% of CLIF pipeline time**. All analysis
construction together is 11–14%. On regex-automata's live compile
(CLIF pipeline 3.9 s CPU) the ceiling is about 0.2 s CPU: 2% of the
compile and about 7% of its gap to LLVM. About 70% of the ceiling is
the CFG family (cfg, domtree, loops). That part needs no declared
invalidation, because the pipeline already checks the CFG by content
(`edge_fp`). The value-level remainder (`Uses`, ranges, facts) has no
cheap content check, so reusing it needs declarations, and a wrong
declaration is a stale analysis, i.e. a miscompile. The jumpthread
warning applies only past the ceiling: incremental *update* of
dominators, ranges or edge facts after a real edit is the same
dominator-derived dirty-set problem
(`2026-12-21-dse-persistent-demands.md`). Exact reuse does not touch
it.

## What exists today

`pipeline.rs::Analysis`, one per function pipeline:

- **cfg, domtree, loops** (`cfg`, `dt`, `la`): built lazily
  (`cfg_dt`, `cfg_dt_la`, `materialize`). A mutating step bumps
  `ver`; the cache keeps cfg/dt/la and marks them `cfg_dirty`. The next
  read compares `edge_fp(func)` (entry plus every block's branch edges)
  with the fingerprint taken at build time. If they match (a
  value-only rewrite), the analyses are kept. Otherwise they are
  rebuilt into recycled shells (`spare_*`). This is content-checked and
  needs no declaration.
- **Value-keyed caches**: `uses` (keyed on `(ver, num_insts)`),
  `facts` (`proots::facts_cfg`), `amap` (the param alias map), `iso`
  (`loadfwd::isolated`, also keyed on the noalias set sizes). All are
  dropped on every `bump` and `invalidate`.
- `jumpthread::Cd` borrows cfg/dt out of the cache and returns them
  (`take_cd`/`restore_cd`).
- `Step::mutates` is the only declaration a step makes. `run_step`'s
  `fired` (count > 0 or a size change) drives the idle-step
  bookkeeping, not cache validity.

Consumers. About 35 step files read the cache (`an.cfg_dt`,
`an.uses`, `dse_inputs`, `lf_inputs`, ...). **63 files build their
own** analyses: 210 `ControlFlowGraph`/`DominatorTree::with_function`
sites plus local `Uses::new` and `Ranges::new`. Most steps have the
signature `fn(&mut Pipe, &mut Analysis)` at the pipeline level but
call a pass function that takes only `&mut Function`. The vendored
egraph (`Context::egraph_pass`) computes its own cfg and domtree.

## Method

The vendored `ControlFlowGraph::compute`, `DominatorTree::compute` and
`LoopAnalysis::compute`, and pliron's `Uses::build`, `Ranges::new`,
`proots::facts_cfg`, `proots::alias_map` and `loadfwd::isolated`, were
wrapped to time each build. Each build is keyed by a fingerprint of
exactly its input:

- cfg, domtree, loops: entry plus every (block, branch inst,
  destination);
- uses: every instruction's resolved operands;
- ranges, facts, alias map, isolated: the printed text of every
  instruction.

A build is a **duplicate** when its fingerprint equals the last build
of the same kind in the same function's pipeline: a cache with perfect
invalidation would have returned it. (Matching *any* earlier build
instead of the last adds 0.1%, so memoizing by content across versions
gains nothing.) Builds are attributed to the running step. The
instrumented ms of nested kinds are inflated, because `alias_map`
calls `facts_cfg`, whose fingerprint was timed inside it. So time
shares come from a sampling profile of the uninstrumented run, and
duplicate fractions from the counts. The patch was not committed. Its
shape is above: a thread-local per-function table reset at
`run_pipeline`, recording `(kind, fingerprint, ns)`.

`clif-check bench` with `PLIRON_MEMCACHE=0 PLIRON_STEPCACHE=0`:
regex-automata's corpus (1,699 functions, pipeline 4.46 s), and every
8th function of the std corpus (622 functions, 1.96 s).

## Results

regex-automata corpus:

| analysis | builds | duplicates (count) | share of pipeline (profile) | duplicate time (instrumented ms) |
|---|---|---|---|---|
| cfg | 122,520 | 102,577 (84%) | 3.7% | 105 of 165 |
| domtree | 93,798 | 73,913 (79%) | 2.8% | 66 of 128 |
| loops | 38,813 | 27,365 (71%) | 0.3% | 6 of 14 |
| uses | 32,988 | 16,020 (49%) | 2.8% | 22 of 126 |
| ranges | 13,242 | 5,595 (42%) | 1.3% | 21 of 61 |
| proots facts | 39,619 | 20,349 (51%) | 1.2% | 23 of 59 |
| alias map | 10,518 | 3,201 (30%) | 0.7% | (nested) ~10 |
| isolated | 3,887 | 239 (6%) | 1.0% | 1 |
| `edge_fp` checks | | | 0.5% | |
| **total** | | | **14.2%** | **~254 ms = 5.7%** |

std (every 8th function): 11% in analyses; duplicates cfg 35, domtree
20, loops 2, uses 7, ranges 6, facts 11, alias map ~4 ms, about
**85 ms = 4.3%** of 1.96 s.

Duplicates are diffuse across the pipeline. Half of the duplicate
time is in 19 of the 117 steps that ran, 80% in 46. The largest step
holds 4%:

| step | cfg | domtree | loops | uses | ranges | facts (builds per function) | build ms | duplicate ms |
|---|---|---|---|---|---|---|---|---|
| jumpthread | 4.1 | 4.1 | 0.2 | | | | 45.1 | 6.1 |
| licm | 0.1 | 0.1 | 1.0 | 0.9 | 0.1 | 1.6 | 26.6 | 10.1 |
| looprot | 0.3 | 0.3 | 0.5 | 0.4 | | | 22.1 | 0.9 |
| loadfwd | 3.8 | 1.2 | 1.0 | 0.4 | | 2.5 | 20.9 | 9.5 |
| scopedfwd | 0.6 | 0.3 | 0.3 | 0.1 | | 0.2 | 17.6 | 8.9 |
| ifconv2 | 1.2 | 1.2 | 0.2 | | | 1.0 | 15.4 | 10.0 |
| licm2 | 0.1 | 0.1 | 1.0 | 0.9 | 0.1 | 1.7 | 15.0 | 6.2 |
| licm3 | 0.1 | 0.1 | 0.3 | 0.2 | 0.1 | 0.8 | 14.1 | 9.1 |
| unroll2 | 0.2 | 0.2 | 0.1 | 1.0 | | | 11.8 | 3.9 |
| mergechain | 0.9 | 0.9 | 0.3 | 1.0 | | | 11.8 | 1.6 |
| egraph | 3.9 | 3.9 | 0.9 | | | | 10.9 | 9.6 |
| egraph2 | 3.8 | 3.8 | 0.9 | | | | 7.8 | 7.4 |
| vrp | 0.5 | 0.5 | 0.5 | | 1.3 | | 9.9 | 4.9 |
| stubhoist | 2.4 | 2.4 | 1.2 | | | | 8.7 | 5.5 |
| clifpeep | 2.0 | 2.0 | 1.0 | | | | 7.5 | 4.0 |

Two patterns: a pass that builds its own CFG and domtree at entry
right after a step that changed no edges (egraph, egraph2: 95–99% of
their builds are duplicates), and loops inside a step that rebuild
after a sub-transform that did nothing (licm's facts and uses,
loadfwd's cfg). jumpthread's 4.1 builds per function are mostly real:
it edits edges between rounds (`2026-12-21-dse-persistent-demands.md`).

## Options and their cost

**A. Route the CFG family through `Analysis`** (no new invalidation
model). Pass the cache's cfg/domtree/loops into the 63 files' entry
points instead of `with_function`. The egraph entry takes them as
arguments. A pass that edits edges mid-step calls `an.invalidate()`
where it now rebuilds. The `edge_fp` check makes a missed invalidation
a rebuild rather than a stale read, as long as the pass reads through
the cache *after* its edit. The real hazard is a pass that holds a
borrowed domtree across its own edit: today's local copies have the
same hazard, and the `debug_assert` in `materialize` catches it in a
debug-build corpus replay. Ceiling 177 ms of the 254 (cfg 105, domtree 66, loops 6) on
regex-automata. Each avoided CFG build becomes an `edge_fp` walk (a
pass over every block's terminator: no CSR build or sort, but not
free). A realistic gain is 2.5–3.5% of the CLIF pipeline. The work is
mechanical but wide (about 210 sites, 63 files), and it can land one
pass at a time, byte-identical. This is where the ratio is best.

**B. Declared invalidation bits** (each step says what it may
invalidate: edges, values, memory facts). Needed only for the
value-level caches (`Uses` 22, ranges 21, facts 23, alias map ~10 ms:
about 75 ms, 1.7%), because those have no check cheaper than a
rebuild. Fingerprinting `Uses`' input costs about what building
`Uses` does. `fired` cannot serve as the bit: it is "count > 0 or size
changed", and an in-place operand rewrite that a pass does not count
leaves both unchanged. A wrong declaration is a stale analysis and a
miscompile, with no cheap detector. Adopting it would need a
`PLIRON_VERIFY=full` mode that rebuilds and compares every cached
analysis, plus an audit of the 117 steps' counts. Too much risk for
1.7%.

**C. Incremental maintenance** (update dominators, loops, ranges and
facts after an edit instead of rebuilding). This is the only way past
the 5.7% ceiling, toward the 14% that all analysis construction costs.
It is the jumpthread shape: ranges' edge facts and proots facts are
inherited down the dominator tree, so a changed edge dirties every
fact below it, and exact dirty sets need the dominator update itself.
Not tractable at a reasonable cost; not recommended.

## Recommendation

If compile time needs another 2–3% of the CLIF pipeline, do A, one
step file at a time, starting with egraph/egraph2, ifconv2, loadfwd,
licm/licm2/licm3 and scopedfwd (about 40% of the duplicate time).
Check byte-identity with `ident.py` and the corpus vcode check per
step. Skip B and C. At about 2% of regex-automata's compile, the whole
ceiling is smaller than the concentrated items already taken this
round (dse treap, memcpyopt, encode).

## Addendum: the CFG family, done as a memo (same day)

Instead of plumbing `Analysis` through 63 step files, vendored Cranelift
now memoizes the last CFG, dominator tree and loop analysis per thread,
keyed on the exact edge list (`analysis_memo.rs`, `PLIRON_ANMEMO=0` off;
`PLIRON_PATCH.md`). The key check is a walk of `visit_block_succs` and a
`Vec` compare: it does not eat the win.

| measurement | memo off | memo on |
|---|---|---|
| regex-automata corpus, `clif-check bench`, instructions | 54.77G | 52.99G (-3.3%) |
| std every 8th fn, instructions | 28.94G | 28.26G (-2.4%) |
| whole regex-automata compile, instructions (3 runs) | 132.75-132.98G | 130.72-130.85G (-1.6%) |

Byte-identity: 92/92 objects of the ctime inputs, and `clif-check codegen
--vcode` identical on both corpora. The value-level caches (option B)
stay out: they have no exact check cheaper than a rebuild.
