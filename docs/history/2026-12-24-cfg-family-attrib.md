# 2026-12-24: CFG restructuring family, first attribution (polars_core)

Tree 1ebbfa65, x86-64 Linux (big-vps), frame-pointer release backend,
`perf record -e instructions:u --call-graph fp` at period 8M on the
polars_core compile (2066.20G insn:u, object hash `5d67f82f33c9f157`).
Census: backend 1933.7G, CFG restructuring 352.7G (18.2%).

## The family by step (census, G insn:u)

jumpthread 95.4, ifconv2 59.8, sameargs 40.9, mergechain 24.1, edgespec
20.2, tailmergep 16.1, edgefwd 14.3, tailmerge 9.8, taildup 7.1 (+latch
5.6, scan 4.2), bittab 6.9, jtround 6.7, rangefold 5.6, edgesink 5.4,
paramsink 4.8, constbr 4.2, celim 3.6, stubhoist 3.5, mergethread
2.9+2.6, brthread 2.2.

## webmerge_ctx is one engine under three steps

`clifpeep::webmerge_ctx` is 81.3G inclusive:

| caller | G |
|---|---|
| `cparm` (in `ifconv2`) | 45.8 |
| `sameargs` (both steps) | 27.8 |
| `webmerge` | 7.7 |

Inside it: `{closure#26}` 19.7, `OnceCell<(proots::Key,u64)>` init 9.8,
`proots::web_nf_facts` 5.9, `resolve_all_aliases` 5.2, `{closure#37}`
3.8, key/vec building ~8, `facts_cfg` 2.4, `canon_map_facts` 2.3, self
7.8.

## jumpthread (`run_rnn_cd`, 93.7G)

| part | G | what |
|---|---|---|
| `round_reuse` | 24.4 | threading; `NonNull::new_ext` 6.6 (`edge_aux_deps`), `UsersLazy::contains` 6.3, `edge_facts` 1.2, `eval` 0.8 |
| `ifconv::run` | 13.5 | nested; `edge_ok` 4.0, `resolve_arm_to` 2.3, own CFG+domtree 3.2, `Flat::ensure` 1.6, `Msets` 1.3 |
| `Cd::get` | 9.0 | CFG 6.4 + domtree 7.2 recompute (13.7 over all callers) |
| `remove_trivial_params_inc` | 8.9 | half `reads_param_cone` |
| `fnn_keep` | 7.9 | `NonNull::new_ext` 4.2, `fold_null_tests_cd` 2.3 |
| `fold_dominated_conds_at` | 6.9 | `dominated_conds` |
| `remove_dead_params_bl` | 6.1 | self |
| unreachable, dead insts, merge_chains | 6.0 | |
| self | 5.5 | |

Per-round trace (`PLIRON_TRACE=pliron::jumpthread=info`, `clif-check
bench` on the polars corpus, 26,584 calls, 24.6 s traced):

- 1,315 calls run all 8 rounds (`PLIRON_JT_ROUNDS` cap): **9.1 s, 37%**;
  median 157 blocks, max 1,344. nn+round 3.4, ifconv+bypass 2.0, trivp
  1.7, deadp 0.7, domcond 0.6.
- Rounds after the first whose threading made exactly one edit: 17,430
  rounds, 7.0 s (28%). Zero edits: 16,198 rounds, 2.2 s.
- round 0 8.3 s, middle rounds 11.5 s, final round 2.7 s.

clcg (aarch64, local) has the same shape: 435 capped calls are 57% of
jumpthread's time, and in rounds after the first the support phases
(trivp, deadp, domcond, ifconv+bypass) are productive in 3-30% of their
runs.

## Why ~18x LLVM

The threading itself is not the cost. LLVM's `JumpThreading` threads
an edge as soon as it finds it, with its LVI cache kept up to date. Our
`round_reuse` locks the blocks of each "repair" thread (`seen`/
`regseen`). A later candidate whose region overlaps a locked block is
skipped until the next round. So on large functions one region yields
one edit a round, and the function is still unconverged at the 8-round
cap. Each round then pays whole-function support again:

- CFG + domtree recompute;
- trivp/deadp/domcond scans;
- the nested ifconv;
- a NonNull rebuild after any param removal.

Verification (`PLIRON_JT_CHECK`) is off and costs nothing. About 60% of
the step is that per-round support, ~25% is round_reuse's own
analyses, and the actual rewrites are noise.

## Byte-identical fixes

Each commit leaves polars_core's object hash `5d67f82f33c9f157` and
every std/clcg `clif-check codegen` code hash unchanged. Polars insn:u
is one run each (noise about +-3.5G):

| commit | change | polars insn:u |
|---|---|---|
| base `1ebbfa65` | | 2066.20G |
| `f0718836` tailmergep | `display_inst` keys only for blocks whose coarse shape (opcodes, constant types, jump targets, length) another block shares | 2061.23G |
| `304783a5` edgespec | a cone keeps only uses whose def block is not a cone dominator, one per def; each block's uses decoded once | 2051.23G |
| `b4a4c94b` webmerge_ctx | `param_drops` as a set; phase C class leaders by hash (was O(surv^2)) | 2047.69G, 2045.48G |
| `33eab4d8` diff_b | the param-pair chase walks predecessor edges in place (no `edges_to` Vec per node, one branch decode per edge) | 2044.37G |
| `8c439af4` webmerge_ctx | no `apply_param_drops` when nothing is dropped; reverted in `5ed5b8f0`: dead code (`webmerge_ctx` returns earlier when nothing is dropped) | 2044.96G |
| `9a873200` jumpthread | jumpthread's lazy users index scans a use block once for all def blocks | 2045.44G |
| `e290c519` edgespec | `compute_cone`'s three per-cone hash tables become stamped `SecondaryMap`s | 2039.29G, 2036.60G |
| `a95c8e01` webmerge_ctx | phase C computes signatures only for members of classes with two or more slots (refinement only splits), `key_rep`'s slot test through the slot map | 2034.96G, 2035.38G |
| `0a27ed78` fold_const_branches | its second eval pass only when some arg is defined after its use in layout | 2031.66G, 2030.75G |

Base reran at 2066.24G and 2068.59G (mean of three 2067.0G), es2 at
2052.23G: one polars run is good to about +-1.5G, so the UsersLazy
change is within noise there; its profile delta is real
(UsersLazy::contains 6.06G -> 4.63G, round_reuse 27.2G -> 25.3G). The
local `clif-check bench` on three functions moves about +-1% between
identical runs, which is how `8c439af4` looked like -1.0%. Total 2067.0G ->
2031.2G, -1.73%, output hash unchanged throughout.

Locally: clcg tailmergep step 626 -> 419 ms; the three heaviest polars
webmerge functions 5.55G -> 5.33G (webmerge_ctx) -> 5.21G (diff_b)
instructions.

Profile (polars, same method) against the base:

| item | base | `e290c519` | `0a27ed78` |
|---|---|---|---|
| jumpthread::run_rnn_cd | 93.7G | 90.4G | 91.3G |
| webmerge_ctx | 81.3G | 74.3G | 72.6G |
| of it `diff_b` | 14.1G | 11.3G | |
| edgespec::run | 34.7G | 21.2G | 21.8G |
| tailmergep | 16.1G | 9.3G | 9.2G |
| const_sweep (cparm, sameargs) | 12.3G | | 10.2G |

## What is left without changing output

The remaining cost is whole-function work repeated per round, each
pass already linear and already skipping what its staleness flags
allow: jumpthread's `remove_dead_params_bl` (5.4G self), trivp's
operand cones (4.0G), `dominated_conds` (3.2G), the per-round CFG and
domtree (`Cd::get`, about 9G), NonNull's seed fixpoint (3.3G self);
webmerge_ctx's per-call `facts_cfg`/`web_nf_facts`/`canon_map_facts`
(about 10G, whole-function even on a dirty round) and its
`resolve_all_aliases` + use rewrite on every committing call (about
4G). None of these has a constant-factor fix left of the size of the
ones above; making them incremental (facts per dirty region, CFG and
domtree updated per edit) is exact in principle but a rewrite of each.
The lever with the most behind it changes output: fewer jumpthread
rounds by applying non-overlapping repair threads together, which the
coordinator kept opt-in for later.
