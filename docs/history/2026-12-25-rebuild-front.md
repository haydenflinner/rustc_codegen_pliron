# The rebuild front: identical rebuilds hit, the compile tier, an incremental hang

2026-12-25. Follows `2026-12-25-rg-smallfn-attrib.md` §5, which found that
an unchanged rg rebuilt on a warm step cache was 1.40x stock: the IR passes
(43.5G) and the Cranelift compile (16.8G) were never cached, and about 100
to 200 large generic functions missed the pipe tier on every rebuild.

Short answers:

- **The misses were a determinism defect in a cache key.** The output was
  never affected.
  - `MemFlagsSet`'s reverse index is a `std` `HashMap`, and it serialized
    in a per-process random order.
  - Fixed in `f0782eb1`.
  - A warm identical rebuild of rg is now 1.12x stock on Linux (was
    1.40x).
- **The compile tier** (`PLIRON_CODECACHE=1`, opt-in, `a8297021`) replays a
  function's Cranelift compile.
  - With it, a warm identical rebuild is **0.92x stock** (Linux) and 0.65x
    (macOS).
  - A one-line edit to rg's `search` compiles one function out of 2,767.
  - The objects match a cold build of the edited source.
- **Incremental builds hung.** `-Cincremental` with optimization deadlocked
  the CGU pool as soon as rustc reused a CGU.
  - A reused object could also keep cross-CGU facts about a callee that
    had changed since.
  - Incremental builds now stay out of the xfacts merge (correctness
    guard, stanza `incrxfacts`).
- **What a warm rebuild still pays is the IR passes**, 43.5 of about 62G
  (macOS). A CGU-level memo is the design that fits the pipeline as it is.
  - It is exact by construction if its key is complete.
  - Design below; built as `PLIRON_CGUCACHE=1` (`2026-12-25-cgu-tier.md`).

## 1. Why the large copies missed on every identical rebuild

The pipe tier keys a function on `stencil_hash`, a postcard serialization
of the whole `FunctionStencil`.
- `KEYDBG` dumps of two identical compiles showed the misses always in
  that component.
  - Never in the FnJob fact maps (`fnh`).
  - Every `Hash`-derived part was equal: stencil, srclocs, user external
    names, `derived`.
- The difference was in the serialized bytes of `dfg.memflags`.
  - `MemFlagsSet` keeps an ordered `PrimaryMap` of flag sets plus
    `dedupe_map`, a `std::collections::HashMap` (`RandomState`) that
    indexes it.
  - The derived `Serialize` wrote both. The map came out in iteration
    order, which differs in every process.
  - `Hash` and `PartialEq` skip the map, so nothing else noticed.
  - `AliasRegionSet` has the same shape.
- A function with one distinct memory flag set serializes the same way
  every time. One with two or more almost never does.
  - On rg: about 125 to 134 of 2,767 functions, the large `grep_searcher`
    `Core<..>` and `glue::MultiLine` copies.
  - Misses per run fell 134 -> 64 -> 39 -> 12 over repeated builds, as the
    variant lists filled with the orders already seen.
  - That is the "falls with each identical build" pattern of the census.
- The fix (vendored `ir/memflags.rs`, unconditional) serializes the ordered
  map alone and rebuilds the index on read.
  - Later entries replace earlier ones, as `insert` leaves it.
  - Test `pliron-clif-opt/tests/memflags_canonical.rs`: 256 equal sets
    built in different orders give equal bytes, and the index is rebuilt.
    It fails without the fix.
  - Upstream's `incremental-cache` keys have the same dependence.
- Same commit: `PLIRON_TRACE_FILE` (and `PLIRON_MCLOGFN`,
  `PLIRON_CACHE_DBGFN`) were recorded reads.
  - A traced build never shared entries with an untraced one, so a trace
    turned a warm rebuild cold.
  - They are unrecorded now (`pliron_cfg::unrecorded`).

**The 4-byte `.text` item** (`docs/determinism.md`, polars, 2026-12-23) is
not this. Map order here changed keys and hit rates, never bytes: every
build in this note produced one object hash per source. That item stays
open.

## 2. The compile tier (`PLIRON_CODECACHE=1`)

`pliron_clif_opt::codecache`, `$PLIRON_CACHE_DIR/code/`. Its module doc is
the reference. In brief:

**What a hit replays:**
- the `CompiledCode` (machine code, relocations, unwind and frame
  information);
- the FASTCC set of registers the function writes (vendored
  `pliron_fastcc_written_peek`/`_replay`), which later callers in the CGU
  read;
- `-g` slot variables.

**When a hit happens.** Every one of these must equal the stored compile's:
- the final CLIF: full stencil, name, external names by raw index,
  `base_srcloc`;
- the ISA, its flags and ISA flags;
- every `PLIRON_*` variable, except the caches' own and pure reporting
  (`codecache::IGNORED`);
- the thread state `compile_job` sets: vector move width, target features,
  x64, wide vector return, disassembly, `-g`, the div64/div32 keep flags,
  FASTCC on, the CGU's FASTCC callee table;
- both build ids:
  - `PLIRON_BUILD_ID` covers pliron-clif-opt, vendored Cranelift and the
    rest of its dependency graph;
  - `PLIRON_LOWER_BUILD_ID`, new in `pliron-clif-lower/build.rs`, covers
    pliron-clif-lower and vendored regalloc2, which the first id does not.

**What turns it off:**
- tracing, remarks and checkers;
- any knob whose name says reporting (`_DEBUG`, `_STATS`, ...;
  `codecache::bypassed`);
- `@file` knob values;
- `PLIRON_OPT_BISECT`.

**Disk format.** One postcard `Entry` a file, written as tmp then rename.
- It shares the step cache's LRU eviction, and a hit touches its file.
- It is stable within one backend build only. The build ids are in the
  key, so a rebuilt backend starts cold and never misreads an old file.

**The oracle.** `PLIRON_CODECACHE_CHECK=1` compiles on every hit and
panics if the entry differs.
- Stanza `codecache` builds off, cold, warm (which must replay
  everything) and check, with and without `-g`.
- All objects must be byte-identical.

### Numbers (rg crate, objects only)

macOS aarch64, instructions retired (kernel included):

| build | instructions | x stock |
|---|---|---|
| stock | 94.65G | |
| cold, tier off | 160.4G (4 runs, 159.7-160.8) | 1.69x |
| cold, `CODECACHE=1` | 166.1G | 1.75x |
| warm, tier off, before `f0782eb1` | 95.7G | 1.01x |
| warm, tier off | 79.1G | 0.84x |
| warm, `CODECACHE=1`, before `f0782eb1` | 93.3G | 0.99x |
| warm, `CODECACHE=1` | 61.4-63.3G | **0.65x** |
| warm after a one-line edit to `rg::search` | 63.2G | 0.67x |

All runs of one source give one object hash (`a7176d274234e074`; the
edited source `712c8d69bc6ed8ff`, the same cold and warm).

Linux x86-64 (big-vps, release backend at `a8297021`, full rlib, insn:u):

| build | insn:u | insn:k | x stock |
|---|---|---|---|
| stock | 73.82G | 1.60G | |
| cold, tier off | 180.42G | 7.19G | 2.444x |
| cold, `CODECACHE=1` | 182.44G | 8.19G | 2.471x |
| warm, tier off | 82.52G | 4.55G | **1.118x** (was 1.395x) |
| warm, `CODECACHE=1` | 68.22G | 4.46G | **0.924x** |

**The edit.** `matched = matched || r.has_match()` became
`matched |= r.has_match()` in `crates/core/main.rs`.
- The warm rebuild compiled one function, `rg::search`, and replayed
  2,766. The IR passes changed nothing else downstream.
- Per-function caching already scales to the edit loop. What is left is
  the work that is never cached.

**The cold cost** is the store: one file a function.
- `codecache-put` averages 0.73 ms of wall time on macOS (directory, tmp
  write, rename), against 0.5 ms for the compile itself.
- On Linux the cost is +2.0G user and +1.0G kernel (1.6% of a cold build).
- A lookup is 0.03 ms.
- §2a's size floor takes most of it back.

### 2a. A size floor (`PLIRON_CODECACHE_MIN`)

A function enters the tier only with at least `PLIRON_CODECACHE_MIN`
CLIF instructions in its final layout (default 16, `DEFAULT_VALUES`).
- 80% of rg's functions have 16 instructions or fewer, and they take 13%
  of its compile time (`2026-12-25-rg-smallfn-attrib.md` §2).
- For them a store costs more than the compile, and on the measurements
  below even a hit does.

rg crate, macOS, instructions; one release backend, every object hash
`a7176d274234e074`:

| `PLIRON_CODECACHE_MIN` | cold | over tier off (160.69G) | warm |
|---|---|---|---|
| 0 | 165.94G | +5.25G (+3.3%) | 61.36G |
| **16** | 162.33G | **+1.64G (+1.0%)** | **60.77G** |
| 64 | 161.72G | +1.03G | 61.17G |

16 is better on both axes than taking every function. The tier stays
opt-in: a cold build, which is what the parity card measures, still pays
about 1%. Before a default flip it needs a warm/cold weighing and the Linux
numbers at 16.

## 3. Incremental builds deadlocked, and could keep stale facts

While checking how rustc's own incremental reuse meets our cross-CGU state,
I found:

- **A hang.** `rustc -O -Cincremental=D` builds once, then hangs on the
  first rebuild that reuses a CGU (any edit to one function).
  - Stage B parked on the full ordinal prefix, because the prefix was not
    all submitted.
  - A reused CGU is never submitted.
  - Under `incr`, `run_until_or_defer` does not hand the job back to
    `join_codegen`, which would mark unsubmitted ordinals as published.
  - So the worker waited on a condition variable for ever. It hung on
    every attempt (four).
- **Stale facts.**
  - After an edit to `a::f` alone, rustc reused CGU `b`. `b`'s object had
    adopted `f`'s facts (`xfacts .. b import ..1a1f`).
  - Adopted facts (nounwind, nowrite, nocapture, nnret, willreturn) are
    not dep-graph inputs. A reused object can therefore keep a fact about
    a callee that has changed.
  - I did not get one to change behaviour: the shapes I tried either did
    not use the fact or made rustc recompile `b`. The hazard is still
    real.
  - Separately, under `incr` a stage B adopted whatever had been published
    when it ran, with no wait. That broke R1 (scheduling decided results).
- **The fix** (`CrateCfg::new`, unconditional, a correctness guard): a
  crate compiled with `-Cincremental` takes no part in the xfacts merge.
  - Incremental builds lose cross-CGU facts. They gain correctness and
    determinism, and they stop hanging.
  - xcgu copies stay: they read the callee's MIR through `tcx`, which the
    dep graph records.
- **Stanza `incrxfacts`**: an optimized incremental build and two edits to
  one function, each build under a 120 s watchdog.
  - The edit that adds a panic must still run the caller's drop.
  - Without the fix the second build hangs (rc 142).

Who this hit: anyone with `incremental = true` and `opt-level >= 1` in a
profile, for example `[profile.dev] opt-level = 1`, a common choice. It is
the "rebuild after a small edit" setting by definition.

## 4. Design: caching the IR passes

Built the same day as `PLIRON_CGUCACHE=1`: `2026-12-25-cgu-tier.md`.

**What is left warm.** After the two fixes and the compile tier, a warm rg
rebuild on macOS is about 62G:
- IR passes 43.5G;
- lowering 6.6G;
- MIR -> pliron 4.3G;
- frontend 8.0G;
- the CLIF and compile tiers' lookups.

The IR passes are 70% of it.

### Why not per function

The IR pipeline is module-wide phases: inline, sroa, memcpyopt, ..., the
Datalog IPO summaries, then the touched inliner round. One function's
output depends on:
- every callee body the inliner reads, transitively;
- the summaries of every callee, which are fixpoints over the CGU's call
  graph;
- the order of the module-wide rounds.

A per-function key would need a Merkle digest over its reachable call
graph *and* a guarantee that no phase reads a non-callee. sroa and
memcpyopt run after inlining on whatever the module holds, so that does not
hold today. Getting there means restructuring the pipeline into bottom-up
SCC order (LLVM's CGSCC pass manager), a redesign.

### The CGU memo

`docs/determinism.md` "Toward a query system" already decomposes the
backend into `define(cgu)` -> `stage_a(cgu)` (publishes `facts(cgu)`) ->
`stage_b(cgu)` (adopts the owners' facts) -> `object(cgu)`. Caching at those
seams needs no pipeline change.

**Key A** = hash of:
- the CGU as `define` hands it to the pool: the pliron module, its `State`
  side tables, `CrateCfg`;
- the session options that reach codegen;
- the whole `PLIRON_*` fingerprint (as the compile tier);
- the backend dylib's bytes (hashed once a process; covers every crate,
  vendored or not);
- the PGO profile's bytes when one is in use.

**Value A** = the facts `stage_a` publishes.

**Key B** = Key A plus a digest of the facts `stage_b` actually adopts: the
merged entries for the CGU's bodiless declarations, which is what
`facts_adopt_from` reads.

**Value B** = the CGU's outputs: object bytes, the LTO payload if any, and
emitted IR text if asked.

**On a build:**
1. Hash the CGU (needs `define`, so MIR -> pliron still runs).
2. On an A hit, publish the stored facts at once. Downstream stage B jobs
   never wait on a cached CGU's IR passes.
3. Once the owners have published, compute the adopted digest.
4. On a B hit, write the stored object and skip `stage_a`, `stage_b`,
   lowering, the CLIF pipeline and the compile.
5. An A hit with a B miss (only a foreign fact changed) reruns `stage_a`
   from the module. Check mode asserts that its facts equal the stored
   ones.

For the rg edit above: one CGU of 16 changes (plus any CGU holding an xcgu
copy of `search`, which Key A sees because the copy is in its module).
Unless `search`'s published facts changed, no other key moves. A warm edit
would cost roughly frontend + MIR -> pliron + one CGU's share: about 12G +
62G/16, under 20G against stock's 94.7G (macOS).

### Invalidation correctness is the whole game

A stale hit is a miscompile. The hazards, each with its guard:

1. **Canonical hashing of pliron IR.** Arena `Ptr`s and value uids are
   allocation-history dependent (R6).
   - The hash must walk the module in order, numbering ops, blocks and
     values as it goes, with every attribute in a stable byte form.
   - The printer is not enough: it may omit what a pass reads.
   - Guard: one `CanonHash` impl per attribute type, and a lint that fails
     on an attribute type without one (as `stepcache_knobs.rs` lints
     knob memos).
2. **`State` side tables keyed by `Ptr`.** There are dozens: alloca tables,
   frozen records, region labels, call info, xcrate bodies, ...
   - Each one must be hashed in canonical numbering, or be shown to be
     derived from the module.
   - Guard: a test that parses `State`'s field list and fails on a field
     that is neither in the hash nor in an explicit "derived" list with a
     reason. This is the R10 lint for this cache.
3. **Globals the passes read.**
   - Already in the key: `GLOBAL_FACTS` (as the adopted digest), PGO data,
     `PLIRON_*` (whole), target, session options.
   - Process-wide state not yet tied to a CGU: the memcache (speed only),
     `xcgu_share` templates (filled from `tcx` in the same session, so
     inside `define`'s output), devirt targets (profile builds only;
     needs checking).
   - Guard: the oracle below, run on the crate matrix.
4. **Outputs other than the object.** A cached CGU must still publish its
   facts. FASTCC tables are CGU-local, so nothing else leaves a CGU except
   through `GlobalFacts`, `finish_b`'s outputs and diagnostics. Diagnostics
   and remarks are bypassed as in the compile tier.
5. **Determinism as a precondition.** If a CGU's output varies run to run
   (the open polars and rg items in `docs/determinism.md`), a cache
   freezes one valid variant. That is harmless, but it hides the defect,
   and an oracle mismatch then cannot tell a missing key input from
   nondeterminism.
   - Rule: on a check-mode mismatch, compile twice more cold. If those
     disagree, it is nondeterminism; if they agree with each other and not
     with the entry, a key input is missing.

**Oracle and harness**, the stepcache pattern:
- `PLIRON_CGUCACHE_CHECK=1` runs the CGU anyway on a hit and compares
  object bytes and published facts. It panics on a difference.
- Stanza: cold, warm (every CGU must hit), check, and an edit (the edited
  CGU must miss and the objects must equal a cold build of the edited
  source).
- **Edit sweep** (new, `harness/editsweep.py`):
  - apply N seeded single-token mutations to a real crate (rg's
    `crates/core`, syn): change a literal, swap a comparison, add a call;
  - rebuild each warm, and cold in a fresh cache;
  - require byte-identical objects, and record hits per edit.
  - This is the test that would have caught a missing key input. The step
    cache never had one, and its old `Hash`-vs-`Serialize` gap is the kind
    it finds.
  - `--incremental` runs the same sweep under rustc's own reuse (§3).

**Order of work:**
1. Canonical module hash, with its lints.
2. Key A and the facts entry, then Key B and the object entry, opt-in
   (`PLIRON_CGUCACHE=1`).
3. The edit sweep on rg and syn.
4. The default flip after the gate, the crate matrix in check mode, and a
   clean sweep.

## 5. Flat pipeline waste (for the endgame accounting)

36% of the CLIF pipeline's time on the rg corpus is step runs that change
nothing (`clif-check bench`'s no-effect line). This is a different genus
from the caches: it is paid cold, on every function, and caching does not
touch it. Pipeline specialization would act on it: per-function step lists,
or prescreens that skip a step a function cannot match. A line in
`2026-12-24-endgame-accounting.md` §2 records the number.
