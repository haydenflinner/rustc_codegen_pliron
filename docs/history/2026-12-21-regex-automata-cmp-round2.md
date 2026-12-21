# regex-automata CMP, round 2: dse, jumpthread, inline, MTHELP (2026-12-21)

This round follows [`2026-12-21-regex-automata-cmp-attribution.md`](2026-12-21-regex-automata-cmp-attribution.md).
It works through that doc's leaders in priority order. Every compile-cost
change below gives byte-identical output: the ctime-v3 inputs compile to the
same 92 objects (rlib `.o` members compared byte for byte, dylibs by
`otool -t`). The host load average was 15 to 58 throughout. Pass timings are
therefore interleaved A/Bs or retired-instruction counts (`/usr/bin/time -l`),
which repeat to about 0.1% here.

## Setup

These sets are subsets of the regex-automata corpus (1,699 functions,
`PLIRON_CORPUS`), replayed with `clif-check bench`:

- **big**: the 48 functions of at least 2,000 instructions, 242k instructions in all.
- **mid**: the 197 functions of 500 to 2,000 instructions, 212k instructions.

## 1. dse: superlinear, two cuts landed

Per-instruction step time, big against mid:

| step | big | mid | ratio per inst |
|---|---:|---:|---:|
| dse | 57.6 ms | 20.2 ms | 2.5x |
| dse2 | 34.6 | 14.3 | 2.1x |
| dse3 | 33.1 | 13.3 | 2.2x |
| unroll2 (runs dse) | 85.7 | 13.8 | 5.4x |
| licm | 79.0 | 25.8 | 2.7x |
| jumpthread | 241.8 | 132.3 | 1.6x |
| loadfwd | 94.2 | 76.7 | 1.1x |
| egraph | 49.9 | 52.7 | 0.8x |

dse shows the same bimodal signature as licm. Its fixpoint is dense: each
block holds a `Demands` state of up to `MAX_LOCS` (256) ranges, and a pop
copies it. The state grows with function size until the cap, so cost is
blocks × state.

A profile of dse on big found the following:

- `Demands` clones were the largest item, inside `RawTable::clone`.
- `union` came next.
- `dse_inputs` was third.

Two changes landed:

- **`2bb9e946`, `Rc<Demands>` states.** A block with one successor starts
  from that successor's `inn` as is. A block without memory ops passes its
  state through. Both used to deep-copy.
  - Interleaved, 3 rounds on big: dse 62.7 → 58.1 ms, dse2 36.8 → 34.6,
    dse3 34.3 → 33.1, unroll2 86.7 → 83.6.
- **`223f3c21`, `Ranges` as `SmallVec<[(i64, i64); 2]>`.** Most roots carry
  one or two ranges, and with `Vec` every clone allocated once per root.
  - −0.28% retired instructions for the whole pipeline on big, in three
    interleaved pairs (−57M, −79M, −70M). That is about −5% of dse.
  - Wall-clock A/Bs were inside the load noise.

What is left: the fixpoint still clones a state at every multi-successor
merge and at every block with memory ops. A persistent map (a HAMT, or a
sorted vector with structural sharing) would turn those clones into
pointer copies. That is a data-structure rewrite of `Demands`, not a cut,
and was not done.

## 2. jumpthread: no further byte-identical cut found

Prior rounds already took the cheap waste:

- `767cef43`, `78df165e`, `a176ee20`.
- [`2026-12-21-jumpthread-compile-cost-audit.md`](2026-12-21-jumpthread-compile-cost-audit.md).
- [`2026-12-21-loadfwd-and-jt-followups-audit.md`](2026-12-21-loadfwd-and-jt-followups-audit.md).

On big, `run_rnn_cd` splits as follows:

| item | share |
|---|---|
| `round_reuse` | 39% |
| `NonNull::new_ext` | 20% |
| `ifconv::run` | 14% |
| `fnn_keep` | 10% |
| `fold_dominated_conds_at` | 9% |
| `remove_dead_params_bl` | 8% |

There is no single hotspot. The superlinear part is the iteration tail of
the 8-round fixpoint.
`PLIRON_TRACE=pliron::jumpthread=info` on the two PikeVM bodies shows the
pattern:

- The first iteration makes 66 edits.
- Iterations 4 to 8 make one edit each.
- Each of those iterations still runs trivp, deadp, domcond,
  ifconv+bypass and round over all 1,216 blocks, about 1.5 ms per iteration.
- In total, about half of the 18.6 ms loop goes to iterations that each
  thread one edge.

Making that tail exact-incremental would require four things:

- domcond re-examines only the blocks dominated by an edit.
- ifconv re-examines only the diamonds an edit touched.
- round rescans only the merges an edit could have enabled.
- Each of these proven equal to the full rescan.

That is a project, not a cut. Capping the iterations would change codegen.

Tried and reverted: build `round_reuse`'s `Users` index only for def blocks
that end in `brif`. That is exact, since `contains(b, _)` is only asked for
such a `b`. The results:

- jumpthread time: 240.9 → 241.6 ms.
- Retired instructions: −20M and −1M against noise of ±30M.
- The cost is the per-argument `value_def` lookup, not the pairs.

## 3. IR-opt inline: cost model already single-walk and memoized

A live profile of the regex-automata compile at 4 kHz, summed over all
threads, puts `inline::run` at 3,155 samples (about 0.79 s CPU):

| item | samples |
|---|---:|
| `inline_call_impl` (body cloning: `clone_blocks_into` 654, `ptr_base_memo` 131) | 1,101 |
| `callee_info` (`param_uses` 124) | 331 |
| `callee_tags` (one scan, about 15 side-table lookups per op) | 257 |
| `cost_of_ref` (per site, inherent) | 257 |
| `loop_blocks` (per caller round) | 150 |
| `erase_body` | 138 |
| `callees` (post-order) | 134 |
| `ref_setup` | 120 |

Each cost-model item is one linear walk per callee or caller per run, and
each is already memoized within a run (`infos`, `tagcache`, `ref_setup`'s
map, the caller's `loop_blocks` `Option`). Nothing is quadratic, and nothing
is recomputed for an unchanged body inside a run.

Two kinds of waste remain:

- **Three walks of each body per run** (`callees`, `callee_info`,
  `callee_tags`). Merging them is worth at most about 0.05 s of CPU.
- **Recomputation across the separate inline runs** (`inline-always`,
  `inline`, `inline2`). Caching across them needs a body version to stay
  exact.

Neither was done. No decision code was touched.

## 4. MTHELP / finish_b stall: the cap, not the help granularity

This round adds **`9d0d26d7`, `PLIRON_MTHELP_FN=1` (opt-in, scheduling
only)**. While capped, the main thread takes a function job (`steal_fnjob`)
before a whole CGU stage. It still runs a stage when there is no function
job, which keeps the deadlock guard in `submit`. Output is byte-identical:
the regex-automata objects are equal with the knob on and off.

samply timeline of the driver thread (`rustc`, the thread that translates
CGUs):

| | default | `MTHELP_FN=1` |
|---|---:|---:|
| clif pipeline run on the driver thread | 164 ms | 44 ms |
| gap from first-wave translation to second wave | about 0.85 s | about 0.9 s |

With the knob, the driver thread does no whole stages, but it sits idle at
the cap for as long as before. There are rarely function jobs to steal: the
workers drain them. The second wave waits for the first CGUs to *finish*.
That wait is `PLIRON_CGU_INFLIGHT=8` itself.

Interleaved A/B, 7 rounds, load 15 to 20:

| side | wall med | CPU med | RSS med |
|---|---:|---:|---:|
| default | 2.659 s | 12.81 s | 600 MiB |
| `PLIRON_MTHELP_FN=1` | 2.672 | 12.82 | 597 |
| `PLIRON_CGU_INFLIGHT=0` (no cap) | 2.630 | 12.86 | 620 |
| stock LLVM | 1.876 | 8.87 | 533 |

On this host wall time follows total CPU. The pliron/LLVM ratio is 1.42x
on wall and 1.44x on CPU. Removing the cap entirely moves wall by −1%,
inside noise, for +20 MiB. A quiet host was not available all day: load
never stayed under 15. The knob stays opt-in for that A/B. Expect little:
even the no-cap side does not recover the 1.2 s the timeline suggested.

## Verification

- ctime-v3 inputs: 92 objects, 0 differ, both for `2bb9e946` against
  `ea17abc9` and for `223f3c21` against `2bb9e946`.
- `harness/gate.py --skip debuginfo` at `9d0d26d7`: passed, 159 jobs.
- Corpus replay with `--check` and `PLIRON_VERIFY=full` on the 1,699
  regex-automata functions: 1,455 ok, 244 inconclusive, 0 bad. That is the
  same result as round 1.
