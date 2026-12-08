# Compile-time regression attribution, 2026-12-07

This is the follow-up to `2026-12-07-quiet-parity.md`, which established
that CMP really regressed from the 2026-11-16 backend (about 0.926-0.930
against LLVM then, 0.985-1.010 now). The question here was not whether
the regression exists, but which layer owns it.

## Method

The 11-16 backend was checked out in `target/cmp-old` at `d9d2fa98` and
built as a release dylib. Current and old backends were then run on the
same rustc inputs through `harness/ctime.py`'s input table. The timing
driver used `os.wait4`, so the CPU numbers below are child user+system
time, not wall time and not pass-time instrumentation. Measurements were
interleaved where the matrix allowed it; the machine was daytime
contended, so single wall-clock rows were ignored.

Two kinds of evidence were collected:

1. end-to-end child CPU time for a whole rustc invocation;
2. `PLIRON_TIMING=1` per-step times. Those are wall durations summed
   over parallel CGU workers, include contention/instrumentation noise,
   and can exceed end-to-end CPU in individual rows. They are useful for
   the shape of the cost, not as exact CPU accounting.

## End-to-end CPU regression

Median child CPU time, same input and same machine:

| input | 11-16 backend | current backend | delta |
|---|---:|---:|---:|
| syn | 11.834 s | 15.920 s | **+4.086 s / +35%** |
| regex-syntax | 4.285 s | 5.724 s | **+1.439 s / +34%** |
| kernels-wasm | 0.652 s | 0.735 s | **+0.083 s / +13%** |

The small wasm input is short and noisy, and this experiment does not
support the earlier serial-phase hypothesis. It also has little parallel
work with which to hide added CPU behind wall time.

## Broad ablation result

No single post-11-16 optimization knob explains the regression. The
first one-knob matrix on syn moved end-to-end CPU by at most a few
tenths of a second per knob, within the measurement spread.

A broader experiment disabled the post-11-16 default-on optimization
set in three groups:

- `clifoff`: newly default-on CLIF-pipeline gates found in
  `pliron-clif-opt/src/pipeline.rs`, plus the numeric CLIF features
  (`IVSR=0`, `UNROLL2_BUNROLL=0`, `VECSLOTFWD=0`, `PADJUMP=0`,
  `SWITCH_PRETEST=0`);
- `iroff`: newly default-on pliron-IR gates plus the numeric IR changes
  (`SROA_MWCW=0`, `SROA_FRAGCOPY_OUT=0`, the inline-cost/hot-warm knobs
  off);
- `raold`: the post-11-16 regalloc features off or at their old strength
  (`RA2_REGION=0`, `RA2_USESPLIT=0`, `RA2_POSTOPT=0`,
  `RA2_MAXSPLITS=1`).

The focused four-round syn result was:

| variant | median CPU | saving vs base |
|---|---:|---:|
| current base | 16.000 s | - |
| `raold` | 15.501 s | **~0.50 s** |
| all three groups off | 14.487 s | **~1.51 s** |

So the whole broad post-11-16 optimization surface accounts for only
about a third of syn's +4.1 s CPU delta. Regalloc is a real term, but at
roughly half a second it is not the regression by itself. The remaining
roughly 2.5 s is in changes to already-enabled passes, pass ordering and
the IR/CLIF shapes those passes hand one another, not in one flip that
can simply be reverted.

A preliminary experiment using `PLIRON_PIPELINE` explicitly was
discarded: explicit pipeline selection appends `Gate::Always` steps at
the end rather than preserving their baked positions, so it does not
faithfully emulate either the old or the new default pipeline. The
numbers above use only real env gates.

## Pass-level shape of the cost

`PLIRON_TIMING=1` shows the regression is broad, with the largest
CLIF-pipeline deltas in already-existing passes:

| step | syn old -> new | regex-syntax old -> new |
|---|---:|---:|
| jumpthread | +790.9 ms | +362.4 ms |
| ifconv2 | +353.7 ms | |
| loadfwd | +333.7 ms | +141.2 ms |
| scopedfwd (newly default) | +321.6 ms | +203.6 ms |
| edgespec | +311.5 ms | |
| vrp | +255.7 ms | |
| egraph | +253.1 ms | |
| mergechain | +231.4 ms | +72.6 ms |
| tailmergep | +229.5 ms | +76.2 ms |
| sameargs2 | +209.2 ms | +113.0 ms |
| slp | | +107.6 ms |
| licm2 / licm3 | | +103.6 / +102.7 ms |
| loopdel / tailmerge | | +89.3 / +72.1 ms |

The backend-emission side of the same logs points at register allocation
as the largest single emission row (`emit:Register allocation` +1.42 s
on syn and +0.45 s on regex-syntax), with CFG/domtree/vcode emission also
up. Those rows are inflated by parallel-wall accounting, but the sign and
ordering agree with the end-to-end `raold` ablation: regalloc is a real
cost, not the whole cost.

Newly-active passes are visible but do not explain the total either.
Their direct summed instrumentation cost is about 1.3 s on syn and 0.44
s on regex-syntax; `scopedfwd` is the largest at roughly 0.32/0.20 s.
Even accepting those wall numbers at face value, most of the pipeline
delta is growth inside passes that already ran on 11-16.

## Attribution map

The regression decomposes approximately as follows for syn, using the
more reliable end-to-end CPU measurements:

| layer | CPU share of the +4.1 s regression | confidence |
|---|---:|---|
| post-11-16 CLIF/IR default-on optimization surface, excluding regalloc | ~1.0 s | medium: broad group ablation |
| post-11-16 regalloc changes | ~0.5 s | medium: repeated `raold` ablation, but features interact with input shape |
| existing-pass implementation growth, pass ordering, and changed IR/CLIF shape | ~2.5 s | high as a residual, low as a per-pass split |

For regex-syntax the total regression is smaller (+1.44 s CPU) but the
same shape appears: no single knob, a visible regalloc term, and broad
growth in existing control-flow/memory/loop passes.

## Interpretation and next lane

This is not a one-knob regression. In particular, `PLIRON_IVSR=2` was a
reasonable suspect because it performs scratch compiles, but disabling it
did not move end-to-end CPU materially; it is not the main term.

The right next lane is structural compile-time work rather than a revert:

1. build exact CPU attribution inside the pipeline (the present
   `PLIRON_TIMING` rows are parallel wall time), ideally per step and per
   analysis recomputation;
2. attack the biggest repeated existing-pass costs (`jumpthread`,
   `loadfwd`/`scopedfwd`, `vrp`, `mergechain`/`tailmergep`) through
   cached-analysis reuse and shape-gated early exit, not by losing the
   runtime wins;
3. separately profile regalloc2's post-11-16 work (`REGION`, `USESPLIT`,
   `POSTOPT`, multi-splitting), because the feature knobs interact and
   single-knob CPU measurements were noisy;
4. keep the broad-ablation matrix as a control: a real compile-time fix
   should reduce current-base CPU without simply returning generated
   code toward the slower 11-16 shape.

Raw measurement artifacts were harvested from the retired working tree into
`docs/history/2026-12-07-cmp-attribution-artifacts/`; the scratch old checkout
was `target/cmp-old` there and is not preserved. The frozen exact-CPU
follow-up state is in `2026-12-08-cmp-cpu-attribution-freeze.md`.
