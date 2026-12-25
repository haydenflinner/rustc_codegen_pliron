# 2026-12-24: regalloc2 compile-time attribution (polars_core)

Question (from the pass census, `2026-12-23-pass-census.md`): regalloc2
costs 82.4G on polars_core against LLVM's register allocation at 54.9G
(1.5x, +27G). Is the excess in the allocator's core (liveness,
bundles, spill logic), in our glue (operand conversion, applying the
result), or in how liveness is represented?

Answer: **none of those. The excess is our own quality additions to
the allocator.** Stock ion's core costs about 30-33G, less than LLVM's
greedy allocator. The three passes we added, region splitting, Potts
relabelling and postopt, cost about 45G together. Glue is 1.5G.

## Method

A perf fp-callchain profile of a polars_core compile on big-vps
(1896.0G user instructions). The backend was HEAD 6bf135e8 plus the
MOVEKIND/FROZENLA patch, built with line tables, and run under the
default knobs plus those two. Inclusive cost per frame comes from
`perf script --no-inline` plus regexes over the callchains. Self cost
per source line comes from batch `addr2line` on the sampled IPs
(`perf report --sort srcline` is too slow on a line-table build).

## Table (inclusive, G instructions; `^regalloc2::` total 80.3G)

| frame | G | ours? | inside it |
|---|---|---|---|
| `try_region_split` | 22.4 | `PLIRON_RA2_REGION` | Dinic `max_flow_bounded` 8.7 (BFS 5.1); `BTreeMap::range` 6.1, one preg-map probe per block piece per candidate preg; self 4.3; `Flow::add` 1.4; `apply_region_split` 1.2 |
| `potts_relabel` | 14.2 | `PLIRON_RA2_POTTS` | `potts_build` 5.9 (`rehome_lr_at` per site 0.8, `blockparam_outs` `partition_point` 0.8); α-expansion 4.0; self 3.0 (the free test, `btree.contains_key` per node per candidate, 0.65); CSR blocks 0.5 |
| `init` | 13.3 | core | self 7.0: `build_liveranges` 3.3, `compute_liveness` 1.8, `merge_vreg_bundles` 1.2; btree insert 1.7; `inst_operands` 0.7 |
| `postopt::run` | 8.5 | `PLIRON_RA2_POSTOPT` | `run_inner` self 4.2, dead-store pass 2.2 |
| `run` self | 6.6 | core | `apply_allocations_and_insert_moves` 3.2, `process_bundles` 1.5, `allocate_spillslots` 1.3 |
| `try_to_allocate_bundle_to_reg` | 5.5 | core | |
| smaller additions | 1.7 | ours | `move_hint` 0.6, `slot_pair_layout` 0.5, spillhoist 0.4, `try_fixed_detach` 0.3 |
| `split_and_requeue` | 0.4 | core | |
| `inst_operands` (glue) | 1.5 | glue | |

For scale: `machinst::compile::compile` is 95.6G inclusive, of which
`VCode::emit` is 37.9G and `Lower::lower` 11.2G.

## Reading

- **Core: 30-33G**, about 0.6x LLVM's 54.9G. Liveness
  (`compute_liveness` 1.8G, `build_liveranges` 3.3G) is small. The
  representation question (LLVM's per-block bitvectors against ion's
  per-instruction ranges) does not apply: ion's liveness is already
  cheap here.
- **Glue: 1.5G** (`inst_operands`). Applying the result goes through
  `apply_allocations_and_insert_moves` (3.2G), which is core ion.
- **Additions: about 45G**: region split 22.4G, Potts 14.2G, postopt
  8.5G, others 1.7G. Each was flipped on for measured runtime wins
  (PLIRON_PATCH.md: region split compression -3.14% / pulldown -1.04%,
  Potts and its pieces about -0.1..-0.45% per program, postopt the
  spill-traffic cleanup). Their cost is
  algorithmic: min-cuts per bundle per candidate register, and
  α-expansion min-cuts per value. They are already engineered (Dinic
  with an op budget and an exact bound, early prunes:
  `2026-12-21` compile-cost cuts in PLIRON_PATCH.md).

So the census's +27G is a price we chose to pay for allocation quality.
It is not inefficiency in regalloc2 or our glue. A rewrite of the core
would chase about 0G. Compile time can come back only by making the
additions cheaper (or more selective) without changing their output,
or by trading output for time. That is a runtime decision, not
engineering cleanup.

## Exact cuts taken (output-identical)

- `PLIRON_RA2_REGION_WALK`: the candidate scan's per-piece preg-map
  probe becomes one forward-walked range iterator per preg (pieces come
  in block order; it seeks again after 8 steps).
- `PLIRON_RA2_POTTS_OIDX`: `blockparam_outs` start per vreg from a
  one-sweep index instead of a `partition_point` per value per build.

polars_core insn:u, two runs each: off 1831.53G / 1831.35G, on
1826.11G / 1826.21G. That is -5.3G (-0.29%), with objects byte-identical
(hash `e40676971c25c35e`). syn 153.37G -> 152.81G (-0.36%).
regex-syntax, regex-automata and syn objects are byte-identical.

## What is left in the additions (not taken)

- Potts `potts_build` reruns from scratch each expansion pass (5.9G).
  Caching the first pass's nodes needs dependency tracking on what
  each relabel changes.
- Potts' free test (`btree.contains_key` per node per candidate,
  0.65G self) could use the same walked-iterator trick, but the probes
  are not in key order per preg.
- Region split's Dinic (8.7G) is the min-cut itself. A cheaper bound
  that rejects more candidates before building the graph would be exact
  only if it is a true lower bound.
- `postopt::run_inner` self 4.2G: dataflow over the edit-named pregs
  (already narrowed on 2026-12-23).

## Inliner close-out: clone's op allocation (12.9G)

There is no malloc under the clone. `clone_op_shell_buf` costs 4.8G
inclusive, 3.6G self. 1.7G of that is `Operation::new_kid`
(`cloning.rs:285`: a slotmap arena slot plus `Operation` field
initialization). The rest is `map_value` hashing 0.44G, `set_loc`
0.34G and successors 0.27G. `fill_operation_buf` costs 3.6G: operand
`Vec` extend 1.4G and use-list insertion (`add_use`/`get_defnode`)
1.05G. The cost is initializing IR entities in an arena that already
pools them. A batch allocator would save only the slot bookkeeping, and
it would touch pliron's IR ownership. Skipped, as the dispatch allowed.
