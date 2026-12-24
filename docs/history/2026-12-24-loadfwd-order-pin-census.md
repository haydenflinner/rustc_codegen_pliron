# 2026-12-24: loadfwd's order-dependent picks pinned; root-class kills measured and dropped; census re-check

Follow-up to `2026-12-24-memmove-attribution.md`.

## 1. Picks that depended on hash-table order (committed)

Six places in `loadfwd` chose among the available locations by the
iteration order of the `FxHashMap`:

- the first-match scans `av.iter().find_map` in `narrow_src`,
  `vconst_src`, the vector lane extract, the vector lane builder's
  sub-vector lanes, and the same-size vector bitcast forward;
- the tie between equally wide pieces in the wide-vector source
  (`best` kept the first one).

That order follows the table's insert/remove history and the hashbrown
version, not the IR. A hashbrown bump, or any change to how the set is
filtered, could change the output.

These selections now take the match at the smallest location
(`min_match`, ordered by `loc_key`: root kind, entity number, offset,
type). `narrow_src` prefers the narrowest covering store first. The
other places in `loadfwd` that iterate the set only collect entries and
reinsert them, or filter them; those depend on content alone.

**How often a pick was ambiguous.** A counter at each site, on the clcg
corpus (aarch64 replay), counted calls where more than one entry
matched:

- `narrow_src`: 51 calls, of which 27 picked a different entry than the
  smallest location. These are an `i64` and an `i32` store both covering
  the byte a narrow load reads.
- The other five: never. std had no ambiguous call at all.

**Output (`clif-check codegen` hashes against the tree before):**

| corpus | functions | changed |
|---|---|---|
| std | 4,129 | 0 |
| chrono | 307 | 0 |
| smoke | 4,111 | 0 |
| clcg | 37,011 | 4 (−63 instructions, weighted 4,351 → 4,288) |

polars_core's objects change too (hash `e40676971c25c35e`). So pinning
the order is not free of output change: where two answers existed, the
old one was the table's accident. The test
`narrow_src_pick_is_independent_of_table_order` fills the table in
different orders with filler entries and checks that one answer comes
out. It fails with the first-match scan.

## 2. Root-class kills: exact, but slower (not committed)

With the picks pinned, the available set's layout no longer matters, so
the set can be stored differently. The design:

- Split `Avail` into three maps by the class of each location's root:
  `iso`, `ncc`, and exposed. The class comes from the run's own
  `iso`/`ncc`, held in a dense table indexed by entity number.
- A store to an `iso`/`ncc` root then scans only that root's part.
- A store to an exposed root scans only the exposed part: an
  `iso`/`ncc` location of another root is always kept by `kill_inner`'s
  last test, and no earlier test removes one.
- A call kill skips the `iso` part.
- The per-root lookups scan only their root's part.
- An unclassified set (built outside a classified run) keeps everything
  in the exposed part and takes the full scan.

**It is exact.** `clif-check codegen` hashes were identical on std,
clcg, chrono and smoke, and polars_core's objects were byte-identical
(same hash in all runs).

**It is slower.** polars_core, x86-64, `instructions:u`, interleaved:

| build | runs | mean |
|---|---|---|
| pinned (commit 1) | 2,068.88 / 2,068.68 / 2,069.57G | 2,069.04G |
| split | 2,074.13 / 2,076.60 / 2,074.25G | 2,074.99G (**+5.95G**) |
| split, one `retain` call site per kill | 2,073.18G (vs 2,069.15G) | +4.0G |

On clcg, single-threaded, the split was +0.5% in two pairs.

Frame-pointer census of `loadfwd`'s leaves, pinned → split:

| leaf | pinned | split |
|---|---|---|
| hashbrown `retain` | 5.79G | 2.12G |
| closure `call_mut` | 0.88G | 2.95G |
| `insert` | 1.54G | 1.83G |
| `memmove` | – | 0.74G |
| `malloc` + `free` | 1.99G | 2.23G |
| `loadfwd` + `loadfwd2`, inclusive | 101.5G | 104.5G |

What this shows:

- The bucketing does what it should: the scan work falls by 63%,
  matching the 54% of visits estimated for root-decided kills. But that
  is only 3.7G.
- The kill closure stopped inlining. Each kill now called `retain` from
  two places (split and unsplit). Making it one call site took back
  about 2G of the 6G.
- What remains is the cost of the representation itself:
  - each per-block state copy, compare and drop now handles three tables
    (`memmove`, `malloc`/`free`);
  - every `get`/`insert` reads the class first.
- With roughly ten million state copies per compile, three tables cost
  more than the scan saves.

So the eager per-block copies, not the kill scans, are what to change.
A representation that pays has to stop copying the set into every block:
a generation counter, or a lazily queried MemorySSA-like chain. That is
not a container swap. Not built.

## 3. `cparm`

Dropped from this lane: `fable-kernels` owns the `webmerge_ctx` engine,
`cparm`'s use of it included (coordinator ruling, 2026-12-24).

## 4. Census re-check (polars_core, x86-64 big-vps, 2026-12-24)

| crate | ours | stock | ratio (was) |
|---|---|---|---|
| polars_core | 2,069.04G (3 runs, commit 1) | 975.88G | **2.120x** (2.129x) |

rg was not re-measured this round.

Areas (`census.py` + `areas.py`, the split build's record; the pinned
build's loadfwd rows are 3.0G lower), against the previous census in
brackets:

| area | G | was |
|---|---|---|
| memory fwd/dse/aa | 356.1 | 354.0 |
| CFG restructuring | 353.4 | 353.7 |
| inliner | 301.3 | 304.1 |
| loops/vec | 156.5 | 156.0 |
| peephole/egraph/instcombine | 144.6 | 143.5 |
| SROA/slots | 116.4 | 117.0 |
| isel/emit/vcode | 100.3 | |
| pliron → clif (lower) | 90.9 | |
| regalloc | 81.3 | |
| pipeline infra (step cache, knobs, gates) | 50.6 | |

Largest passes outside the CFG family (pinned build):

| pass | G | share |
|---|---|---|
| ir-opt `inline` | 286.1 | 13.9% |
| ir-opt `memcpyopt` | 71.8 | 3.5% |
| ir-opt `sroa` | 58.0 | 2.8% |
| lower `FnLower` | 56.2 | 2.7% |
| clif `loadfwd` | 53.8 | 2.6% |
| clif `?` (pipeline infra) | 49.1 | 2.4% |
| clif `loadfwd2` | 47.7 | 2.3% |
| ir-opt `nocapture` | 38.0 | 1.8% |
| clif `slp` | 33.3 | 1.6% |

`memcpyopt`'s leaf mix still shows 37% `memcpy`. That is the
frame-pointer artifact from the previous note: copies made elsewhere,
charged to the nearest frame that has a frame pointer.

**Where this leaves the memory-forwarding area.** Three rounds of
constant-factor work have moved its total by about 2% (362.5G in the 2026-12-23 census). This round's two
items were one change for determinism with no speed effect, and one
exact but slower representation. The remaining excess is structural:
eager dense per-block state and analyses rebuilt for each step.

The largest non-CFG item is the inliner: 286G in one pass, 13.9% of the
backend, and about 390G over LLVM by the 2026-12-23 census. After it
come SROA with `irunroll` (58G, about 14x), lowering (56G) and the
pipeline's own infrastructure (49G).
