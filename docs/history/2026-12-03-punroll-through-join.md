# 2026-12-03 — punroll through merged joins: implemented, measured, premise refuted

Follow-up to `2026-12-02-looprot-merge-matrix.md` (looprot-merge net
−342k portfolio, rust-compression +13k the one regression). The hope was
that compression's cost was punroll's unrolling blindness: after merge,
the rotated latch test reads the merged join's block params instead of
the header's, so `latch_count`'s loop-invariance check on the bound fails
and scan loops stay rolled. `2026-12-02` class evidence supported it
(rolled scan pays per-element test/branch).

## What landed

`resolve_join_value` in `pliron-clif-opt/src/punroll.rs`: resolves a value
through in-body single-valued joins — a param of an in-body block whose
every pred edge binds the same value resolves to that value, recursively,
fuel-capped, header params terminal. Wired into `latch_count`'s bound
invariance check (bound and backedge args), gated by
`PLIRON_PUNROLL_JOIN` (**default-OFF, not in DEFAULT_ON**). Regression
tests in `pliron-clif-opt/tests/punroll_join.rs` (red/green verified).
Corpus replay clean; JOIN=1 alone without merge is a bit-for-bit no-op on
both corpora (resolution is the identity absent merge shapes).

## The measurement inverts the premise

x64 callgrind exact counts (same-generation keyed backend, stdout-verified):

| program | merge off | merge on | merge+JOIN fix |
|---|---|---|---|
| rust-compression | 44,056,175 | 44,066,265 | 44,093,013 |
| rust-html-rewriter | 67,426,181 | 67,157,220 | 67,157,220 |

The fix fires exactly where intended — corpus diff: only 7 functions
change, all brotli scan loops (3× BrotliHistogramCombine, 4×
BrotliPopulationCost), so html and every other program are bit-for-bit
unaffected. But on compression the fix is **+26.7k WORSE than merge
alone**, not better.

Per-instruction class decomposition on the hot function
(BrotliHistogramCombine: def 1,892,777 / sel 1,902,717 / fix 1,931,680
executed instructions):

- sel−def: `add +3,657, jcc +3,021, cmp +2,955` — the rolled scan pays
  per-element test/branch. The merge regression IS unrolling blindness.
- fix−sel: **`mov +38,076`** while `jcc −3,021, cmp −2,955, add −4,098` —
  the unroll fires and recovers exactly the test/branch savings (fix's
  cmp/jcc are back at def levels), but the savings drown in register
  moves: the merged join's parallel-move threading, cloned through the
  unrolled copies, is the same rotation cost class as the aarch64 walk
  documented in looprot.rs. Over-fire is dead as a hypothesis: merge-off
  and merge-on inputs unroll the same loops to the same width (6→19
  needle-compares in the zopfli shape both ways).

## Consequences

1. Compression's merge regression is NOT recoverable by teaching punroll
   to see through joins. The rotation cost of the merged join is
   intrinsic to the merge shape on register-poor x64 and dominates the
   unrolling blindness it causes.
2. The looprot-merge flip decision therefore stands on the portfolio
   balance as measured in `2026-12-02-looprot-merge-matrix.md` — the
   compression +13k must be accepted as a cost or merge stays off; no
   punroll-side repair is coming.
3. Possible future direction (not attempted): threading pass-through
   joins inside punroll's clone loop so carried values chain
   copy-to-copy without the join hop. Uncertain payoff — the rolled
   remainder already shows rotation in both merge shapes.

`PLIRON_PUNROLL_JOIN` stays default-off as measurement infrastructure.
