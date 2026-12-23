# 2026-12-23: per-function table reuse (backend minor faults)

Follow-up to `2026-12-23-rg-compile-attrib.md`, where ripgrep's `rg` crate
showed 2.36M minor faults under pliron against 254k under stock rustc. The
cause is `PLIRON_JEARENA_DECAY=0`: the backend's jemalloc arenas purge a
freed extent at once, so a table bigger than the thread cache (32 KiB) gives
its pages back when it is dropped, and the next table of the same function
faults them in again. The decay default stays 0 (coordinator's decision).
This note covers removing the churn at its source, and the bound on what
that can reach.

All numbers: big-vps (i7-7700, NixOS), x86-64, the captured `rg` rustc
command (`rgrun.sh`: `perf stat` `minor-faults`, `instructions:u/k`,
`task-clock`, GNU time `%M`), three runs per side unless noted.

## Result

| build | minor faults | insn:u | insn:k | CPU | RSS |
|---|---:|---:|---:|---:|---:|
| main `fc1bb677` | 2,353k / 2,355k / 2,350k | 215.4G | 14.4G | 68.9 s | 762–767M |
| table reuse (this note) | 1,884k / 1,874k / 1,878k | 213.6G | 12.1G | 67.3 s | 754–783M |
| + `JEARENA_EPOCH` probe | 781k / 807k / 771k | 213.4G | 5.9G | ~60 s | 785–832M |

**Minor faults -20.2% (2.35M -> 1.88M)**, user instructions -0.85%
(the regalloc2 change below), kernel instructions -16%, CPU -2%, RSS within
run-to-run noise. Output is unchanged: `clif-check codegen` over the std
corpus gives an identical per-function table (instructions, stack accesses,
spills, moves) before and after each change.

memprobe (median of 3; RSS spread between runs of one build is about ±10 MiB):

| input | faults main -> reuse | RSS main -> reuse |
|---|---|---|
| kernels | 63k -> 60k (-5%) | 170.9 -> 170.2 MiB |
| miniz-oxide | 59k -> 57k (-3%) | 176.3 -> 176.7 |
| gimli | 116k -> 114k (-2%) | 342.6 -> 340.4 |
| serde-json | 90k -> 84k (-7%) | 256.6 -> 258.0 |
| regex-syntax | 279k -> 261k (-6.5%) | 348.1 -> 349.5 |
| syn | 579k -> 533k (-8%) | 497.9 -> 509.4 (a rerun: 496.1 -> 504.9; main's own runs span 494–504) |

polars (stock dependency tree rebuilt, each crate's captured rustc command
run alone, outputs to a scratch dir; one run per side, with other builds
running beside them, so CPU carries some contention):

| crate | faults main -> reuse | insn:u | insn:k | CPU | RSS |
|---|---|---|---|---|---|
| polars_arrow | 1.73M -> 1.48M (-14.5%) | 222.8G -> 220.2G | 10.8G -> 9.6G | 77.7 -> 77.1 s | 1021 -> 1038M |
| polars_core | 20.5M -> 16.5M (-19.4%) | 2231G -> 2208G | 118.5G -> 98.0G | 754 -> 722 s | 5124 -> 4955M |

polars_core under stock rustc in the same setup: insn:u 975.9G, insn:k 12.3G, 1.97M faults, 354.7 s, 2679M. CPU against stock goes from 2.13x to 2.03x, and insn:u is 2.26x. We still take 8.4x stock's faults, so the per-function tables were only a fifth of polars_core's churn. On rg the rest is per-CGU IR growth (`reserve_ir`, `compact_ir_pools`, nocapture); polars_core has not been attributed. The CPU gap is mostly user instructions, though (2.26x), not the kernel's 8x.

On these mid-size crates nearly all of the saving is the regalloc2 and
egraph changes (`PLIRON_BUFPOOL=0` leaves syn at 538k). The buffer pool
pays on rg's large functions.

## What changed

1. **`bufpool`** (`pliron-clif-opt/src/bufpool.rs`). A per-thread pool of
   empty buffers of at least 32 KiB. `EMap`/`ESet` (`VMap`, `IMap`, `BMap`,
   `VSet`...) hand their slot and key vectors to it on drop and take from it
   when they grow. `bufpool::release` frees the pool at the end of each
   function's pipeline and each function job (`lower::run_job`), so nothing
   outlives the function that freed it. The pool holds at most 64 MiB
   (`PLIRON_BUFPOOL_MB`) and 32 buffers. A buffer is handed out with length 0,
   and a buffer of another element size or alignment is never used, so no
   table can read another's contents (test `pliron-clif-opt/tests/bufpool.rs`).
   `PLIRON_BUFPOOL=0` turns it off. rg: 2.36M -> 2.02M faults
   (webmerge's and sameargs' `proots` memo tables were the largest
   per-function churn: `wm::skey`/`wm::scan`/`wm::nf`/`wm::canon` were 9.0
   of 28.5 GB in blocks over 32 KiB on the clcg corpus; with the pool,
   19.2 GB in total).
2. **regalloc2 `postopt` columns** (`vendor/regalloc2/src/ion/postopt.rs`).
   The reload/store dataflow kept a mirror state for every one of the 256
   `PReg` indices per block (`ins`/`outs`: 4 KiB a block each, and every meet
   looped over 256 entries). It now has one column per preg that some edit
   names, in preg-index order. Only an edit makes a preg mirror a slot, so a
   def or clobber of another preg changed nothing, and the forwarding
   search finds the same first match. rg: insn:u -2.0G (-0.9%), faults
   2.02M -> 1.94M.
3. **Spare egraph tables** (vendored Cranelift `scoped_hash_map::spare`).
   The GVN map and the elaborator's value map, each sized by the
   function's value count, are kept in a per-thread spare and reused by the
   function's next egraph run (pipeline and compile path), and dropped by
   `cranelift_codegen::pliron_release_spares` at the end of the function
   job. Nothing iterates either map, so capacity never reaches the output.
   rg: 1.94M -> 1.88M.

`clif-check`'s `PLIRON_ALLOCSTATS=1` table has a third column: bytes in
blocks over 32 KiB, per step (`PLIRON_ALLOCSTATS_SORT=big` ranks by it).
That is the cheapest proxy for the faults these tables cost in rustc.

## The bound: `PLIRON_JEARENA_EPOCH=1` (measurement probe, default off)

With `PLIRON_JEARENA_DECAY=-1` (arenas never purge on their own) and
`PLIRON_JEARENA_EPOCH=1`, a backend thread purges its own arena after each
function job and each CGU-pool stage job. Freed pages are then reused
within a function and never across functions: exactly what perfect
per-function table reuse would give, for every table at once. rg: 0.78M
faults (-66%), CPU -13%, RSS +3..+9% (787–832M). memprobe: faults -35..-45%,
CPU -2..-7%, RSS +0.3% (kernels) to +5.3% (regex-syntax).

So the source fixes above take about a quarter of what reuse can take. The
rest is spread thin. Faults by site on rg after the three fixes
(frame-pointer build, 1/50 sampled), with no site above 4%:

- realloc copies 19.8%;
- regalloc2 `postopt` 4.0% (before item 2);
- the egraph's `CtxHashMap` 3.6% (before item 3);
- `compact_ir_pools` 3.2%;
- `loadfwd::run_deref` 2.6%;
- `nocapture` 4.8% together;
- `callgvn` 2.3%;
- `DbgInfo::loc` 2.1%;
- `Ranges::new` 1.6%;
- then hundreds of sites under 1.5%.

The realloc callers, from a uprobe on rustc's jemalloc `realloc` (blocks
over 32 KiB, 2.86 GB in total), are led by per-CGU pliron IR structures:

- `Context::reserve_ir` 10.7%;
- `nocapture::run_with` 10.0%;
- `compact_ir_pools` 8.6%;
- slotmerge 5.4%;
- demanded 3.3%;
- `NonNull::new_ext` 3.2%;
- the egraph 3.1%;
- `alias_of` 2.4%.

The per-CGU structures are first-touch costs of a CGU, not churn within a
function.

## Item 2: jumpthread's later rounds (measured, not changed)

`run_rnn_cd`'s fixpoint on the std corpus (one thread, `PLIRON_TRACE`
phase timers): 2.92 s, of which rounds 3+ are 41.5% (1.21 s). Within rounds
3+, `nn+round` is 0.61 s; 0.11 s of that is rebuilding the `NonNull` proof
fixpoint, and the rest is the threading scan: 410k blocks visited, 81k pass
the cheap gates, 115k edge evaluations, 7.5k edits.

A worklist round must re-evaluate every block whose verdict can change:
- blocks whose dominator chain changed (the range facts come from it), which
  can be any block reachable from an edited predecessor;
- their successors;
- blocks that got past the taken test in the previous round.

For rounds that threaded something, the blocks reachable from the edited
predecessors are 65.7% of the function's blocks (4,498 rounds, std corpus).
So a worklist that stays byte-identical saves at most about a third of the
scan, roughly 3–4% of jumpthread and 0.2% of a compile. Avoiding the
`NonNull` rebuilds (trivp/domcond/ifconv drop the kept proofs) changes which
tests fold, so it is not byte-identical either. Rounds 3+ are spread over all
phases:

- trivp 0.20 s;
- ifconv+bypass 0.20 s;
- deadp 0.10 s;
- domcond 0.10 s;
- round 0.61 s.

The cost is the number of rounds, not a rescan that a worklist removes.
