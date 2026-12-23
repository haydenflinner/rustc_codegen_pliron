# 2026-12-23: why the `rg` crate compiles 2.5x slower than stock

The x86-64 compile-cost table of the ten popular crates
(`2026-12-22-popular-crates.md`, "Compile cost, x86-64 Linux") put
ripgrep's tree at 1.95x wall and 2.36x instructions against stock. Its
`rg` crate is the largest compile-time gap on record: 2.5-2.9x CPU, with
2.3M minor faults and about 6 s of kernel time. This note attributes it.

Setup:
- big-vps (i7-7700, NixOS), origin/main `82c281cf`, release `.so`.
- One rustc: the `rg` crate's own command line, captured from a cargo
  build of ripgrep (debuginfo=1).
- Counters from `perf stat -e instructions:u,instructions:k,minor-faults,task-clock`,
  plus peak RSS from GNU time.
- Every run gets a fresh `PLIRON_CACHE_DIR` (a cold step cache, as in
  `popctime.py`).
- The host had other agents on it (load 6-12): use the instruction and
  fault columns, and read CPU seconds as approximate.

| run | insn:u | insn:k | minor faults | CPU s | RSS MiB |
|---|---:|---:|---:|---:|---:|
| stock | 73.8G | 1.6G | 254,013 | 26.8 | 479 |
| pliron | 221.8G | 14.4G | 2,372,487 | 67.5 | 773 |
| `PLIRON_STEPCACHE=0` | 204.3G | 12.7G | 2,311,328 | 61.7 | |
| `PLIRON_JEARENA=0 PLIRON_JEDECAY=0` | 221.3G | 4.0G | 450,242 | 57.8 | 882 |
| all three off | 203.8G | 2.7G | 443,024 | 53.9 | |

The 2.5x has three parts:
1. **Page-fault churn.** About 10G kernel instructions and 1.9M faults
   come from the allocator setting, not from the passes.
2. **The cold step cache.** About 17.5G user instructions (8%).
3. **The passes themselves.** 204G user instructions against stock's 74G
   for the whole rustc. The backend is about 82% of the samples, so
   about 180G against LLVM's roughly 50G (3.6x). The cost is diffuse.

The macOS cross-check (`rgrun.sh` with `/usr/bin/time -l`, M-series,
load 15-80) shows the same signature, so this is **portable** and not an
x86-64 lowering bug:
- rg crate CPU 17.3 -> 41.6 s (2.40x).
- sys 0.3 -> 6.2 s.
- Whole tree 67.9 -> 119.0 s.
- Other crates of the tree: regex_automata 1.54x, ignore 1.85x,
  regex_syntax 1.44x, globset 1.79x.

## 1. The faults: `PLIRON_JEARENA`'s decay 0

`perf record -e minor-faults` puts the faults at first touches of memory
the allocator just got from the kernel:
- 19% `large_ralloc` -> `memmove`, and about 30% in `memmove` overall.
  These are `Vec`s growing past jemalloc's large size classes: realloc
  copies the data into a fresh extent.
- 5% `memset`.
- `proots::{key_of, affine_nf, vhn}`, `regalloc2::postopt`, the egraph's
  `CtxHashMap`, `Context::compact_ir_pools`, and a long tail of hash-table
  `reserve_rehash` calls. These are per-function dense tables sized by
  the function.

With decay 0 every page those tables free goes back to the kernel at
once, and the next function faults it in again, zeroed.
`PLIRON_JEARENA` creates the backend's worker arenas with
`PLIRON_JEARENA_DECAY` (default 0). Which of the two knobs it is:

| rg crate, Linux | insn:k | faults | CPU s | RSS MiB |
|---|---:|---:|---:|---:|
| default (JEARENA decay 0, JEDECAY 0) | 14.4G | 2,372,487 | 67.5 | 773 |
| `PLIRON_JEARENA=0` (JEDECAY still 0) | 15.0G | 2,448,708 | 67.1 | 756 |
| `PLIRON_JEDECAY_MS=100` only | 14.4G | 2,325,100 | 69.3 | 780 |
| `PLIRON_JEARENA_DECAY=100` only | 6.1G | 705,019 | 62.6 | 819 |
| both 30 ms | 7.2G | 820,122 | 64.0 | 807 |
| both 100 ms | 5.9G | 654,808 | 60.4 | 819 |
| both 300 ms | 5.2G | 560,971 | 64.6 | 822 |
| both 1000 ms | 4.3G | 441,639 | 59.0 | 876 |
| `JEARENA_DECAY=1000 PLIRON_JEPURGE=1` | 5.2G | 592,826 | 66.9 | 787 |
| `JEARENA_DECAY=1000 PLIRON_JEPURGE=2` | 5.4G | 641,984 | 66.8 | 787 |
| `JEARENA_DECAY=100 PLIRON_JEPURGE=2` | 7.2G | 914,667 | 67.6 | 780 |

The churn is the worker arenas' decay, which is set together with the
arenas: decay 0 from the first allocation on.
- `JEARENA=0` alone does not help. The threads then fall back to the
  default arenas, which `JEDECAY` has set to 0 as well.
- `JEDECAY` alone does not matter.
- Any nonzero worker decay removes most of the churn. The cost is RSS.
- Retaining pages during a CGU and purging at its end (`JEPURGE=1`)
  keeps the RSS cost to +2% on rg.

The 2026-12-21 Linux sweep (`2026-12-21-compile-mem-fix.md`) found
"minor faults within 3% across the three decays". That sweep varied
`PLIRON_JEDECAY_MS`, the knob that does not matter here.

memprobe on the six ctime inputs (median of 3, RSS MiB / user+sys CPU s
/ minor faults):

| crate | default | `JEARENA_DECAY=100` | `=1000 + JEPURGE=1` |
|---|---|---|---|
| kernels | 170.6 / 1.27 / 60k | 171.8 / 0.97 / 32k | 174.2 / 1.31 / 31k |
| miniz-oxide | 176.8 / 1.44 / 59k | 178.3 / 1.11 / 33k | 180.2 / 1.41 / 34k |
| gimli | 341.0 / 3.30 / 116k | 349.9 / 2.95 / 84k | 349.9 / 3.92 / 85k |
| serde-json | 257.5 / 2.41 / 89k | 261.3 / 2.26 / 50k | 263.7 / 2.74 / 54k |
| regex-syntax | 358.7 / 7.49 / 278k | 370.2 / 6.81 / 118k | 378.1 / 7.82 / 126k |
| syn | 502.3 / 19.40 / 585k | 517.7 / 18.26 / 268k | 532.5 / 19.38 / 246k |

- The two columns were separate sessions; compare each with its own
  default:
  - `JEARENA_DECAY=100`: RSS geomean +2.0%, CPU -6% to -24%.
  - `=1000 + JEPURGE=1`: RSS +2.9%, CPU -4% to -7% against that run's
    default (172.4/1.40, 177.8/1.52, 344.9/4.13, 260.1/2.86,
    358.1/8.32, 499.0/20.37).
- polars_arrow (Linux) has the same signature: 1.77M faults and 11.2G
  kernel instructions. With `JEARENA_DECAY=100`: 672k faults, 5.4G,
  CPU 71.6 -> 66.1 s, RSS 1038 -> 1057 MiB.
- macOS rg (load 70+, CPU unreliable): with `JEARENA_DECAY=100`, faults
  382k -> 103k, sys 4.8 -> 3.8 s, RSS 683 -> 769 MiB (+13%). With
  `=1000 + JEPURGE=1`: faults 390k -> 120k, sys 5.6 -> 4.3 s, RSS
  697 -> 745 MiB (+7%).

**Not changed: it is a trade.** Any setting that removes the churn
gives back some of the MEM axis:
- Linux: about +2-3% on the ctime inputs, +2-6% on rg.
- macOS: +7-13% on rg.

The gain is CPU: about 5-10% of a big crate on Linux, with kernel
instructions cut by more than half. This is for the parity card's owner
to decide. A per-target default (Linux only, where faults are dearer:
each purge is an `madvise(MADV_DONTNEED)`) would be the narrow form.

The real fix removes the churn's source, not its symptom:
- the per-function dense tables (`proots`, postopt, `compact_ir_pools`)
  should reuse a thread-local buffer instead of a fresh allocation per
  function;
- the `large_ralloc` growth should get capacity up front.

`perf record -g` gave no stacks for the fault event on this perf build,
so the callers of `large_ralloc` are not yet named.

## 2. The cold step cache: 8%, now 5%

Diffing `perf record -e instructions:u` with the cache on and off
(rg, in G instructions):

| part | G insn |
|---|---:|
| knob-read recording: the `READS` frames, `record`, `hash_one<&str>`, `HashMap<String, Option<String>>`, `__tls_get_addr`, reading the windows out into a sorted `BTreeMap`, `PassConfig::get/is/enabled` | ~7.5 |
| `sha256` (soft: the i7-7700 has no SHA-NI) | 2.8 |
| `memcmp` (read lists compared and sorted) | 1.5 |
| `memmove` (stencil clones) | 1.2 |
| postcard serialization | ~1.5 |
| allocation | ~1.0 |

Each function's pipeline recorded 18.1M reads across the crate, about
1,700 per function, of 378 distinct knobs. The pipe entry stored all 378
names and values: 6.4 KB of a 9 KB median entry. 167 MB of entries were
written for one crate. But the 10,562 entries have only 798 distinct
read lists, and one list covers 62% of them.

Most of the 18.1M were four knobs read once per step per function:
- `PLIRON_SHAPE_ONLY`, `PLIRON_NOSHAPE`, `PLIRON_CHECK_REDUCIBLE` and
  `PLIRON_GIANT_MAX`, about 2.0M each. Their `LazyLock` memo is bypassed
  while a window is open.
- `PLIRON_STEP_FNS` and `PLIRON_LT_PROBE`, about 0.9M each, although they
  were `EnvMemo`s. `EnvMemo::seen` is one atomic for all threads, so
  parallel CGU workers overwrite each other's window and rerun the
  initializer.

Changes (no output change; the cache still keys on exactly the reads
made):
- `pliron-cfg`: a read interns its `(var, value)` pair to an id
  (`read_id`, with a thread-local cache in front of a global table) and
  sets one bit in the innermost frame. Closing a frame ORs its bits into
  the frame outside it. `reads_take_set` returns an interned `ReadSet`
  (sorted pairs plus a process-local id; equal sets share one `Arc`).
  `reads_take` builds its `BTreeMap` from it.
- `EnvMemo` captures its initializer's read ids once, in a frame of its
  own, and marks them in each later window. It no longer calls
  `config()` per window, and a lost race on `seen` costs a few bit sets.
- `pipeline.rs`: `GIANT_MAX`, `SHAPE_ONLY`, `NOSHAPE`, `SHAPE_CHECK` and
  `CHECK_REDUCIBLE` are `EnvMemo`s.
- `stepcache.rs`: a `PipeVariant` stores the sha256 of its read set
  (`rs`) instead of the list. The list is written once per digest to
  `reads/<digest>.bin`. A lookup decides each digest once per process
  (`read_set_ok`). A digest whose list is gone (evicted) is a miss and
  is not memoized, so a set this process makes later can still validate.
- `PLIRON_MCPROF=1` prints the 25 most-recorded knobs (`mcprof-keys`).

Results on rg:
- Recorded reads 18.1M -> 6.8M.
- insn:u 221.7G -> 215.3G (-2.9%; two runs each, equal to 0.1G).
- The cache's cold overhead (against `PLIRON_STEPCACHE=0`, 204.1G) goes
  from 17.4G to 11.2G.

The leaf-2000 probe (`harness/stepcache_probe.py` run with the
`.dylib` path):
- prime: 2001 misses; warm: 2001 hits, byte-identical object; the
  comment, body-edit and fact-edit phases are as before.
- `PLIRON_UNUSED_KNOB_ZZ=1` still hits.
- `PLIRON_JUMPTHREAD=0` misses, then hits.
- The default then hits again (both variants kept).
- With `reads/` deleted: misses, then hits.

Test: `pliron-cfg/tests/read_sets.rs`.

What the cache buys back warm: rg with the cache filled by an earlier
build is 129.0G instructions and 44.3 s CPU (cold 221.8G, 67.5 s).

What is left of the cold cost:
- sha256 of about 6 KB per function: input key and stored state;
  hardware SHA on newer x86 and on aarch64.
- Cloning and serializing the output stencil.
- About 1.3G of reads that are recorded per call inside passes:
  `PLIRON_RSE` 334k, `PLIRON_EQ01` 213k, and a tail of `pass_enabled`
  calls at about 42k each, one per function per step.
- On macOS the cache's file writes are most of the sys time: rg sys
  4.2-5.0 s with the cache, 1.7 s without.

## 3. jumpthread: the diffuse genus, plus a rescan per round

`PLIRON_TIMING` over rg's CGUs put jumpthread first (10.4 s of 101.5 s
summed pipeline time). On the rg corpus (10,564 functions,
`clif-check bench`, new `CLIF_CHECK_FNTOP=jumpthread`):
- jumpthread is 2.2-2.9 s of a 19-26 s pipeline.
- The top 25 functions hold only 21% of it. All are 2-7k instructions
  (rg's `flags::doc` help generators, grep-searcher's `Core` instances,
  serde_json's `format_escaped_str`) at 6-10 µs per instruction. No
  outlier.

So it is the same enemy as regex-automata's spread-out cost: a pass that
is expensive everywhere, not on a few functions.

Inside a function the cost is the fixpoint loop. With
`PLIRON_TRACE=pliron::jumpthread=info` over the corpus:
- 2,501 loops ran 7,399 rounds.
- Each round runs `trivp`, `deadp`, `domcond`, `ifconv+bypass` and the
  `nn+round` scan over the whole function. The top function: 734 then
  620 blocks scanned per round, about 2.4 ms a round, 11 rounds.
- But most rounds change little:

| round's edits | rounds | time |
|---|---:|---:|
| 0 (the last round) | 3,937 | 0.34 s |
| 1 | 1,887 | 1.20 s |
| 2-3 | 755 | 0.43 s |
| 4+ | 820 | 0.82 s |

- Rounds 3 and later are 1.46 s of 3.25 s.
- 259 loops stop at the 8-round cap.

A worklist that revisits only blocks next to the last round's edits would
take most of the 1-edit rounds. That breaks the "converge incrementally"
rule in AGENTS.md as written; it is the item for jumpthread.

Within the step, by LBR call stacks on the 200 costliest functions:
- `round_reuse` 34%.
- `remove_trivial_params_inc` 13.5%, nearly all self: every call walks
  every param slot of every block again to recheck `ChkR`/`ChkD`
  verdicts.
- `ifconv::run` 9%, `fnn_keep` 9%, `fold_dominated_conds_at` 8%,
  `Cd::get` 7%, `remove_dead_params_bl` 6.6%.

## 4. polars

polars' tree measured 2.32x instructions. Crate by crate (stock user s
from the captured build): polars_core 309 s, polars_ops 95,
polars_compute 91, polars_parquet 85, polars_arrow 47.

polars_arrow alone is 1.73x instructions (131.1G -> 227.1G) and has
rg's fault signature (above).
polars_core was not measured alone. A crate's rlib built through the
backend gets another crate hash, and the polars_arrow runs replaced the
stock one that its dependents name (E0463). Measuring it needs the tree
rebuilt with stock rustc first.

## What is left

The pass cost is the bulk: 204G against 74G. It is spread over steps
and functions:
- jumpthread is the largest step, at about 11%.
- The allocator is 10% of self samples (malloc, free, realloc and the
  jemalloc tcache flush).
- Hash maps are another 9%.

Concrete next items:
- jumpthread's per-round rescans.
- Per-function tables reused across functions (fewer allocations and,
  with them, fewer faults at any decay).
- The worker-arena decay decision above.
