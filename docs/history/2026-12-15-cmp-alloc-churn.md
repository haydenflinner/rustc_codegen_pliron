# CMP: alloc churn (Vec/HashMap-per-pass-per-fn) — profile + top-3 fixes

Dispatch: attack the ~11% alloc-churn pocket on the regex-syntax compile-time
profile, top ~3 sites, byte-identical codegen.

## Profiling

DHAT was dead for attribution: `clif-check` statically links mimalloc and
rustc bundles its own allocator, so DHAT saw only init noise. Built a
site-bucketed counter instead: a TLS "current site" slot + name registry in
`pliron-cfg` (`alloc_site`, `alloc_site_wrap`, `asite!`, `asite_guard!`),
counted by `CountAlloc` (a `#[global_allocator]` wrapper over `MiMalloc`) in
`clif-check` under `PLIRON_ALLOCSTATS=1`. `run_step`/`run_named` set the site
from `Step::alloc_site`; `asite!` sub-sites split hot regions inside a step.
Prints a sorted bytes/blocks table after each `bench` rep.

## Findings (std corpus, 5427 fns, one rep)

Initial top sites: `jt::trivp` 7.05GB (inside jumpthread), `ifconv2::cparm`
2.30GB, `lf::setup` 1.52GB, `(outside-steps)` 1.71GB (bench-harness
parse+clone, not real compile work). Sub-site decomposition moved the
ifconv2 mass inside `webmerge_ctx`: `wm::scan` 3.74GB + `wm::nf` 1.53GB +
`wm::canon` 0.32GB + `wm::facts` 0.17GB; `lf::setup` split to `lf::bounds`
1.09GB + `lf::pmroots` 0.22GB + `lf::iso` 0.19GB.

## Fixes landed

1. **`jt::trivp` cone scratch** — `reads_param_cone` built a fresh
   `FxHashSet<Value>` per operand-cone walk (~1.5M walks, ~4.7KB each).
   `Cone` is now `#[derive(Clone,Copy)]` `Overflow|Full(u32,u32)` — a
   slice of a `member_flat` append-only array in `ConeScratch` (held on
   `TrivpInc`; survives rounds, per-fn lifetime); the cones memo moved
   onto `TrivpInc` too. **7.05GB -> ~72MB (-99%)**.
   Correctness note: the first version stored an *epoch* into a shared
   `marks` array — but a later cone walk overwrites `marks[w]` for
   shared members, so a memoized `Full(e)` queried afterwards could
   false-negative (param wrongly removed). The corpus + appbench didn't
   happen to trip it; `member_flat` makes membership exact forever
   instead. (Review catch, not a test catch.)

2. **`proots::bounds` CSR** — `users`/`pargs` were `VMap<Vec<Value>>`: one
   small `Vec` per value (~350 allocs/fn). Replaced with two-pass CSR
   (`uoff`/`uflat` + `poff`/`pflat`); keys match the map version exactly
   (inst args index by `ra(a)`, edge args by `a`, param rows by `p`).
   **1.09GB -> 0.39GB (-64%)**.

3. **`affine_nf`: Ascent -> hand-rolled chain collapse** — the `AffN`
   Datalog program rebuilt hash-indexed relations per `webmerge_ctx` call.
   The two rules are a path-compressed chase (SSA: one `aff` row per
   value); `nf` itself is the chase memo, `path.len() > affs.len()`
   detects `aff` cycles (Datalog: no `off` row — matched). Sparse
   `FxHashMap` for `aff` (dense `VMap` over the value space regressed it
   to 2.45GB first). **`wm::nf` 1.53GB -> 1.26GB (-18%)**.
   Also in `web_nf_facts`: hoisted `keys`/`seen` out of the normalize loop
   (`nf.insert` only touches existing keys there).

4. `wm::scan` scratch pooling (`ps`, `rels`, `candset` cleared per
   block/slot) — marginal (~2MB): per-block `default()` containers only
   cost once they receive inserts.

Total: ~8.0GB removed of ~45GB measured churn (~18%).

## Tail (documented, not fixed)

- `wm::skey` 1.43GB — `key_of` materializes `Rc<Key>` def-DAGs per
  (edge,slot) cell; inherent to the congruence-key design. An arena or
  hash-consing `Rc` intern is possible but invasive.
- `wm::scan` residual 1.48GB — `Key` materialization inside `paramize`,
  `diff_b` oracle state (0.52GB), `edge_submap` nested sets.
- `wm::nf` residual 1.26GB — the dense `nf` VMap over the value space per
  call (it was always dense; keeping the type preserves probe speed).
- licm 1.36GB, dse 1.00GB, unroll/unroll2 1.35GB, egraph/egraph2 1.15GB,
  jt::round 0.63GB — per-pass structures, long flat tail.

## CPU deltas (std corpus bench, big-vps, loaded machine)

`clif-check bench` rep: ~28-30s -> ~27-29s (~1-3%). Step times
(base -> fixed): jumpthread 5.2 -> 3.5s, ifconv2 1.7 -> 1.5s,
loadfwd 1.2 -> 1.1s.

## Verification

- `clif-check report` output JSON identical on all 5427 corpus fns
  (`blocks_after`/`insts_after` match exactly).
- `PLIRON_SHAPE_CHECK=1` corpus clean.
- regex-syntax: 16 objects byte-identical; appbench binary (42.4MB)
  byte-identical vs a `274b5580` baseline. (A `3635c46c` baseline shows a
  4.6KB `.text` diff — that is the EMITCSE merge `0f0d4624` in `274b5580`,
  not this change.)
- `cargo test -p pliron-clif-opt --lib`: 244 pass. `harness/quick.py`
  tier 1 green except `loopvec` — preexisting/environmental (fails
  identically at `ca35648b`).
