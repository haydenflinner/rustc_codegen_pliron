# 2026-12-24: constant-factor batch, and what memory forwarding costs

This note follows `2026-12-23-invoke-tags-jtdirty-census.md`. It covers
two things:

- The output-neutral constant-factor batch (commit `f1b9ae86`).
- A test of one hypothesis before building anything: that the memory
  forwarding family is slow because it scans per op where LLVM runs
  per-block dataflow.

All counts are exact `instructions:u` on big-vps (x86-64 Linux). The
recorded builds are of the `polars_core` and `rg` crates, as in the
earlier census.

## 1. The batch (`f1b9ae86`)

| item | change | result |
|---|---|---|
| knob reads (18.5G) | `PassConfig` lookups go through a per-thread direct-mapped table keyed by the name's address and length. A hit costs no string hash, and a read inside a window records its id once. Per-instruction reads in `loadfwd::transfer`, `vrp::collect`, `clifpeep::un_not_chain`, `sroa::mk_const` and `constload` became `EnvMemo`s. | included below |
| tailmerge string keys | `tailmerge::run` builds a block's text key only when another candidate block has the same opcode shape (an FxHash of the cold flag and the opcode list). The canon map is used only through `get`/`insert` in block order, so a coarser pre-filter is exact. `rangefold` tests the shape before it compares keys. `tailmergep` iterates a `String`-keyed map, so changing its keys would change the order. It got only allocation trims (`write!` in place of `format!`). | included below |
| memcpyopt `may_write_nonlocal` | The op-name tests are cached per op kind (`TypeId`), in place of a `to_string()` per op. | included below |
| nocapture `alloc_shim` | Uses a suffix test in place of `format!`. | included below |

Totals:

- polars_core: 2103.76G → 2077.89G (−25.9G, −1.23%).
- rg: 210.38G → 208.13G (−2.24G).
- The output hashes are the same (polars `f30717160118fc23`, rg
  `5428b511e5b117a1`).
- `clif-check codegen` code hashes: 0 of 4,129 std rows differ, and 0 of
  37,011 clcg rows differ.
- Gate: 185/185.

### Items not fixed, and why

- **`inline::callee_tags` (16.4G).** It already caches per callee body.
  Its cost is about 17 side-table probes (`ColMap` open addressing) per op
  and per value. These probes miss the cache, and `perf annotate` spreads
  the cost over all of them, with no single hot spot. An exact fix needs
  one merged tag word per op. That is a data-structure redesign, not a
  swap.
- **`loadfwd` `HashMap::retain` (15.5G).** Section 3 measures it. An
  exact skip needs an index of the available set by root. A plain "skip
  this retain" is not exact, because retain and clear change hashbrown's
  layout and so its iteration order.
- **`ifconv2` `cparm`/`webmerge_ctx` (45.5G of `webmerge_ctx`'s 81G
  inclusive).** Measured on clcg:
  - 13,351 calls take 2.92 s.
  - Each round rebuilds `facts_cfg`, `web_nf_facts` and
    `canon_map_facts` for the whole function. The dirty set limits only
    the inner loop.
  - Each productive round also runs `apply_param_drops`, which does a
    whole-function `resolve_all_aliases` and rewrites every use.
  - Rounds: 3,816 calls take 1 round, 7,158 take 2, 1,500 take 3, and 977
    take 4 to 8.
  - The final empty round of a multi-round call costs 0.22 s. Later
    rounds that drop 1–8 params cost 0.34 s.
  - The 100 largest functions take 50% of the time, and the largest
    1,000 take 82%.

  An exact fix would maintain the facts incrementally across rounds.
  Skipping `resolve_all_aliases` is not exact: the parser's `make_value`
  path does not mark `alias_dirty`. That work is left open.

## 2. Census refresh

The census was re-recorded with the batch backend (`TOPN=1000 census.py`,
`areas.py`). Stock rustc was re-measured on the same host on the same day:

| crate | ours | stock | ratio (was) |
|---|---|---|---|
| polars_core | 2077.89G | 976.03G | **2.129x** (2.14x) |
| rg | 208.13G | 73.81G | **2.820x** (2.83x) |

Areas on polars_core, with the previous census in brackets:

- memory fwd/dse/aa: 354.0G [362.5]
- CFG restructuring: 353.7G [357.1]
- inliner: 304.1G [303.9]
- loops/vec: 156.0G
- peephole: 143.5G
- SROA/slots: 117.0G

On rg the top areas are CFG at 41.3G and memory at 33.9G.

Against LLVM's leaf-classified memory area (111.2G, a lower bound) the
memory area is now **3.18x**. Its largest rows on polars_core:

| pass | G |
|---|---|
| ir-opt `memcpyopt` | 73.0 |
| clif `loadfwd` | 53.1 |
| clif `loadfwd2` | 48.2 |
| ir-opt `nocapture` | 38.5 |
| ir-opt `guardelim` | 19.7 |
| ir-opt `callgvn` | 17.9 |
| clif `dse`/`dse2`/`dse3` | 30.3 |
| ir-opt `state` | 12.1 |
| clif `lcse` | 10.8 |
| ir-opt `nowrite` | 10.1 |

`loadfwd` and `memcpyopt` together are 174G, half of the area.

## 3. Hypothesis test: per-op scans, or per-block dataflow?

### Method

Temporary counters were added and are not committed. The patch is in this
session's scratchpad.

- **`loadfwd`:** counters for each phase.
  - Phases: forwarding fixpoint, apply sweep, PRE fixpoint, PRE's
    per-location `carry`/`preserves` re-walks, and the PRE apply.
  - Counts: block transfers and the instructions they visit; every
    `retain` on the available set (entries visited, entries removed,
    calls that removed nothing, and set size); per-block set clones,
    compares and meets.
  - `kill_inner` entries kept are split into two kinds: those a test of
    the store's root alone keeps (another root that is `iso`/`ncc`, or a
    slot against a slot store), and those kept for offset reasons.
  - Run: `clif-check bench` over a corpus recorded from the same
    polars_core build (28,262 functions).
- **`memcpyopt`:** a step counter in every bounded walk.
  - Walks: `reached_after`, `dst_reader_scan`, `base_walk`, `tmp_flow`,
    the window scans in `try_forward_sret`, and the marker scans.
  - Also counted for each function: its op count N and its candidate
    count C. The total of C·N tells whether the walks grow as
    candidates × function size.
  - Run: a real compile of polars_core with a backend that has the
    counters. Its output hash is the same as the unpatched build's.

### loadfwd: dataflow already, with large constant factors

`loadfwd` is a per-block, must-available, worklist dataflow. It has a
transfer function per block, meets by intersection at joins, and an
eagerly maintained available set (`FxHashMap<(Root, i64, Type), Value>`).
It does not scan per op. The counters show where the cost comes from.

Corpus totals for the polars corpus, summed over the 63,308 `run_deref`
calls (`loadfwd` and `loadfwd2`):

| phase | transfers | insts visited | retain visits | removed | no-op retains | set clone | set compare | meet |
|---|---|---|---|---|---|---|---|---|
| forwarding fixpoint | 4.04M | 21.51M | 45.55M | 3.51M | 75% | 32.52M | 31.79M | 7.97M |
| apply sweep | 2.09M | 13.82M | 27.42M | 2.51M | 74% | 13.24M | — | 3.97M |
| PRE fixpoint | 2.34M | 15.81M | 30.48M | 2.92M | 72% | 15.97M | 16.35M | 4.23M |
| PRE `carry`/`preserves` | 0.18M | 2.18M | 3.06M | 0.20M | 81% | — | — | — |
| PRE apply | — | — | 0.58M | 0 | 100% | 13.32M | — | 3.34M |

What the table shows:

- **Each instruction is visited 3.9 times per run** (53.3M visits for
  13.8M instructions). The forwarding fixpoint transfers each block 1.94
  times. The apply sweep transfers every block once more. PRE solves an
  almost identical dataflow over location sets before that (1.1
  transfers per block), and then re-walks blocks per location.
- **Kills filter the whole set at each clobber.**
  - Over all phases there are 107M entry visits for 9.1M removals (8.5%).
  - 74% of the retain calls remove nothing.
  - 54.5% of the visits (58.4M) keep an entry for a reason the store's
    root alone decides. A set split by root would never touch those
    entries.
- **The state is copied and compared per block.** Clones, compares and
  meets touch 143M entries, more than the retain visits. Altogether
  that is about 250M entry touches, or **18 per IR instruction per run**.
- **Only 29% of the instructions visited are memory ops** (1.64M loads,
  1.63M stores and 0.72M calls among 13.8M in the apply sweep). The
  other 71% are visited only to be skipped.
- **The pass forwards 2.0% of the loads it sees** (32.5k of 1.64M).
- **Setup costs a third of the pass.** In the profile,
  `isolated_escapes_x` (14.2G), `root_min` (10.2G), `proots::bounds`
  (6.6G), `canon_nonneg_iv_compares` (2.3G) and `slotprov` (1.5G) come to
  about 33G of `loadfwd`'s 90G (inclusive, polars_core). These are
  whole-function facts that each of the two steps recomputes.

Overall, `loadfwd` + `loadfwd2` cost about **7.3k instructions per IR
instruction per run** (101.3G for the 13.8M instructions in the corpus's
runs).

LLVM's equivalents are built differently. EarlyCSE makes one
dominator-tree walk with scoped tables and kills with a generation
counter: an unknown store bumps the generation, and nothing is filtered.
GVN and MemCpyOpt query MemorySSA lazily per load or per copy. MemorySSA
links memory ops directly, so a query skips non-memory ops, and the
analysis is kept between passes.

### memcpyopt: per-candidate walks that stay short

`memcpyopt` is the per-op shape: every copy candidate starts its own
bounded walks. The counters show that the walks do not grow as
candidates × size in practice:

| phase | functions | ops N | candidates C | walk steps | steps / op | steps / candidate | steps / ΣC·N |
|---|---|---|---|---|---|---|---|
| `run` (`try_forward_sret`) | 28,316 | 12.47M | 367k | 41.3M | 3.3 | 112 | 8.4% |
| `run_srcfwd` | 56,578 | 21.10M | 185k | 69.7M | 3.3 | 376 | 30% |

- The largest functions (2^15 ops) take 1,770 steps per copy.
  Functions of 2k–4k ops take 536 steps per temporary in `srcfwd`.
- By kind, `reached_after` takes 67.7M steps and `dst_reader_scan`
  30.8M; the others are small.
- `memcpyopt` costs 73.0G for 111M counted steps, which is **660
  instructions per step**. The walks are not the cost. `reached_after`
  costs 100 instructions per step (6.78G self). The rest is per-candidate
  set-up:
  - `tmp_flow`
  - `op_dominates` (5.2G)
  - `alloca_base_d` (5.2G)
  - `gep_offset` (5.0G)
  - `inc_of` (4.7G)
  - hash-set inserts (4.5G)
- **There is also 26.4G of `memmove`/`memcpy`** in frames under
  `memcpyopt`.
  - Frame-pointer unwinding gives its callers as `reached_after` (6.1G),
    `dst_reader_scan` (4.8G), `base_walk` (3.0G) and
    `memset_fwd_fn_inner` (2.9G). Glibc's `memmove` has no frame, so the
    frame shown is the nearest one that has a frame pointer.
  - In `reached_after` the only library calls are `RawVec::grow_one` for
    the work list and `dealloc`.
  - A DWARF-unwound record (`--call-graph dwarf`) gave no caller for 22G
    of the compile's 29.5G of `memmove`. 6.3G of it comes from
    `realloc`.
  - This is still not explained. It is the largest single item in
    `memcpyopt`, so the next step is to find it.
  - One unchecked possibility: if each iteration of a `rep movsb` counts
    as one instruction, then a few large copies would show up as this
    much.

### Verdict

The hypothesis does not hold as stated:

- `loadfwd` already runs per-block dataflow.
- `memcpyopt`'s per-candidate walks add up to 3.3 steps per op.
- Neither has a quadratic scan large enough to explain 3.2x.

The gap is in constant factors, and those come from how the memory state
is represented:

- **Eager, dense state.** The available set is filtered at every
  clobber, copied into every block and compared after every transfer
  (18 entry touches per instruction). LLVM bumps a generation counter
  and queries lazily.
- **The same problem solved several times.** Each instruction is
  visited 3.9 times per run, and whole-function facts are rebuilt for
  each of the two `loadfwd` steps. LLVM keeps MemorySSA and AA results
  between passes.
- **Dense walks.** 71% of the instructions visited are not memory ops.
  MemorySSA chains go from one memory op to the next.

So the lesson is "sparse and incremental against dense and recomputed",
not "per-op against dataflow". It applies to both families and to
`cparm`, which rebuilds its whole-function facts every round (section 1).

### Next, in expected-size order (estimates from the counters, nothing built)

1. **`loadfwd` kills by root bucket.** Keep the available set indexed by
   root, together with its class (`iso`/`ncc`/slot/exposed). A store
   then visits only its own root's entries and the exposed bucket. The
   54.5% of visits that the root alone decides are skipped. Estimate: 6–8G of the 14.4G in
   `retain` plus `kill_stops`. This is exact only if `transfer`'s
   iteration order does not change the output. The apply sweep reads
   entries by key, but rebuilding the map changes the order of `kept`.
   Check that with `clif-check codegen` hashes.
2. **Drop `loadfwd`'s apply sweep.** Record each block's rewrites during
   its last fixpoint transfer: a block is queued again whenever its input
   changes, so its last transfer sees the final input. This is exact only
   if `invs`/`invreg`, which grow during the fixpoint, are already
   complete at that point. That rules out the cheap version. One option
   is to compute `invs` first in a pre-pass. Estimate: up to a third of
   `transfer`.
3. **Find `memcpyopt`'s 26G of `memmove`.** Use a uprobe on `memmove`
   that records the size, or count `grow_one` calls inside
   `reached_after`.
4. **Keep `loadfwd`'s setup facts between `loadfwd` and `loadfwd2`.**
   Possible only if the facts can be checked or updated after the steps
   in between. About 33G is at stake, but the steps in between change the
   function.
5. **A sparse memory-op chain per function** (a small MemorySSA): one
   list per block of the memory ops it contains, which both families
   would walk in place of the dense op list. This is the structural
   version of items 1–4, and large work.

## Reproducing

- Recorder scripts: `/root/x64-crates/cf/{ab,r3,r4,r5}.sh` on big-vps
  (removed after this note). They follow `harness/census/README.md`.
- Counter patch: a `lfc` module in `loadfwd.rs` and a `mcc` module in
  `memcpyopt.rs`. These were session-local and are not committed. They
  are easy to rebuild from the description in section 3.
