# 2026-12-24: loadfwd, sroa and `Uses` compile-time cuts; what did not pay

The memory-family slice of the compile-time front, minus memcpyopt and
the inliner: `loadfwd` (about 100G on polars_core at the start), then
sroa (58G) and `FnLower` (56G). Every change here leaves the objects
byte-identical. Polars_core is x86-64 Linux on big-vps, exact
instructions:u. One stat varies by about ±1.5G.

Read first: `2026-12-24-constfactor-memfwd-shape.md` and
`2026-12-24-loadfwd-order-pin-census.md`. Those notes found that
`loadfwd` is per-block dataflow, visiting each instruction about 3.9
times. They also measured a split of the state by root class: it was
slower and was dropped.

## Committed

polars_core insn:u, all with hash `e40676971c25c35e`:

| commit | change | polars_core |
|---|---|---|
| 9d49d272 | loadfwd: apply sweep skips blocks with no load/store; PRE's `ins` map built lazily; `RSE` read after the map probe; dense memos for `isolated_escapes_x` and `NrMemo`; `kill_inner` takes the cheap disjuncts first; early exit with no load | -7.7G |
| 967ba302 | loadfwd, dse, licm: take the pipeline's `Uses` when it is already built (`Analysis::uses_cached`, never builds) | -3.3G |
| 2559d2eb | sroa: one `allocas()` pass; DCEPAD only when a block is unreachable (`helpers::all_reachable`); the split's dominator tree goes to `forward_single_store_d` when the CFG did not change (`SplitDom`); fwd1/fwd2 reuse their alloca lists | -4.6G |
| 2c0f6190 | uses: the histogram pass records each operand's resolved index; the scatter pass replays it (no second `inst_values` walk or `resolve_aliases`) | -5.4G |
| ec8f49a2 | loadfwd: `isolated_escapes_x` answers an operand that `root_min` cannot peel as its own root, with no walk and no memo slot; `bounds`/`pmroots` only when `pre` will run | -7.1G |
| c959446c | loadfwd: dense per-block out state (`BlockOut`) for the fixpoints and `pre`'s end states; one reused instruction buffer in `pre`'s scan; `iso`/`ncc` as `RootSet` (a membership table beside the hash set) | -1.5G |
| 1ab86e94 | sroa: DCEPAD erases unreachable blocks in one walk (`helpers::erase_unreachable_fn`) | about -2G |
| aa705c9b | lower: `cycle_blocks` by one iterative Tarjan SCC pass (`cycle_flags`) instead of a DFS from every block | -13.5G |
| da7419f4 | domcheck: `Dom::new` keeps successor lists in one flat buffer; `loop_depths` reuses one (`succs_into`) | -4.9G |
| fe2df258 | xoridem: return before the block tables and the domtree when no block is a candidate header | -4.0G |
| aa745b43 | lower: `const_bits`' alloca-load fold asks one per-function SCC table (`all_cycle_blocks`) whether a block is on a cycle | -3.5G |
| e0ce0e1e | lower: `rpo_split` reads successors off the terminator, pads only in blocks that may hold an invoke; `FxHashSet` | about -1.6G |
| 42c3ca3c | sroa: `accesses_walk`'s visited set and use buffer from a thread-local pool | about -1.2G |
| 2bed5fb9 | callgvn: `has_call` counts only calls `dedupable` could number; `op_writes` holds only writing ops; non-calls skip the dedup memo | -12.3G |
| 7429e6ad | pliron: `compact_ir_pools` sorts owner lists by a 16-bit LSD radix sort above 4096 owners | -7.3G |
| ad3ae2cc | proots: `alias_map`, `alias_map_cfg`, `canon_map_cfg` take edge facts only (no per-param detail) | about -2.3G |
| 3842dfad | state: `nonnull_values` finds an arg's entry through a map (was a linear search per nonnull leaf: quadratic in the module's nonnull args) | -8.4G |
| 89f3460d | sroa: `forward_single_store_d` reuses one use buffer and stops an alloca's use walk at the first disqualifying use | about -2.3G |
| 79005492 | nowrite: `can_ret`/`rp` indexed by block position, the return type id read once | about -2.0G |
| f6d3c385 | lower: `const_bits` reads the op id only for its trace line | about -1.6G |
| 465e6c7d | loadfwd: `isolated_escapes_x`'s non-peelable fast path also skips the `cand` probe | about -1.0G |
| b129a1c7 | pipeline: `live_regions` keeps the running region's ancestor chain and the last `lca` pair between instructions | about -6.9G |
| f3ae21fb | webroot: `Webs::at` answers results with no block refinement (not `select`/`iadd`/`isub`) and params of blocks with no establisher without a `(value, block)` memo entry | about -1.1G |
| beca6817 | nocapture: operand kinds per type, and once per op rather than per (result, operand) pair | about -2.4G |
| 3d72e9ae | guardelim: a store meets only its own slot's keys; branch proofs only for prescan candidates | about -2.9G |
| d37d58f9 | clifpeep: `nonnegative_ivs` returns before the CFG, domtree and loop analysis when the layout has no `sadd_overflow` | about -0.6G |
| 9f20ed4a | pliron-cfg: a remembered knob lookup does not set its read bit again inside the window it last set it in (`Hot.win`) | within noise |
| feef2861 | knob reads: names compared a word at a time (`same_bytes`), slp knobs through `EnvMemo`, sroa's split reads its knobs once per call | about -1.9G |
| 5ed426b2 | slotprov: `compute_lite` without a `Uses`, falling back to `compute` where the answer needs the index | within noise |
| c0674235 | unroll, ivalign, ivrefold, esplit: build a `Uses` only when a candidate needs one; give an unused one to the analysis cache (`adopt_uses`) | about -5.0G |
| 715d6b8e | slotmerge: `slot_addrs` builds its domtree on the caller's CFG | within noise |
| be4b7e2a | uses: `Uses::build` scatters backwards from the sites the histogram pass recorded | about -1.2G |
| a597cd1e | loadfwd: `bounds_on`, the bound fixpoint only on the dependency closure of the `iadd` operands `root_min` asks about | about -2.5G |
| ae20bec3 | lower: `scan_avx2_wide` memoizes the 256-bit keys per type | about -4G |
| 51e4e5e4 | lower: `merge_plan` formats merge keys only for functions whose alignment and bytes match another's | about -4.4G |
| 425f32a6 | lower: one `address_taken` for `scan_avx2_wide` and `internal_fns` | within noise |
| 3b3a5059 | pliron: a direct-mapped cache in front of the attribute-key map | about -0.7G |
| b1664fe9 | loadfwd: `dead_slot_stores` memoizes root walks, stops when no slot is left | within noise |
| ec327332 | nocapture, nowrite: the per-op invoke probe only in blocks that may hold an invoke | about -1.7G |
| 74deabaa | guardelim: per-block op and predecessor lists in one buffer each (`Csr`) | about -1.6G |

One stat of polars_core moves by 1.5 to 3G between runs of the same
binary, so a row under about 1.5G is a direction, not a measurement.
Interleaved checks of the last rows: the build with all of them,
1772.24/1772.48/1771.60/1773.55, against the build before the last five
(51e4e5e4), 1773.66/1773.97/1775.92: about -1.6G for the five together.
Against the build before d37d58f9 (1795.92/1796.75), the fifteen are
about -23.8G (-1.3%).

1ab86e94 undoes a cost that 2559d2eb added. Its DCEPAD gate walked the
CFG (`all_reachable`), and `erase_unreachable` then walked it again:
2.23G + 1.54G against 2.58G for the old unconditional erase. The new
function marks live blocks once and erases only dead ones.

aa705c9b is the largest single cut of the round. `cycle_blocks` (the
`PLIRON_MEMFAST_SMALL=loop` mode, on by default) ran one DFS from each
block of a function of up to 4000 blocks to ask whether it reaches
itself. That is quadratic, and it was about half of `FnLower::lower`'s
23G of self time on polars_core. A block is on a cycle exactly when its
strongly connected component has another block or a self edge; the
test `cycle_flags_tests` compares the two on 4000 random graphs.

The fast reject in ec8f49a2 is exact. Take an operand that:

- is not a stop (in neither its raw nor its resolved form);
- has no `param_src` link;
- is not defined by `stack_addr`, `black_box` or `iadd`.

Both of `norm_root`'s walks stop at once for such a value and return
`(V(v), 0)`. Since `v` is not a `noalias` value, that root is not a
candidate. This is most operands: arithmetic, loads and call results.
Program-wide, `root_min` under `isolated_escapes_x` went from 11.1G to
4.3G, and the function in total from 29.4G to 27.0G.

`bounds` and `pmroots` feed only `pre`, because `PLIRON_MINROOT_FWD` is
off. They were computed even when `pre` did not run: in a scopedfwd
probe, or with `PLIRON_SCOPEDFWD_PRE=0`. `bounds` went from 6.75G to
4.87G.

## sroa now

`sroa::run` on polars_core after c959446c: 47.1G. `split` is 25.1G of it:
`accesses` 7.78G, `SplitDom::ensure` 5.12G (`Dom::new` 2.13G,
`loop_depths` 2.56G), slices 1.76G, validate 1.33G. Then `irunroll`
7.26G, `forward_single_store_d` 6.0G, `allocas` 1.58G.

`Dom::new` is 17.4G program-wide: sroa, callgvn, xoridem, irunroll,
guardelim, and memcpyopt through `op_dominates`. Its largest child is
`domcheck::succs` (8.1G with `loop_depths` and the others), and about 3G
of that is one allocation per call.

## Measured and dropped

- **Chain-memoized root walk** (`RootWalk`): composes `root_min` results
  along `iadd` chains. +4..7G locally.
- **Cached memory-instruction list per block** (`MemInsts`): `transfer`
  walks only loads, stores, calls and writers. Flat: 1897.2/1895.8G
  against 1896.4/1894.4G. The annotated profile agrees. The instruction
  walk (layout `next` links, `opcode()`, the opcode property tables) is
  about a quarter of `transfer`'s 6.5G of self time. The fixpoint walks a
  block about twice, and building the list is one more walk.
- **Sorted-`Vec` location map** (`LocMap`, ordered by `loc_key`):
  - On clcg, the per-block maps hold about nine entries. They are mostly
    cloned (38M entries over 4.37M transfers), compared on revisits
    (about 36M probes) and intersected. The load/store probes are about
    11M. A sorted `Vec` makes clone a copy, and equality and meet a merge.
  - polars_core was flat: 1895.5/1895.5G. `pre` went from 24.3G to 23.4G,
    but `transfer` went from 20.6G to 22.6G: binary search and
    `Vec::insert` cost what the merges saved.
  - Iteration order did not matter for the output. Every order-sensitive
    pick already goes through `min_match`. The codegen of std and clcg
    was identical.
- **Root-coincidence filter**: skip `loadfwd` when no root is shared by
  two accesses. Instrumented on clcg, runs with no shared root are only
  1.3% of `loadfwd` time. No-fire runs are 47.5% of it, but they do
  share roots.
- **Keeping value caches across no-op steps**: `Analysis::bump` runs after
  every mutating step, changed or not. A counter on each `uses` and
  `lf_inputs` miss checked whether every bump since the last fill was a
  no-op (`k == 0` and no size change). On clcg, weighted by instruction
  count:
  - 11.8M of 115.6M `Uses` instructions followed only no-op steps
    (about 10%);
  - the facts misses were nearly all real.

  So there is not enough to recover to justify a step-level "unchanged"
  contract.

## Where loadfwd's time goes now

`run_deref` on polars_core, inclusive (f1 = fresh main 2c0f6190; rs = after
ec8f49a2 plus the dense block-state and root-set tables below):

| part | f1 | rs |
|---|---|---|
| `pre` (PRE: key-set fixpoint, scan, `edge_pre`) | 24.3G | 21.6G |
| `transfer` (main fixpoint + apply) | 20.6G | 19.8G |
| `isolated_escapes_x` | 12.5G | 11.6G |
| `proots::bounds` | 6.75G | 4.87G |
| `Uses::new` (slotprov's, cache miss) | 3.6G | 3.7G |
| `canon_nonneg_iv_compares` | 2.4G | 2.25G |
| `slotprov::compute` | 1.6G | 1.7G |
| total | 81.8G | 74.1G |

Counts on clcg, per `transfer` call:

- about 6.8 instructions walked;
- an input map of about 8.7 entries cloned;
- half of all transfers are blocks with no memory effect, and those
  carry 61% of the entries cloned.

Kills scan 13.5 entries on average, and call kills 4.7: the
call-kill retain is not quadratic in practice.

## PRE is not a big dataflow

`pre` was 22.0G of `run_deref` on the rpo base (e0ce0e1e): `transfer`
8.4G inside it, its own fixpoint and scan 2.7G, the `Loc` map operations
about 3.7G, `edge_pre` 1.2G. Counts on std and clcg (instrumented build,
removed):

| | std | clcg |
|---|---|---|
| functions reaching `pre` | 6,632 | 50,222 |
| blocks | 176,948 | 1,084,393 |
| keys per block at the fixpoint | 9.1 | 6.6 |
| set changes per block (worklist revisits) | 1.14 | 1.22 |
| keys some load reads | 79% | 78% |
| largest set | 201 | 328 |
| sets at `MAX_ENTRIES` (512) | 0 | 0 |
| blocks in functions where `pre` changed something | 62% | 54% |

So each block is transferred about 2.2 times with about eight keys. A
sparse or generation-stamped state has little to save over that: the
maps are already small, and the worklist already visits a block only
when an input changed. Keeping only keys some load reads would cut about
a fifth of the entries, but it is exact only when no set reaches
`MAX_ENTRIES` (a cap the fuzz has hit: seed 27992) and no block reaches
`MAX_ITERS` changes, because both caps count all keys. Skipping `pre`
where it changes nothing would need a precheck cheaper than the
fixpoint, and its candidates are in more than half the blocks.


## Later on 2026-12-24 / 25: leads checked on the opid base

Profile `rec-polars_core-opid` (after f6d3c385), self time:

- **`isolated_escapes_x`, 28.1G inclusive** (loadfwd 12G, `dse_inputs`
  7G, licm, memspec, slp, indvars). `check_val` 19.0G (5.1G self), `rt`
  13.3G (5.8G self), the outer instruction walk 6.0G self. It is
  per-operand work over dense memos. A uses-driven form is exact: visit,
  in layout order, only the instructions using a value in the forward
  closure of the candidates (over `ps`, `black_box` and `iadd` edges,
  seeded with every `noalias` value and `stack_addr` result), and judge
  each one as now. But it needs a `Uses`, and building one costs about
  what the walk costs; most calls have none cached. Not done.
- **nocapture `run_with`, 9.5G self**: mapped by instruction address
  onto the disassembly (the remote dylib has no line tables; base from
  `nm -S` of the symbol itself, `ipann.py`). The hottest spot (0.8G) is
  a cache-missing open-addressing probe into a State per-op table with
  40-byte rows. This note first called it the `CallInfo` table and
  random access the pass needs. Read again on the ge profile, it is
  `st.invokes.get(op)` for every op of every block, and only a call can
  be an invoke: ec327332 asks it only in blocks `Invokes::may_be_in`
  allows (nowrite had the same probe, 0.64G).
- **`Webs::new`, 5.4G**: the param fixpoint re-evaluates every edge
  argument per round and clears the memo per round. A worklist would
  reach the same least fixpoint, but `poisoned` (set on `MAX_ROUNDS`,
  `MAX_DEPTH` and `MAX_SLOTS` during the rounds) depends on the round
  structure, so only gains inside it are exact. Not done.
- **`proots::bounds`, 5.1G (loadfwd only)**: `root_min` reads `bnd` only
  for an `iadd` operand. `bounds_on` (pending measurement) computes the
  bound fixpoint only on the dependency closure of those operands and
  their `ps` chains. `bounds` is the greatest solution of
  `b(v) = min(seed(v), eval(v))` with a monotone `eval`, so the solution
  is unique and its restriction to a dependency-closed set is the
  restricted system's solution. A cross-check of every root against the
  full map on std and clcg found no difference.
- **`Uses::build`** (24G program-wide; pending measurement): the scatter
  now runs backwards from a per-instruction site list recorded in the
  histogram pass, decrementing each bucket cursor to its start. There is
  no second layout walk and no shift of bucket ends into starts.
- **`get_op::<CallOp>`, 9.5G**, 8.5G of it from `inline::direct_callee`
  (inliner territory, not taken). **CFG builds**, 14.5G through the
  analysis memo, plus 6.8G of memo key compares (`edges_are`). Both are
  spread over many passes.

## Close-out (2026-12-25)

What is left of the memory family on the `ge` profile, and why it stays:

- **loadfwd, about 100G program-wide** (`run_deref` 73G, `scopedfwd` 17G,
  `dead_slot_stores`, `loadfwd2`). `transfer` 28G, `pre` 22G (8.6G of it
  its own `transfer` fixpoint), `isolated_escapes_x` 26G, `root_min` 16G.
  What remains is the dataflow itself: hash-map location sets cloned,
  met and probed, and memoized root walks (`NrMemo` misses). The
  sorted-`Vec` sets and the root-class split were measured and lost
  (above, and `2026-12-24-loadfwd-order-pin-census.md`). The leads not
  taken: a shared `NrMemo` between the forwarding fixpoint and `pre` is
  not exact (the function changes in between); `isolated_escapes_x`'s
  uses-driven form needs a `Uses` most calls do not have.
- **sroa, 42G** (`split` 24G: `accesses` 7.4G, `SplitDom::ensure` 3.9G,
  `slices`, `validate`). Spread over many small helpers; `gep_offset`
  (12.9G over about twenty passes) is attribute and type-table reads,
  cheaper now through 3b3a5059.
- **FnLower::lower, 50G**: Cranelift's SSA construction for promoted
  slots (`seal_all_blocks` 4.0G, `use_var_nonlocal` 1.3G self: the
  single-predecessor walk, already written back along the chain;
  `cranelift-frontend` is not vendored), `const_bits` 4.0G, the
  instruction builders, and value-map probes in `get` (2.1G). The
  cold-block sweep was the one structural cost (87a42bdd, another lane).
- **nocapture 36G, guardelim 16G, nowrite 8G, slotprom 15G, slotmerge
  13G, dse 29G**: after this round, op-list traversal and per-value maps.
  `slot_loads` under nocapture (9.1G) is first-time `accesses` walks,
  memoized for the pass.
- Outside the slice and left to their owners: `domcheck::op_dominates`
  (5.2G, all memcpyopt), `address_taken_ex` (12.8G self, mostly
  `inline::free_dead`), the many passes' small `FxHashSet<Block>` growth
  (about 14G of rehash, spread over twenty passes).
