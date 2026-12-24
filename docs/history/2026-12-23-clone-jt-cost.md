# 2026-12-23: inliner cloning, jumpthread, SROA and friends: compile cost, round 2

This follows `2026-12-23-inliner-cost.md`. There, body cloning was left as
the inliner's largest cost (117G inclusive under `inline::run` on
polars_core). The order of work here was:
1. cloning;
2. jumpthread's repeated rounds;
3. SROA and the IR helpers under it.

**Measurement.** The same setup as the first round:
- the polars_core compile (polars 0.55.2), Linux x86-64 on big-vps;
- a frame-pointer release backend;
- exact `instructions:u` under `perf stat`, with a fresh `PLIRON_CACHE_DIR` per run;
- each run unpacks the rlib and hashes its 16 objects.

Every row is meant to leave the output alone, and every row's object hash
is the base's.

| build | insn:u | delta | object hash |
|---|---|---|---|
| main `b2cf8508` | 2170.17G | | `535213ace20d5c4f` |
| c1: `IrMapping` ord hashing + reserve, `new_kid`, no region `Vec`, empty `drop_operand_uses` skipped, batched `append_chain` | 2153.96G | -16.21G | same |
| c2: + op map elided (clones found by position), fused `get_defnode` | 2138.97G | -14.99G | same |
| c3: + jumpthread `NonNull::new_ext` deps/eviction, lazy `Users`, `has_testc` | 2128.99G | -9.98G | same |
| c4: + irunroll landing set kept across functions | 2121.33G | -7.66G | same |
| c5: + `gep_offset` without allocation, attribute key ids by static address | 2115.24G | -6.09G | same |
| c6: + `domcheck::succs` push / no-invoke skip, `Dom::new` flat predecessors | 2111.04G | -4.20G | same |

Total: -59.13G (-2.72%) with output unchanged. Together with the first
round, main `1b7a51ea` 2258.89G -> 2111.04G (-6.55%).

## 1. Inliner cloning

**Are clones thrown away?** No. The task asked whether bodies are cloned
before the decision is final, so that clone-on-write or lazy cloning could
skip the clones a later decision discards. `inline_call_impl` clones only
for a site already accepted. No clone is speculative, so there are no
discarded clones to save.

**Dead blocks.** The nearest thing to waste is blocks of a clone that the
site's constant arguments make unreachable, which cleanup deletes right
after. A temporary counter (`PLIRON_INLINE_PRUNESTAT`, not committed)
measured this on polars_core:
- 31,513,164 ops cloned;
- 27,694,282 of them in blocks reachable under the site's constants;
- so 12.1% are prunable.

Pruning them at clone time would change inline decisions downstream (sizes
and op ordinals) and therefore the output. It would be a measured,
default-off transform, and it was not pursued.

So the win had to come from making cloning itself cheaper.

**Attribution under `clone_blocks_into`, base, 77.8G** (about 2.4k
instructions per cloned op):

| part | cost |
|---|---|
| `clone_op_shell_buf` | 31G |
| ... `Operation::new` | 10.8G (kind interning 2G) |
| ... op map insert | 4G |
| ... value map insert | 3.7G |
| `fill_operation_buf` | 22G |
| ... `rewrite_operands` | 12G (`get_defnode_mut` 4.3G, `add_use` 3G, empty `drop_operand_uses` 1.8G) |
| `append_operation` -> `insert_after` | 9.4G |
| `create_block` | 3.9G |
| block map rehash | 2.4G |

`IrMapping`'s dense tables mostly fall back to hash mode: value uids and op
ordinals span too wide a range.

**The changes** (vendored pliron, listed in `vendor/pliron/PLIRON_PATCH.md`):
- The hash tables hash only the ordinal (`ByOrd`), and the hash fallback
  reserves for the expected count.
- A clone takes its source's interned kind id (`Operation::new_kid`,
  `kind_id_in`), so it does not intern the kind again.
- A region-less op gets no region `Vec`.
- An op with no operands skips `drop_operand_uses`.
- `append_chain` links a block's cloned ops in one pass, instead of one
  `insert_after` each.
- `get_defnode_ref`/`_mut` take one deref and one pool borrow.
- The inliner no longer records top-level ops in the op map
  (`IrMapping::skip_top_ops`). `clone_blocks_into_pairs` returns the
  `(source, clone)` pairs in body order. `callee_tags` records each tagged
  op's body position (`call_pos`, `ops_pos`), so its clone is
  `pairs[pos]`. A source mismatch falls back to a search of the pairs. A
  partial clone (`part`) still uses the op map.

The result: `clone_blocks_into` 77.8G -> 61.1G after c1, and the op map
inserts are gone after c2.

**What is left** (rc1):
- `fill_operation_buf` 19.9G, of which `rewrite_operands` 10.8G;
- op/value hash maps about 7.7G;
- `create_block` 3.6G.

The remaining cost is mostly use-list maintenance (one use per operand),
which every op needs.

## 2. jumpthread dirty regions

The first round's probe showed big functions running all 8 rounds of the
fixpoint, one edit per round, each round a full rescan
(`PLIRON_JT_ROUNDS`/`_TAIL`). Attribution of polars' rc1 profile:
- `run_rnn_cd` 98.1G in all;
- round reuse 25.5G (`NonNull::new_ext` 8.4G, `Users::build` 5.3G);
- `ifconv::run` 13-14.6G;
- `fnn_keep` 11.8G;
- `Cd::get` 8.7G;
- `trivp` 8.5G;
- `domcond` 7-10G;
- `deadp` 6-8G.

On the clcg corpus, round 1 takes about 1.5 s and rounds 2 and later about
2.3 s.

**Why dirty regions are not output-neutral here.** The loop's caches are
already stale-tolerant:
- kept `nn_params` under-approximate, and evictions do not propagate;
- `TrivpInc` keeps stale `Many`/`One` entries and is cleared only on ifconv.

So today's output depends on *when* each cache is invalidated. Any
dirty-region scheme changes that schedule and with it the output. That
makes it a measured transform, not a byte-identical one. An exact
incremental `NonNull` would also have to invalidate CFG-dependent proof
inputs (deref chains, sites, `derived`).

**What landed instead**, exact:
- `NonNull::new_ext`: the dependency scratch is a `Vec`, and the evicted
  parameter's dependents list is taken instead of cloned. Its greatest
  fixpoint is unique, so eviction order does not change the result.
- `is_deps` is generic over a `DepSink` (`NoDeps` for plain queries).
- `round_reuse` checks "does `use_b` use a value of `def_b`" by scanning
  `use_b` (`UsersLazy`, memoized). It builds the full `Users` only once
  the scans exceed the instruction count.
- `fnn_keep` and `fold_nulls_late_cd` ask `has_testc` (early-exit `icmp`
  scan) instead of the whole `shape_of`.

Checks:
- `clif-check codegen` on clcg (37,011 functions) and std (4,129) gives
  the same machine-code hash for every function (the new `code` field of
  the codegen JSON). Totals are equal (clcg 2,012,149 instructions,
  weighted 99,291,618).
- clcg jumpthread bench 4.1 s -> 4.0 s.

The dirty-region transform stays open as a measured, default-off item. Its
first metric should be per-function code hash churn on clcg.

## 3. irunroll, SROA, shared helpers

- **irunroll**: `detect_one_loop` and `plan_lcssa_repair` built a set of
  every landing block in the CGU (`st.invokes`) on every scan: 8.46G of
  `HashSet` inserts. `run` now keeps the set across functions, and
  `run_fn_with` drops it once it rewrites anything (c4, -7.66G).
- **`sroa::gep_offset`**, 19.8G inclusive across about 20 callers
  (memcpyopt, inline, inline_cost, constload, guardelim, nocapture, ...).
  Its costs were:
  - `GetElementPtrOp::indices` allocated a `Vec` (6.6G);
  - `classify` collected a struct's field list;
  - `struct_offsets` built every field offset.

  It now reads the index attribute in place, and `types::gep_step` walks
  only to field `c`.
- **Attribute key ids**: `Operation::attr_get_id` (7.8G) hashed the key
  string on every derived `get_attr_*` call. `Context::attr_key_id` now
  looks static keys up by their text's address (`Identifier::static_key`)
  first. The 7.8G was spread over `src_elem_type`, `indices`, the operand
  segment sizes, `callee` and `predicate`.
- **`domcheck::succs`** (20G inclusive):
  - `extend(Option)` called `reserve` once per op;
  - the per-op `st.invokes` probe now runs only when the CGU has invokes;
  - `Dom::new` keeps predecessors in one flat array instead of a `Vec`
    per block.
- SROA's own `accesses` walk (8G) is spread thin: GEP offsets, use lists,
  visited-set inserts. Nothing stood out beyond `gep_offset`.

**Open: `st.invokes` probes.** At c6, `ColMap<Ptr<Operation>, (landing,
bool)>::get` is the top self symbol (25.3G). Its callers:
- `domcheck::succs` 7.0G;
- `inline::bsuccs` 6.8G, under `loop_blocks` and `doomed_blocks`;
- `memcpyopt::reached_after` 5.0G;
- `callee_info` 3.5G.

Each is one probe per op of a block. The map is already dense in the
backend (`src/context.rs`), so a probe costs one cache miss on a 4-byte
index per op. Ruled out so far:
- **Filtering by op kind first** (invokes are calls) would rely on an
  invariant nothing enforces: 16 insert sites, some of which copy keys.
- **A bit filter** would save little over the link-table miss that the
  block walk already pays.

A per-block "has an invoke" summary, kept with the block's op list, is the
real fix.

## Files

- **Vendored pliron**: `src/irbuild/{cloning,inserter,rewriter}.rs`,
  `src/{operation,linked_list,value,context,identifier}.rs`,
  `PLIRON_PATCH.md`.
- **pliron-ir-opt**: `inline.rs` (positions), `irunroll.rs`, `sroa.rs`,
  `types.rs` (`gep_step`), `domcheck.rs`.
- **pliron-clif-opt**: `jumpthread.rs`, `pipeline.rs` (`has_testc`).
- **pliron-clif-check**: `main.rs`. `codegen` rows carry `code`, an
  FNV-1a hash of each function's machine code, for checking that a change
  is output-neutral.

Tests:
- `harness/gate.py` passed (183 jobs);
- `cargo test -p pliron-ir-opt` and `-p pliron-clif-opt` pass.
