# Incremental jump threading (`PLIRON_JT_INC`), 2026-12-25

**Status: built, measured, dropped.** The code is not in the tree: the
knobs named below (`PLIRON_JT_INC*`, `PLIRON_JT_REPAIRLAST`, and the
`PLIRON_JT_LATCHGUARD` guard) do not exist. The exact form saved nothing
on polars_core and the inexact one moved output against us ("Measured",
the end of this note). The round count is set by `round_reuse`'s repair
lock, so jumpthread's per-round support is inherent serialization, not a
deferred ceiling (`2026-12-24-endgame-accounting.md`, corrected).

The spec is `docs/history/2026-12-24-cfg-family-attrib.md` ("Why ~18x
LLVM", `PLIRON_JT_BATCH`). Summary of what it measured on polars_core:

- `jumpthread::run_rnn_cd` costs 93.7G.
- 1,315 calls run all 8 rounds, and they account for 37% of that time.
- 17,430 rounds after the first make exactly one edit (28% of the time).
- Every round pays whole-function support: the CFG and domtree, trivp,
  deadp, domcond, the nested ifconv, bypass, the round scan, and the
  NonNull seed.

`round_reuse` locks the region of each repair thread, so a chain of
threads through one region yields one edit per round.
`PLIRON_JT_BATCH` (more threading passes before cleanup) made loop nests
2x-17x deeper in a few dozen functions. A thread was taken before
`bypass`/`deadp` had collapsed the copy blocks that the previous thread
left in front of a loop.

## Design

The current loop is "up to 8 whole-function rounds". The new loop is:
one full round, then a worklist of edited regions, then one full
confirmation round.

1. **Round 1** is today's round, unchanged: every phase over the whole
   function.
2. **Region loop.** `D` is the set of blocks that the previous step
   edited: retarget sources and targets, blocks that lost parameters,
   blocks with a folded compare, blocks with a bypassed in-edge. It is
   the `jd` set of `PLIRON_JT_DIRTY`, with its predecessors and
   successors. Each micro-round runs these phases in this order:
   1. `bypass_forwarders`, limited to forwarders in `D`.
   2. Dead-parameter removal, limited to:
      - parameters whose values lost a use in the last step (the old
        args of retargeted edges, the operands of a folded compare, the
        args of bypassed edges);
      - the parameters of `D` blocks.

      A parameter is proven dead by a walk of its definition block's
      dominator subtree. When that subtree is larger than a budget, the
      parameter is kept (conservative).
   3. trivp. It is already incremental (`TrivpInc`), and the dirty
      marks come from the phases above.
   4. domcond, limited to the conditional branches in the dominator
      subtrees of `D` blocks whose terminator or edge facts changed.
   5. ifconv, limited to diamonds whose head is in `D`. A conversion
      ends the region loop and falls back to a full round, as an ifconv
      conversion already sets `jd_all` today.
   6. Threading, with `only = D` (`round_only`).

   This order is constraint (3): a region is cleaned before it is
   threaded again, which `JT_BATCH` broke. The new `D` is what these
   phases edited.
3. **Budget, not a round cap.** The region loop stops when `D` is
   empty. It also stops when the blocks it has scanned exceed `K * n`,
   with `K = PLIRON_JT_INC_BUDGET` (default 8, today's worst case), so
   no call does more scanning than it does now. A `D` larger than `n/4`
   runs as a full round instead.
4. **Confirmation round.** When `D` empties, one full round runs. It
   finds what scoping missed: a parameter alias or a dominance change
   far from `D`, the inexactness that `PLIRON_JT_DIRTY` showed (31 std
   functions changed when only the scan was scoped). If it edits
   anything, its edits seed `D` again, within the same budget. Then
   `fnn` runs as today.

A call that today runs 8 full rounds then costs about 2 full rounds plus
work proportional to its edits.

### Analyses

- **CFG.** `ControlFlowGraph::recompute_block` on the blocks a phase
  edited. This is exact and costs O(edits).
- **Domtree.** First working version: rebuild it lazily, only when a
  scoped phase asks for dominance and edges changed since the last
  build (`Cd` already tracks staleness). If `Cd::get` is still a large
  item after that, add a local recompute to the vendored Cranelift
  `DominatorTree`. That recompute would cover the subtree under the
  nearest common dominator of the changed edges' endpoints. That is
  constraint (2) in full, and it is a second step: it changes nothing in
  the output.
- **NonNull.** The existing per-block eviction (`evict`) stays. trivp
  aliasing still drops the whole set. Remapping proofs through the
  alias is a later step (fnn_keep is 7.9G).

### What changes in the output

The output changes for two reasons:

- Scoping can miss distant opportunities. The confirmation round
  recovers most of them.
- The budget replaces the 8-round cap. Functions that stop
  unconverged today can thread further.

Oracles, as specified by the coordinator:

- `clif-check codegen` on the std and clcg corpora, static and weighted
  totals, with the top movers in both directions inspected
  (`cgq.py`: totals plus best/worst functions by weighted
  instructions).
- Popular-crates exact runtime.
- The gate.

If the net weighted score moves against us, the knob stays off,
whatever the compile time. If the deeper threading (point 3) proves to
be what deepens loops, a per-call cap on micro-rounds per region is the
fallback, and so is keeping the 8-round count as the cap on full-round
equivalents.

## Milestones

1. Design: this note.
2. First working: `PLIRON_JT_INC=1` passes the gate with the knob on,
   `clif-check report --check` is clean on std and clcg, and the knob
   off is byte-identical.
3. Measured: polars_core insn:u, the std/clcg quality diff, and
   popular-crates exact runtime.

## Findings (first working version)

`PLIRON_JT_INC=1` works as designed above, with these deviations:

- Every round, region or full, counts against the 8-round cap
  (`PLIRON_JT_ROUNDS`), and the last round under the cap is full.
  Threading past the cap is what made loop nests deeper: with plain
  `PLIRON_JT_ROUNDS=9` or `16` the default build shows the same blowups
  (rustc_demangle's `print_sep_list` weighted 4.5k -> 23k at 9 rounds),
  because the extra threads change which multi-latch loops `invparam`
  and `mergechain` later split into nests. `PLIRON_JT_INC_ROUNDS`
  (default 0) adds region rounds past the cap.
- An ifconv conversion puts its blocks (head, merge, arms, the arms'
  successors) into `D` instead of forcing a full round
  (`PLIRON_JT_INC_ICFULL=1` forces it).
- `D` must also hold the candidates a lock shut out. `round_reuse`
  locks a repair thread's whole region (`locked`), so a round takes one
  repair and skips every later candidate in that region; those wait for
  the next round. Without them in `D` the region rounds miss them until
  the confirmation round (`default_read_to_end`: 42 threads into one
  block, taken in round 3 by default and in round 6 by the region loop,
  after which the cap cut the follow-up and `invparam` made three nested
  loops: weighted 3.2k -> 57k). `round_reuse` now reports every
  gate-passing block whose candidate a lock, an overlapping edit or the
  re-check refused (`PLIRON_JT_INC_BLOCKED=0` drops that).
- An early version also switched on `PLIRON_JT_LATCHGUARD` (skip a back
  edge into a header that has another latch). That guard was the whole
  of the early "saving" (clcg jumpthread -6.5%) and most of the output
  change; it is opt-in on its own again.
- The new knobs: `PLIRON_JT_INC_BUDGET` (8; total block visits under
  `8 * n`), `PLIRON_JT_INC_FRAC` (4; a region over `n/4` blocks runs a
  full round), `PLIRON_JT_INC_NNKEEP=1` (trivp keeps the NonNull proof
  set instead of dropping it; sound, but proofs a rebuild would add are
  missed, so it changes output).

Output with all of that (the knob off is byte-identical to the tree
before, std 4129 and clcg 37063 functions; with
`PLIRON_JT_INC_FRAC=100000`, every round full, also byte-identical):

| | std weighted | changed | clcg weighted | changed |
|---|---|---|---|---|
| `JT_INC=1` | 0.000% | 0 | +0.003% | 17 (3 better, 3 worse) |
| `JT_INC=1 JT_INC_BLOCKED=0` | +2.041% | 34 (8/21) | -0.330% | 192 (64/77) |

`clif-check report --check` with `PLIRON_VERIFY=full`: identical
counts to the knob off (std 3661 ok / 468 inconclusive, clcg 33615 /
3448).

Compile time, local clcg (`clif-check bench`, retired instructions of
the whole run): `JT_INC=1` 544.69G / 544.58G -> 543.95G / 544.00G
(-0.12%; jumpthread is about 9% of the run, so about -1.3% of it).
`JT_INC_BLOCKED=0`: jumpthread 4.0 s -> 3.6..3.7 s.

Why so little: on clcg, after round 0, the rounds that run full under
`JT_INC=1` are almost all "region over `n/4`" (14,845 of about 16,800
rounds), because a single repair's lock region covers most of a loop
and every candidate in it is blocked. Region rounds over larger regions
are no cheaper than full rounds (`JT_INC_FRAC=2` and `=1` cost more:
the support phases' scoped forms do per-block dominator-subtree work,
and more rounds run). The polars_core trace of the default
(`clif-check bench` on its 28,639-function corpus, one thread): the
round loop is 14.7 s; round 0 is 37% of it; rounds after the first
with at most one edit are 44% (6.4 s, 39,413 rounds); the 1,315 calls
that reach the cap are 5.5 s. Those single-edit rounds are the ceiling
this design assumed it could make region-sized; with the lock-blocked
candidates in `D` they are not region-sized.

`PLIRON_JT_REPAIRLAST=1` (measured, held): `round_reuse` defers
repair candidates to a second pass so the plain threads go first (the
42 threads above in round 1 instead of round 3). clcg weighted +0.020%
(257 functions, 105 better / 113 worse), jumpthread 4.0 s -> 4.3..4.5 s:
fewer threads per later round, more rounds.

## Measured

polars_core insn:u (big-vps, two runs each, same build per pair; the
two builds differ by about 18G with the same output hash, so compare
within a pair only):

| | knob off | knob on | |
|---|---|---|---|
| `JT_INC=1` | 1754.25G / 1754.18G | 1754.30G / 1754.27G | +0.07G |
| `JT_INC=1 JT_INC_BLOCKED=0` | 1772.54G / 1771.46G | 1768.61G / 1767.11G | -4.1G (-0.23%) |

Output on the polars_core corpus (28,639 functions, `clif-check
codegen`): `JT_INC=1` 11 functions change, static +0.002%, weighted
+0.032% (2 better, 8 worse); `JT_INC_BLOCKED=0` 645 change, static
-0.047%, weighted +0.025% (269 better, 312 worse).

The gate passes with the knob off and with `PLIRON_JT_INC=1`.

Verdict against the coordinator's criteria: the exact form saves
nothing; the inexact form saves 4G (against a ceiling of about 55G) and
its weighted output is against us on two of three corpora (std +2.04%,
polars +0.025%; clcg -0.33%). Dropped: code with no path to a default.
The latch guard (-6.5% jumpthread time on clcg for a weighted-output
regression) is not to be pursued: it trades runtime quality for compile
time. The serialisation that
makes jump threading take eight rounds is `round_reuse`'s repair lock,
not the support phases: a cheaper round structure has to let several
repairs in one loop land per round, which is a change to what is
threaded, not to how often the cleanups run.
