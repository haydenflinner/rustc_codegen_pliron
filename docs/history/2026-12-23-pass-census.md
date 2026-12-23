# 2026-12-23: compile-cost census (where the 2.3-3x instructions go)

Question: polars_core takes 2.26x stock's user instructions to compile.
Is the excess a constant factor over the whole backend (infrastructure:
egraph, allocator, data structures) or concentrated in passes and function
shapes (algorithms)?

**Answer: concentrated by area, with algorithmic causes. There is also a
smaller diffuse infrastructure share.**
- The rustc frontend is at parity (1.05x), so the excess is not a tax on
  Rust code in general.
- The Cranelift side is at or near LLVM: the egraph/peephole work is
  1.0x, isel/emit about 0.7x, regalloc 1.5x.
- Three areas run at more than 10x what LLVM spends on the same job: the
  IR inliner, the CLIF CFG-restructuring family (jumpthread, ifconv,
  sameargs, tailmerge, ...) and SROA/slots. Together they hold 44% of our
  backend and about two thirds of the gap. Memory forwarding/DSE (3.4x)
  is another fifth.
- In each of these areas the cost is decisions and bookkeeping that are
  redone, superlinear walks on large functions, and rebuilt dominator
  trees. Cloning and rewriting are the smaller part.
- The diffuse remainder is real but smaller:
  - 190 CLIF steps at a flat cost per instruction;
  - a fixed cost per step that dominates tiny functions;
  - the step cache (5.2% of a cold compile, measured exactly);
  - pliron IR accessors, which are a third of the IR passes' leaf samples.

Tools: `harness/census/` (README there). The per-function dumps are
`clif-check bench` with `CLIF_CHECK_FNDUMP` (`e390dc05`).

## Setup

- Host: big-vps, x86-64 Linux, `nightly-2026-12-19`, tree at `306b4904`.
- Backend: built with `-C force-frame-pointers=yes`.
- Recording: `perf record -e instructions:u --call-graph fp`, one rustc per
  crate.
  - Crates: the `rg` binary crate of ripgrep, and `polars_core` from the
    polars roster entry, each alone, from captured cargo command lines.
  - Sampling period: 2M instructions for rg, 8M for polars_core.
  - Step cache: cold (`PLIRON_CACHE_DIR` fresh), as `popctime.py` runs it.
- Stock rustc's `libLLVM` has no frame pointers. Its samples are
  classified by leaf symbol only (`llvmleaf.py`), so each LLVM area is a
  lower bound: 31% of LLVM's samples land in IR core, ADT, analyses and
  "other", which are not split by area.
- The corpus shape runs use `clif-check bench` on corpora recorded from
  the same two compiles (`PLIRON_CORPUS`, release backend), with
  `PLIRON_MEMCACHE=0 PLIRON_STEPCACHE=0 CLIF_CHECK_FP=0
  CLIF_CHECK_COMPILE=1`. They give wall times on a shared host (a dsa
  sweep was running), so read their shares and exponents, not absolute
  seconds.

## Totals (instructions:u)

| | pliron | stock | ratio |
|---|---|---|---|
| polars_core, whole rustc | 2259.9G | 964.9G | 2.34x |
| polars_core, outside the backend (frontend) | 139.4G | 133.0G | 1.05x |
| polars_core, backend | 2120.5G | 831.9G | 2.55x |
| rg, whole rustc | 218.5G | 73.2G | 2.98x |
| rg, frontend | 11.6G | 10.2G | 1.14x |
| rg, backend | 207.0G | 63.0G | 3.29x |

Our backend by phase (polars_core / rg):

| phase | polars_core | rg | leaf mix (polars_core) |
|---|---|---|---|
| CLIF pipeline | 1012.9G 44.8% | 114.8G 52.5% | code 61, hash 12, clif-ir 11, alloc 7, vec 6 |
| IR passes | 782.8G 34.6% | 59.3G 27.1% | code 35, pliron-ir 33, hash 14, alloc 6, vec 6, memcpy 5 |
| Cranelift compile | 182.8G 8.1% | 17.2G 7.9% | code 71, clif-ir 7, vec 7, btree 5 |
| pliron -> CLIF lowering | 92.1G 4.1% | 9.8G 4.5% | |
| MIR -> pliron | 48.2G 2.1% | 4.9G 2.2% | |
| object/DWARF | 1.7G | 0.9G | |

Leaf classes: `pliron-ir` is a leaf in `pliron::` (Operation::get_op,
ColMap::get, Value::try_find_index, linked lists). Allocation is 6-7% of
leaves everywhere: the allocator is not the story.

## By area, against LLVM

These are census rows grouped by job (`areas.py`). LLVM's rows are its
leaf-symbol areas (`llvmleaf.py`), from 844.5G of polars_core samples.

| area | ours polars_core | share | LLVM | ratio | ours rg | LLVM rg |
|---|---|---|---|---|---|---|
| inliner (inline, partinline, cost model) | 426.3G | 20.1% | 21.0G + 14.7G clone/bitcode | 12x+ | 27.8G | 1.7G |
| memory: loadfwd, dse, memcpyopt, nocapture, callgvn, ... | 378.1G | 17.8% | 111.2G | 3.4x | 35.5G | 7.5G |
| CFG restructuring: jumpthread, ifconv, sameargs, mergechain, edgespec, tailmerge(p), taildup, ... | 365.9G | 17.3% | 19.8G | ~18x | 43.3G | 1.5G |
| loops/vectorization: licm, slp, unroll, loopvec, indvars, ... | 156.9G | 7.4% | 69.8G | 2.2x | 15.3G | 3.7G |
| peephole: egraph, clifpeep, instcombine, phisimp, ... | 143.5G | 6.8% | 137.9G | 1.0x | 15.9G | 8.1G |
| SROA and slots: sroa (with irunroll), slotmerge, slotprom, ... | 135.6G | 6.4% | 9.8G | ~14x | 10.4G | 0.4G |
| isel/emit/vcode | 100.4G | 4.7% | 146.1G (isel, machine passes, MC) | 0.7x | 9.7G | 12.8G |
| pliron -> CLIF lowering | 92.1G | 4.3% | none | | 9.8G | |
| regalloc2 | 82.4G | 3.9% | 54.9G | 1.5x | 7.5G | 4.3G |
| pipeline infrastructure (step cache, knobs, gates) | 49.1G | 2.3% | none | | 10.1G | |
| MIR -> pliron | 48.2G | 2.3% | (LLVM IR building: in its IR core) | | 4.8G | |
| ranges/vrp | 36.1G | 1.7% | (in its CFG/LVI) | | 5.0G | |
| Cranelift IR copies (`Function` clones) | 24.3G | 1.1% | | | 2.8G | |

Even if LLVM's unsplit 31% were all charged pro rata, the inliner, CFG
and SROA areas would each stay above 8x.

polars_core's backend gap is 1288.6G. By area, roughly:
- inliner +390G;
- CFG restructuring +346G;
- memory +267G;
- SROA +126G;
- loops +87G;
- lowering and MIR -> pliron +140G (no direct counterpart);
- infrastructure +49G;
- regalloc +27G.

## Inside the concentrated areas

**Inliner** (polars_core, the `inline` row, 407.5G inclusive). Cloning is
not the main cost:

| part | share | functions |
|---|---|---|
| inlining itself | 28% | `inline_call_impl`, of which `clone_blocks_into` 19% |
| cost model | ~31% | `cost_of_ref` 12%, `lean_cost` 8%, `callee_info` 8%, `ref_setup` 3% |
| call-graph bookkeeping | ~31% | `Adj::caller_fns` 7%, `State::purge_dead` 7%, `erase_body` 5%, `free_dead` 5%, `callees` 4%, `call_counts` 3% |
| String-keyed maps and collections | ~11% | `HashMap<&String, ..>` 7%, `Vec<String>` from_iter 4% |

The cost is re-derived per site and per round.

**CFG restructuring.** jumpthread is the largest CLIF step: 9.5% of the
pipeline in polars_core, 11.8% in rg.
- It is superlinear: b = 1.42 (polars_core) and 2.14 (rg), where b is the
  exponent in time ~ insts^b.
- The largest 10% of functions take 61% and 96% of its time.
- Inside it: `round_reuse` 30%, `NonNull::new_ext` 12%,
  `remove_trivial_params_inc` 11%, dominated-condition folding 9%,
  `DominatorTree::compute` 6%.
- Other superlinear members of the family: ifconv2 (b = 1.37), sameargs
  and sameargs2 (1.45 to 1.59), tailmergep (1.09), unroll (1.14 to 1.74).

**SROA** (77.9G):
- `split` 38%;
- `forward_single_store_d` 27%;
- `irunroll` 23% (it runs under sroa's driver);
- `domcheck::Dom::new` 18%, a dominator rebuild.

## The diffuse part

**190 steps at a flat cost per instruction.** Every function, of every
size, runs the median 190 steps.

| corpus | steps for 25/50/75/90% of pipeline time | top step | pipeline b | ns per CLIF inst, 256 to 16k insts |
|---|---|---|---|---|
| polars_core (28,262 fns, 9.99M insts) | 5/15/40/79 | 9.5% | 0.81 | 25 to 35 µs |
| rg (10,564 fns, 0.95M insts) | 4/15/41/81 | 11.8% | 0.76 | 25 to 35 µs |

Rebuilt analyses inside the CLIF pipeline, inclusive:
- `uses` 4.7%;
- the analysis cache 4.5%;
- ranges 3.7%;
- domtree 2.8%;
- CFG 2.7%;
- alias chains 2.7%;
- knob reads 1.8%.

That is at most ~15%. Recomputing analyses per step is not the main
cost; the passes' own code is (61% of leaves).

**Fixed cost per step.**
- rg has 6,720 functions of at most 8 instructions, 64% of its functions.
  Each costs 322 µs in the pipeline (190 steps of 1.7 µs) plus 103 µs of
  compile.
- Functions of at most 16 instructions take about 9% of rg's pipeline
  time.
- polars_core has fewer of them: functions of at most 64 instructions are
  3% of its pipeline time.

**Step cache.** The cache's `pipeline_lookup`/`pipeline_store` and their
SHA-256 keys (3.3G of `sha2` in rg alone) are most of the `?` row. An
exact A/B on the rg crate, cold cache, two runs each:

| | insn:u | insn:k | cache written |
|---|---|---|---|
| default | 212.79G / 212.73G | 11.68G / 11.75G | 94 MB |
| `PLIRON_STEPCACHE=0` | 201.65G / 201.65G | 10.47G / 10.23G | none |

That is -5.2% user and about -11% kernel instructions. A dev-loop cache
costs every cold compile 5% (it is inside the CMP numbers).

**Cranelift compile.** For one huge ISLE function it is pathological
(clcg corpus: `constructor_simplify`, 215k insts, took 50.8 s of 66.8 s
of compile). In normal crates it has b = 0.6 to 0.7 and 15-21% of
per-function time.

## What it points at

Targeted algorithm work, in order of measured excess:
1. The inliner's decision and bookkeeping (cost model per site, call-graph
   maintenance, String keys): about 390G over LLVM on polars_core.
2. The CFG family, jumpthread first: superlinear, and concentrated on the
   largest tenth of functions.
3. Memory forwarding: loadfwd plus memcpyopt is 190G alone.
4. SROA's dominator rebuilds and splits.

Two infrastructure items are cheap and measured:
- the step cache in cold compiles: 5.2% exact;
- a short pipeline for tiny functions: about 9% of rg's pipeline.

The pliron IR access share (a third of the IR passes' leaves) is the one
data-structure item worth a look after that.

No fix was picked here.
