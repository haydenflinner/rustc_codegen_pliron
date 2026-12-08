# CMP exact-CPU attribution: frozen follow-up state, 2026-12-08

This note preserves the state of the dead `plperf` worktree before the
worktree was retired. It is a handoff note, not a finished compile-time
result.

## What the frozen source edit was

After `9b8bb569 Attribute the compile-time regression` was committed, the
worker began the "exact CPU attribution inside the pipeline" next step named
in `2026-12-07-cmp-attribution.md`. The frozen edit, now committed on the
`plperf` branch as `02b2d562 Add thread-CPU pipeline timing probe`, is small
and coherent observability instrumentation:

- `pliron-cfg` gains `thread_cpu_time()`, a measurement-only
  `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` wrapper for macOS and Linux, and
  `step_cpu_timing_on()` for presence of `PLIRON_TIMING_CPU`.
- `pliron-clif-opt`'s `run_step` uses per-thread CPU timestamps instead of
  `Instant` when `PLIRON_TIMING_CPU` is present. When both timing knobs are
  set, the CPU value is the value accumulated into `Stats::timing`.
- `harness/backend_path.py` treats `PLIRON_TIMING_CPU` as reporting-only, so
  it does not force a different keyed backend copy.

The edit does not change default compilation: no timer is read unless the
reporting knob is present. It is branch-only instrumentation and was not
merged to main.

## Validation state at the freeze point

The lane's own logs show only compilation, not measurement:

- `target/cpu-timing-check.log` and `target/cpu-timing-check2.log` are cargo
  check/build logs ending in a successful dev-profile build;
- `target/build-cputime.log` ends in a successful release build at
  2026-12-07 13:05 local time;
- no root-level measurement artifact in the frozen `target/` is newer than
  that release build.

Thus the dead worker had not run the new probe on syn, regex-syntax, or the
kernels. There are no exact per-pass CPU attribution measurements to harvest
from the freeze; the next lane still needs to produce them.

A post-freeze smoke check of the preserved branch on the same host did run
`PLIRON_TIMING=1 PLIRON_TIMING_CPU=1` while compiling `bench/wasm/lib.rs`
with the frozen release dylib. The compile succeeded and emitted nonzero
per-step `timing` rows, so the probe is at least callable on macOS. That
smoke check is not a validation of attribution quality.

## Known limitations before resuming

- Only CLIF pipeline steps use the thread CPU clock. `*pipeline*`,
  `*compile*`, Cranelift `emit:*` rows, pliron-IR optimization, lowering,
  and rustc-side serial work remain wall-clock or outside this accounting.
- The printed rows still use the existing `timing` namespace and do not say
  whether a row is CPU or wall time. A run must record the knob setting
  alongside the log.
- The hand-written FFI uses two `i64` words for `timespec`. That matches the
  64-bit macOS/Linux hosts used by the lane, but it is not a portable
  `libc::timespec` binding and has no Windows implementation.
- Shape-gated step skips are included in the per-step CPU accounting because
  the timestamp is taken before the skip. That matches the old wall-clock
  probe's accounting shape, but a consumer should know that "jumpthread" can
  include the cost of deciding not to run jumpthread.
- No unit test or gate stanza covers the probe. It is measurement-only, so
  this does not block branch preservation, but mainline quality would need a
  small smoke assertion and a portability decision.

## Harvested measurement artifacts

The measurement artifacts behind the committed 2026-12-07 attribution note
lived only in ignored `target/` files. They have been copied into
`docs/history/2026-12-07-cmp-attribution-artifacts/` before wiping the
worktree. The directory contains:

- the scratch drivers `cmp_ablate.py` and `time_input.py`;
- the variant matrices (`cmpvariants.json`, `cmpgroupvars.json`,
  `cmpeffvars.json`, `cmpenvgroups.json`, `cmpfocusvars.json`,
  `cmpravars.json`);
- per-round end-to-end CPU/wall rows for the base inputs, one-knob ablation,
  group ablation, focused all3/raold comparison, explicit-pipeline probes,
  and regalloc feature ablation;
- the old/new effective pipeline listings;
- six `PLIRON_TIMING=1` wall-clock pass-shape logs and their `.meta` files;
- `gate-cmpattribution.log`, the green pre-instrumentation gate log.

These are evidence artifacts, not polished harness inputs. In particular,
the explicit-pipeline rows were already rejected as evidence because an
explicit `PLIRON_PIPELINE` appends `Gate::Always` steps at the end rather
than preserving their baked positions. The regalloc rows include visible
machine-contention rounds; use the committed attribution note's medians and
confidence labels, not any single raw row.

## Resume/restart decision

The CMP lane can resume from the branch rather than restart if exact CLIF
per-pass CPU attribution is still the next question: the probe is committed,
compiled, and narrowly scoped. It should nevertheless treat the first real
syn/regex run as new measurement, because the frozen worker never reached
that step. If the question broadens to whole-backend CPU attribution, the
instrumentation is only a starting point; IR-opt, Cranelift emission, and
rustc-side serial phases still need separate CPU accounting.
