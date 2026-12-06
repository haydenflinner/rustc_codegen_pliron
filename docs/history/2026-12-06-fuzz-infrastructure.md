# Fuzzing infrastructure inventory and restart (2026-12-06)

## Generator

The rustlantis checkout at `/Users/wow/code/purerust/rustlantis` is usable.
It builds with the pinned `nightly-2026-10-22` (`RUSTC_WRAPPER= cargo
+nightly-2026-10-22 build --release`); the checkout still carries the
uncommitted removal of `#![feature(box_patterns)]` in `mir/src/lib.rs` noted
on 2026-11-28. `cargo check --offline` does not work on this machine because
the cargo cache lacks `bitflags v2.8.0`; the online check/build succeeds with
warnings only.

`target/release/generate` is fast and deterministic: seed 0 is 299,323 bytes
in about 0.09 s. The generated program compiles and runs under stock
`nightly-2026-10-22`; the same program compiled with the current pliron dylib
printed the same hash (`8023546333541296441`). Six cached seeds (0, 1, 538,
12309, 20000) generate byte-identical source today; high seeds such as 123999
differ because the generator gained the SLP-bait shapes on 2026-11-28.

## What the in-repo harness has

- `harness/run.py --suite fuzz` is the rustlantis differential suite. For each
  seed it writes `target/harness/fuzz/<seed>/p.rs`, compiles and runs stock
  and pliron at `-O0` and `-O`, and compares exit code plus stdout. It keeps
  the seed directory only for a real failure unless `PLIRON_FUZZ_KEEP=1`.
- `harness/gate.py::FUZZ_REGRESS` has 39 seeds that previously exposed real
  bugs. `harness/quick.py` replays those first and then a rolling window of
  fresh seeds (`target/quick/state.json`; the main checkout was at
  `fuzz_next=23260`).
- The stock half of a seed is cached in `target/harness/fuzz-stock`.
  `run.py`'s result file is overwritten per invocation, and `parity.py`
  counts the fuzz input only when that one file has at least 100 seed rows.
- `--matrix` still uses the fixed legacy `MATRIX_PASSES` list in `run.py`.
  It covers some important steps (`JUMPTHREAD`, `LICM`, `VEC`, `SLP`, ...)
  but is not the dynamically discovered 245-knob surface of
  `harness/offswitch.py`.
- `harness/rafuzz.py` is independent regalloc fuzzing: `tools/rafuzz`
  generates random regalloc2 functions, while its CLIF leg replays recorded
  corpora under `PLIRON_RA_CHECK`/`PLIRON_RELOADPRE_CHECK`. It has `quick`
  and persistent `loop` modes; it does not need rustlantis.
- `tests/wasm/fuzz.sh` generates random wasm loop kernels with
  `tests/wasm/fuzz/gen.py`, builds them with pliron and stock wasm32, and
  compares results/memory in node. wasm32 and node v26.12.1 are installed.
  This leg was inventoried but not smoke-tested in phase 1 because the
  machine was already under a heavy build load and disk was at 96-97%.
- `harness/pgofuzz.py` fuzzes generate/run/use for PGO, but assumes the
  rustlantis checkout is a sibling of the repo root and requires a release
  backend plus `target/heldout/pgo/rt` and `tools/pliron-prof`. Those paths
  are not directly usable from this Orca worktree without adaptation.
- The main checkout has 14 kept seed dirs under `target/harness/fuzz` from
  2026-11-24. Several contain only stock binaries or stop part-way through a
  pliron compile, so they look like interrupted/OOM-era artifacts rather than
  triaged failures. Their `p.rs` files do not match the current generator
  for those seed numbers. They are candidates for explicit replay-then-prune,
  not evidence by themselves.

## Stock-cache problem and repair

The old cache stored the whole generated source (`~300 KiB`) in every JSON
file and keyed validity on generator size+mtime plus rustc. The main cache
had 5,833 files and about 1.8 GB. Rebuilding the same generator invalidated
all of it; worse, entries made before the SLP generator change are
permanently stale but indistinguishable without regenerating the seed.

`harness/run.py` now uses a compact v2 cache entry: regenerate the source
(always cheap), validate it by content hash, and store only the rustc key,
source hash, and the two stock outcomes. Legacy v1 entries are accepted only
when their embedded source is byte-identical to today's generated source and
are rewritten compactly when touched.

Smoke results with the current backend snapshot:

- seed 0: pass; legacy cache hit, 312,681 -> 184 bytes, 4.03 s total.
- seed 130000: pass; cold stock+pliron run, 8.08 s, wrote a 184-byte cache.
- seed 123999: pass; stale pre-SLP cache entry was regenerated and replaced,
  7.16 s.
- all 39 `FUZZ_REGRESS` seeds: pass in 77.48 s with
  `PLIRON_FUZZ_JOBS=4` on a heavily loaded machine; this also migrated the
  touched legacy cache entries to v2.

The shared cache still occupies about 1.8 GB until entries are touched or a
bulk compaction pass runs. Disk during the inventory was 34-42 GB free
(96-97% full), so bulk compaction is worthwhile but should be done when no
other lane is reading the cache.

## Backend snapshot used here

The perf lane had just rebuilt the shared debug backend at `f9a41ebd` (plus
a docs-only local commit in that lane, no code difference). This lane copies
that dylib to `target/fuzzprof/librustc_codegen_pliron.dylib` and runs with
`PLIRON_PROFILE=fuzzprof`, so later perf rebuilds cannot change a fuzz run
mid-stream. `tools/pliron-wasm-ld` was copied the same way for the wasm leg.
