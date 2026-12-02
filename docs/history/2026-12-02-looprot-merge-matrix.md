# 2026-12-02: looprot latch-merge — full matrix, five refuted refinements, flip decision evidence

`PLIRON_LOOPROT_MERGE` (scan-shape-gated multi-latch merge, committed opt-in at
6fdff053) was measured same-method across all eight x64 held-out programs
(valgrind exact instruction counts, stdout-verified, repeatable). Full
experiment log: target/lrmerge2-report.md + target/lrmerge3-report.md (the
latter has every number and the mechanism chain). Experiment patches preserved
in target/rotate-first.patch and target/counting-guard.patch.

## The matrix (def = merge off, sel = scan-gate merge-first)

| program | def | sel | sel−def |
|---|---|---|---|
| blake3-scalar | 17,796,654 | 17,797,071 | +417 |
| blind-sig | 40,787,208 | 40,712,743 | −74,465 |
| pulldown-cmark | 56,146,668 | 56,123,497 | −23,171 |
| regex | 48,554,388 | 48,554,972 | +584 |
| rust-compression | 43,890,488 | 43,903,677 | +13,189 |
| rust-html-rewriter | 67,119,252 | 66,888,912 | −230,340 |
| rust-json | 64,824,626 | 64,819,467 | −5,159 |
| rust-protobuf | 77,626,202 | 77,603,006 | −23,196 |

Net −342k across the portfolio; compression +13k (0.03%) the only real
regression. Cross-generation exact-count drift measured at ±3.5k (same
semantics, different backend builds), so sub-5k deltas need same-generation
controls; the html win was re-verified with a freshly built backend at the
current tree (66,894,301).

## Five refinement hypotheses, all refuted

1. Liveout-cost guard on the merge path — never fires in compression (no-op).
2. Uniform-step ("trivial merge") filter — never fires on the regression loops:
   they carry a divergent DATA slot, so they pass any carriage-uniformity check.
3. Rotate-first reorder (rotation attempted before merge, merge+retry on
   rotation failure) — compression regression cut 60% (+13.2k → +5.6k) BUT the
   html −230k and protobuf −23k wins are forfeited wholesale: loops rotation
   can already handle multi-latch still benefit from merging downstream.
   Net-negative direction; dropped.
4. Counting-latch guard v1 (refuse merge when latch brifs read countable) —
   structurally impossible: at looprot time the arms are plain `jump h`
   latches, the exit test is duplicated into them only by later passes.
5. Counting-latch guard v2 (countedness read from the header test, punroll's
   own `latch_count`) — fires, but same-generation measurement shows firing
   HURTS everywhere: compression +26k worse, html +122k worse than unguarded
   scan-gate. In compression the counted-loop merges are NET-POSITIVE; the
   +13k regression comes from the SAME divergent-carriage shape class that
   wins everywhere else. The harm and the win are inseparable by shape —
   they differ only in downstream context.

## Decision evidence

No refinement improves on committed scan-gate. The merge stays opt-in;
the flip-to-default decision is a judgment call on this evidence:
net −342k portfolio-wide with one intrinsic +13k compression regression
that five discrimination attempts could not separate from the win shape.
