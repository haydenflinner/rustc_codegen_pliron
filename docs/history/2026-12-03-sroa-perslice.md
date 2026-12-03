# 2026-12-03 — sroa per-slice passthrough discrimination (PLIRON_SROA_PERSLICE, opt-in)

Commit e27943df. Full measurement narrative: `target/perslice-report.md` (untracked).

## What landed

`pliron-ir-opt/src/sroa.rs` `split()`: with `PLIRON_SROA_PERSLICE=1` (opt-in,
default OFF, not in DEFAULT_ON — orchestrator flips), slices of a split alloca
are classified individually. A slice stays memory-resident in ONE shared span
alloca (contiguity keeps reconstitution copies copypair-vectorizable; the span
is escape_copies-protected against re-splitting) when ALL hold:

- unpinned, not bad (pin/sync machinery untouched);
- every overlapping direct load exactly covers it and the result's uses are
  all store-VALUE operands (`llvm.store` operand 0 is the value, 1 the ptr);
- every overlapping direct store exactly covers it (subint store = RMW = computation);
- accesses span more than one block (same-block write→read is SSA's home turf);
- not hot: no overlapping access at effective loop depth > 0, where
  `PLIRON_SROA_PERSLICE_IPO` (default on) folds `ipoheat` entry heat into the
  depth (`=0` is the raw-depth control);
- written at least once (never-written = undef bytes, free in SSA);
- threaded: NOT a single write dominating every read (constructor shape
  promotes — provably thread-free).

All-slices-passthrough refuses the split entirely (copy expansion for zero
promoted slices is pure static loss). Composition: pinwhole/movewhole/fragcopy
refuse before any of this runs; discrimination only refines actual splits.

## Numbers (fast dylib)

- syn .text 1,056,996 → 1,053,924 = **-3,072 B (-0.29%)**; regex-syntax -48 B
- mov-xzr: syn 4938→4377, regex-syntax 1687→1533
- pop_group* instantiations: 1,735 → 1,664 instructions (-4.1%), spill traffic down
- parser-stress exact instructions, reps=2000 ×5 interleaved 3-way:
  off med 1351.87 / min 1344.73 | raw-depth med 1353.97 / min 1352.17 (+0.55%) |
  ipoheat med 1351.11 (-0.06%) / min 1346.13 (+0.10%) — IPO guard is the
  difference between speed-neutral and a real regression. Confirms the
  interprocedural-heat theory: hot loop-free constructor callees (invoked once
  per parse character) are exactly the documented movewhole2 residual.

## Validation

- cargo test -p pliron-ir-opt sroa: 13/13 (incl. new perslice tests; control =
  knob off promotes all 4 slices)
- test.sh key stanzas with knob on: PASS; fuzz 39 regression + 10 fresh seeds
  with knob on: 49/49 PASS
- gate.py: green (incl. new `optin:sroa` stanza with `PLIRON_SROA_PERSLICE=1`)

## Infrastructure note: earlyoom flake bit hard

Machine at load 27-38 (many agents). earlyoom (`--prefer ^rustc...`) SIGTERMs
compiles mid-build: quick.py fuzz "compile-error" on seed18889 and a dozen gate
jobs (optin:std, cmp3, poison:pgo, corpus:std, fuzzreg) all failed with empty
stderr / `Terminated: 15`. Every one passed on retry; seed18889 manually
compiles in 4.5 s at 403 MB RSS and its output matches stock. When a fuzz or
gate compile-error has empty/garbage stderr and `(stock ran)`, check for
SIGTERM before believing it.

## Honest limitations (documented in the report)

- CGU-local IPO heat only — cross-CGU hot constructors are invisible to fnheat.
- Span holes from interleaved computed slices can break copypair vectorization runs.
- Never-written slices promote unconditionally (undef materializes free when no
  merge intervenes), but cranelift-frontend's conservative construction DOES
  thread undefs through merges — so memory can genuinely win for part of that
  population. Chose safety; possibly sacrificing some of the pop_group win.
- regex-syntax byte win is small (-48) because pop_group's span object still
  occupies stack; the win there is dynamic-traffic-shaped. syn carries the bytes.

Next step is the orchestrator's: flip DEFAULT_ON once satisfied, watch parity.
