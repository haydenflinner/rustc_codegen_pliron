# regex-automata compile time: where it goes after the overnight cuts, and three more cuts

Date: 2026-12-21
Base: `de6227f7` (release dylib built in the `fable-regexcmp` worktree).
Commits: `c5d82aff`, `fff9215c`, `efc8e9cd` (all byte-identical).
Host: macOS ARM64, 14 cores, **load average 21-37 throughout** (other lanes'
builds). Wall-clock numbers in this file are noisy for that reason. The
conclusions rest on process CPU time, `PLIRON_TIMING_CPU=1` per-step thread
CPU and single-threaded `clif-check bench`.

Command: the `ctime.py --v3` regex-automata invocation (`ctime.regex_automata_args()`,
`rustc -O`, 16 CGUs, default `-C embed-bitcode`), `PLIRON_STEPCACHE=0`.

## 1. Where the time goes (whole compile)

`-Ztime-passes`, one run each, same load:

| pass | LLVM | pliron |
|---|---:|---:|
| total | 2.96 s | 4.27 s |
| `generate_crate_metadata` | 0.69 | 0.64 |
| `type_check_crate` + `MIR_checking` + mono collector | 1.00 | 0.95 |
| `codegen_crate` (main-thread translation, incl. waits) | 0.34 | 1.71 |
| `LLVM_passes` / `finish_ongoing_codegen` | 0.52 / 0.17 | 2.69 / 1.04 |

The frontend and metadata are the same work on both sides. The whole gap is
in the backend phase.

samply, 2 kHz, whole process. CPU by phase:

| phase | pliron CPU | LLVM CPU |
|---|---:|---:|
| rustc frontend (typeck, borrowck, MIR opt) | 1.90 s | 1.52 s |
| metadata encode | 0.99 s | 0.94 s |
| MIR -> pliron IR (main thread) | 0.29 s | 0.12 s (`codegen_to_LLVM_IR`) |
| pliron IR-opt (`iropt_head`/`_tail`) | 2.78 s | |
| IR -> CLIF lowering | 0.41 s | |
| CLIF pipeline (`run_pipeline`) | 4.65 s | |
| Cranelift compile (isel, regalloc, emit) | 1.21 s | |
| **backend total** | **9.3 s** | **6.7 s** (all LLVM) |

Process CPU (`ru_utime + ru_stime`, interleaved): pliron 17.0 s, LLVM 12.1 s
(load 22). In a later run at load 37: 13.2 s and 8.8 s. The ratio is
**1.4-1.5x in CPU**. It is the same as the wall ratio, so parallelism is not
what loses.

### Backend timeline (pliron)

Per-thread 100 ms buckets from the same profile:

- The main thread translates CGUs 00-04 and 11-15 from 2.0 s to 3.2 s. Then
  it parks in `cgupool::submit`, because `PLIRON_CGU_INFLIGHT=8` binds.
- From 3.8 s to 4.5 s, `PLIRON_MTHELP` runs a whole `finish_b` (lowering plus
  the CLIF pipeline of one CGU) on the main thread.
- Only after that, at 4.5 s, does it translate CGUs 05-10. Their IR-opt
  starts about 1.2 s after the first CGUs' IR-opt.
- LLVM's backend phase keeps 5-10 cores busy for 1.65 s. Ours averages about
  2.5 cores over 3.7 s, with waves: IR-opt, then CLIF, then IR-opt for the
  late CGUs.

A/B of the scheduling knobs. These are byte-identical by construction (see
`docs/determinism.md`). Five rounds, interleaved, load 22:

| side | wall med | CPU med | RSS med |
|---|---:|---:|---:|
| default (`INFLIGHT=8`, `MTHELP=1`) | 3.567 s | 16.99 s | 604 MiB |
| `PLIRON_MTHELP=0` | 3.518 | 16.98 | 607 |
| `PLIRON_CGU_INFLIGHT=0` (no cap) | 3.714 | 17.39 | 627 |
| `PLIRON_CGU_INFLIGHT=12` | 3.571 | 17.28 | 629 |

None of these helps on an oversubscribed host: the CPU total decides. The
main-thread stall is real. It may matter on a quiet machine, but that is
**not measured**. A main thread that, while capped, takes function-level
units (`steal_fnjob`) before whole CGU stages would remove the stall without
lifting the memory cap. That is a candidate for a quiet-host A/B.

### `PLIRON_CHUNK` does not apply to this measurement

`docs/PARITY.md` credits regex-automata with -15% wall from chunking. The
`ctime-v3` invocation is plain `rustc -O --crate-type rlib`:

- It has 16 CGUs, and chunking only splits a single CGU of at least 4,096
  items.
- It uses the default `-C embed-bitcode=yes`, which sets `bitcode_needed`.
  `chunk_plan` returns `None` in that case (`src/lib.rs`;
  `history/2026-12-21-chunked-partitioning-rollout.md` §2).

No chunk stats line appears under `PLIRON_TRACE=pliron::stats`. The
`ctime-v3` CMP number for regex-automata is unchunked.

## 2. Is it a few enormous functions or many functions?

The answer is both. A few huge functions are superlinear, and those have now
been cut. The rest is linear volume.

The CLIF corpus of the compile has 1,699 functions and 498,570 pre-pipeline
instructions. `clif-check report` gives per-function pipeline time
(single-threaded replay):

| insts per fn | fns | share of insts | share of time | us/inst |
|---|---:|---:|---:|---:|
| < 100 | 1,012 | 7.2% | 5.4% | 11.3 |
| 100-500 | 442 | 20.2% | 14.0% | 10.6 |
| 500-2,000 | 197 | 35.3% | 27.8% | 11.9 |
| 2,000-5,000 | 38 | 22.0% | 22.8% | 15.8 |
| >= 5,000 | 10 | 15.2% | **30.1%** | **30.0** |

Before the cuts, the two largest outliers were `PikeVM::search_slots_imp` and
`PikeVM::which_overlapping_imp`. Each has about 9k instructions and 1.9k
blocks after inlining, and each took 640 ms (70 us/inst). Together they were
17% of the crate's whole CLIF time, and each is a single-threaded floor on
its CGU's finish. The top 10 functions were 31%, the top 100 were 66%.

Steps that are superlinear on the 48 functions of 2,000+ instructions. The
"excess" column is the step's time on the big set minus its mid-set
(500-2,000) per-instruction cost scaled to the big set:

| step | big | mid, scaled | excess |
|---|---:|---:|---:|
| `unroll2` (mostly the `dse` it reruns) | 185 ms | 26 | 159 |
| `jumpthread` | 393 | 241 | 152 |
| `licm3` / `licm` / `licm2` | 154 / 143 / 113 | 27 / 65 / 58 | 127 / 78 / 56 |
| `dse` / `dse3` / `dse2` | 130 / 67 / 57 | 42 / 28 / 30 | 88 / 39 / 28 |
| `loadfwd` | 205 | 139 | 66 |

Below 2,000 instructions the pipeline is linear, at about 11 us per
instruction. That part shrinks only with less code. regex-automata's SIZ is
1.32x: we compile about a third more instructions than LLVM emits.

## 3. Cuts landed (byte-identical)

All three were checked across all 14 `ctime-v3` inputs: 92 objects, **0
differences**, base `de6227f7` against each candidate. The rlib members are
compared byte for byte, and serde-derive's proc-macro dylib by `otool -t`.
`gate.py --skip debuginfo`: passed, 159 jobs. regex-automata corpus replay
`--check` with `PLIRON_VERIFY=full`: 1,455 ok, 244 inconclusive, 0 bad.

1. **`c5d82aff` licm: skip clobber scans whose answer cannot matter.**
   - `hoists_inner` returns false for a load that is not
     dereferenceable-safe and has no scoped or operand-frozen tag, whatever
     the writer scan says, so the scan is skipped for it.
   - The scan stops at the first clobbering writer. The full count stays
     under debug tracing.
   - `promote_loc`'s seed scan stops once the seed is gone.
   - Every skip waits until `ArmBnd`'s lazy `Ranges` exists, so a skipped
     call never moves its construction past a mutation.
   - `PLIRON_LICM_PEEL` is read once (`pass_enabled` was 3.7% of licm).
2. **`fff9215c` unroll: one predecessor index for `cval`.**
   - `cval`'s block-param case collected every block's terminator at every
     recursion step, and `trip()` calls `cval` (depth 6) on every value a
     loop body uses.
   - It now builds a predecessor index on the first param query of an
     unmutated function, shared across `trip()`'s prologue.
   - The answer is order-independent: it is the one constant every edge
     agrees on, and any miss gives `None`.
3. **`efc8e9cd` licm: hoist the loc-only half of `clobbers` out of the
   writer scan.**
   - `clobber_pre` computes the readonly immunity (`deref_fact`) and the
     loc's concrete root once per loc instead of once per writer.
   - `own_write` does a `norm_root` per store writer per candidate, and is
     read only on the two in-region paths. It is now computed on demand
     there.

`clif-check bench` (single-threaded, corpus replay):

| set | step | before | after |
|---|---|---:|---:|
| the two PikeVM bodies | whole pipeline | 1,230 ms | ~430 ms |
| | licm+licm2+licm3 | 652 | 93 |
| | unroll | 40 | 8.7 |
| 48 fns of 2k+ insts | licm+licm2+licm3 | 410 | 292 |

**Caveat: corpus replay overstated the live licm cost.** The live compile
(`PLIRON_TIMING=1 PLIRON_TIMING_CPU=1`, per-step thread CPU summed over all
CGUs) never spent 650 ms of licm on the PikeVM bodies: its whole-crate licm
was 481 ms. The facts the corpus records are not all the facts licm reads
live (scoped tags, regions). Live, one run each, same host:

| step | base | after the 3 cuts |
|---|---:|---:|
| `licm` / `licm2` / `licm3` | 211 / 147 / 124 ms | 145 / 102 / 87 ms |
| `unroll2` | 193 | 164 |
| `*pipeline*` (all CLIF steps) | 6,366 | 6,139 (-3.6%) |

Process CPU, 9 interleaved rounds at load 37: 13.20 -> 13.11 s (-0.7%). An
earlier run, 7 rounds at load 22: 17.09 -> 16.82 s (-1.6%). Wall time moved
within the noise.

Use `PLIRON_TIMING_CPU=1` on the real compile to rank work. Use corpus
replay only to iterate on a step you have already picked.

## 4. What is left, by live CPU

These are the leaders after the cuts, from per-step thread CPU of the real
compile and samply self time.

- **CLIF pipeline, about 6.1 s thread CPU** (4.6 s in samply).
  - Steps: `jumpthread` 511 ms, `loadfwd` 289, `ifconv2` 269, `scopedfwd`
    228, `unroll2` 164 (the `dse` it reruns; `Demands` is a dense per-block
    map, cloned and compared per pop), `dse` 164, `clifpeep` 157 (mostly
    `webmerge_ctx`), `mergechain` 146, `loadfwd2` 137, `slp` 133.
  - jumpthread already carries its state across rounds (earlier lanes); no
    cheap byte-identical cut is left in it.
- **Cranelift emit, about 1.6 s.** Register allocation 600 ms
  (`regionsplit` `Flow::{bfs,max_flow_bounded}` is still the top regalloc
  self time), egraph 308 ms, CFG/domtree/VCode emission about 250 ms each.
- **IR-opt, 2.8 s CPU.** `inline::run` 0.72 s (`callee_tags`, `ops`),
  `sroa` 0.33 s, `nocapture::run_with` 0.27 s, `memcpyopt` 0.27 s
  (`try_forward_sret`, `dst_reader_scan`), `guardelim::run_fn` 0.20 s.
  `cgu.13`'s IR-opt is the longest single job: inline is 20% of it.
- **Allocator churn.** `_platform_memmove`, jemalloc and zone free together
  are about 7% of process self time. It is spread across everything; no
  single site stands out.

Suggested next steps:

1. A quiet-host A/B of a main-thread help policy that prefers fn-level units.
   Scheduling only; expected to matter only when cores are free.
2. Sparse or persistent `dse::Demands`: the biggest remaining superlinear
   term on large functions.
3. Code volume: a SIZ cut on regex-automata (inlining into `find_fwd`/PikeVM
   bodies) is also a CMP cut. The pipeline is linear at about 11 us/inst for
   most functions.
