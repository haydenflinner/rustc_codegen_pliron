# Count-aware size work: what it can reach, and the first slice (2026-12-21)

This is a scoping document; nothing in it is implemented yet. It
re-examines the program `docs/pgo.md` lists under "Possible later
consumers": count-aware `small_copy_or_call` outlining and count-aware
epilogue merging as the answer to the SIZ residual.

Setup: macOS aarch64, `2afdf225` plus a reporting-only census
(`PLIRON_TRACE=pliron::memfast=debug`, see "Tools").
`harness/ctime.py --runs 1` uses the pinned inputs of `64eb9ed7`; sizes
are exact.

## Answer

1. **The card can never see a profile.** `ctime-v3` compiles 14
   libraries with no profile. So every decision gated on counts changes
   SIZ by exactly zero. "Count-aware outlining" is two products:
   - For PGO builds: a size predicate fed by counts.
   - For the card: static rules.

   Only the second moves SIZ.
2. **The genus is worth at most 2.5 rating points.**
   - Measured: `PLIRON_MEMFAST=0` takes away every inline expansion of a
     runtime-size copy. It saves 113.8 KB over the 14 inputs and moves
     SIZ from 1.142x to 1.102x (rating 90.4 -> 93.0).
   - That is the ceiling for any outlining design of this genus. Most of
     the remaining SIZ gap is elsewhere.
3. **About a third of the genus is free, with no counts at all.**
   - The size argument `n` of 526 of the 1,279 copy sites is a known
     multiple of 8 or more bytes (`n = len * size_of::<T>()`). There:
     - The 1-, 4- and 8-byte tiers below the element size can never run.
     - At strides above 32 the whole expansion can never run except for
       `n == 0`.
   - Sending those dead tiers to the libc call cuts code without
     changing what runs. Estimate: about 35 KB, SIZ 1.142x -> about
     1.133x, regex-automata 1.326x -> about 1.29x.
   - This is the first slice (S1).
4. **The rest of the genus is a speed bet that a library compile cannot
   settle.**
   - 443 of the 934 sites that take the small tiers copy bytes
     (stride 1). They are byte and string copies in small functions or
     in loops.
   - Whether they are hot depends on callers in other crates. The
     profiled json program ran every in-loop site and none of the
     counted non-loop small-function ones. The x86-64 appbench's
     serde_json paid +5.5% instructions when those same non-loop sites
     were outlined (`2026-12-20-memfast-small-outline.md`).
   - So for the card these stay inline unless a call to an outlined
     helper becomes nearly free. That needs a private register
     convention for compiler helpers, a structural item and not a first
     slice.
5. **Under PGO most of this already exists.**
   - `PLIRON_MEMFAST_SMALL=hotloop` is in the profile bundle. It already
     drops the small tiers at count-0 sites.
   - The missing PGO piece is general: one predicate, "this block may be
     built for size", fed by counts and by static coldness and read by
     every growing transform. That is LLVM's profile-guided size
     optimization (PGSO, `shouldOptimizeForSize`).
   - Its first consumers would be this copy expansion and `EPIMERGE`
     (S2).

## (a) What profile data the backend can consume today

- **Only our own format.**
  - `PLIRON_PGO=<dir>` instruments.
  - `PLIRON_PGO_USE=<file>` reads the profile: a `PLPROF01` record per
    function, keyed by symbol hash and the fingerprint of the CFG before
    IR-opt. The file also carries the `PLMEM01` copy-size histograms and
    the `PLICALL2` indirect-call sites.
  - rustc's `-Cprofile-generate`/`-Cprofile-use` are ignored: nothing
    under `src/` or the pass crates reads `cg.profile_*`. The flag is
    accepted and has no effect, silently.
  - `.profdata` interop is a non-goal in `docs/pgo.md`. That is right:
    the card cannot use a profile in any format.
- **Where counts reach.** They are available at every decision point
  this program needs:
  - IR: `st.prof_bcount`, scaled into inlined clones.
  - The lowering, which is where `small_copy_or_call` decides:
    `pgo::block_count(st, block)` and `st.prof_hot`.
  - CLIF steps: `Pipe::prof`.
  - Vendored Cranelift at emission, which is where `EPIMERGE` decides:
    `prof_count`, and `block_freq` under `PLIRON_PGO_FREQ`.
- **Already count-aware.**
  - The small tiers: `hotloop` inlines them at hot sites, and at
    small-function or in-loop sites unless the count is 0.
  - Copies of the profiled size: `PLIRON_PGO_MEMOP` gives an exact-width
    fast path.
  - Cold blocks for layout, cold call sites for the inliner, loop
    unrolling.
- **Not count-aware.**
  - `PLIRON_MEMFAST_OUTLINE` (static modes 1-4 only).
  - The `[16, 32]` diamond of non-small sites.
  - `EPIMERGE`, which uses static `block_freq`.
  - The growth passes: `punroll`, `bcheck` versioning, taildup, loop
    alignment pads.

## The genus on the card (exact `__text` bytes, 14 inputs)

| input | LLVM | pliron | ratio | `MEMFAST=0` | `SMALL=0` | `SMALLFN=0` | `OUTLINE=3` |
|---|---:|---:|---:|---:|---:|---:|---:|
| regex-automata | 503,816 | 667,946 | 1.326 | -48,868 | -31,316 | -10,960 | -44,202 |
| regex-syntax | 218,052 | 256,958 | 1.178 | -14,920 | -9,184 | -2,656 | -10,508 |
| serde-derive | 1,865,008 | 1,808,496 | 0.970 | -12,416 | -8,448 | -5,696 | -8,256 |
| serde-json | 60,048 | 83,052 | 1.383 | -10,528 | -6,732 | -4,492 | -8,928 |
| syn | 1,013,504 | 700,248 | 0.691 | -7,488 | -4,528 | -4,432 | -4,096 |
| num-bigint | 121,428 | 172,964 | 1.424 | -7,456 | -3,044 | -1,568 | -5,404 |
| aho-corasick | 120,824 | 155,688 | 1.289 | -6,544 | -4,208 | -1,008 | -3,996 |
| gimli | 60,348 | 51,608 | 0.855 | -2,576 | -1,456 | -144 | -2,156 |
| miniz-oxide | 37,756 | 44,844 | 1.188 | -2,272 | -1,552 | -352 | -1,316 |
| kernels | 29,468 | 36,048 | 1.223 | -592 | -368 | 0 | -44 |
| unicode-norm, futures-util, kernels-wasm, regex-wasm | | | | ~0 | 0 | 0 | ~0 |
| **total** | | | **1.142** | **-113,791 (1.102)** | **-70,836 (1.118)** | -31,308 | **-88,694 (1.116)** |

Notes:

- `SMALL=0`: no tiers below 16 bytes anywhere.
- `SMALLFN=0`: no small tiers at non-loop sites of small functions.
- `OUTLINE=3`: every site calls a per-CGU helper.
- In brackets: the SIZ geomean.
- The base includes `53c6bb66` (see "Side finding").

Per site, from the census below:
- A site's small tiers cost about 76 B (70,836 B over 934 sites).
- The `[16, 32]` diamond in front of the libc call costs about 34 B more
  than a plain call (42,955 B over 1,279 sites).
- The expansion is already compact (`PLIRON_MEMFAST_COMPACT`). That is
  why outlining (`OUTLINE=3`) saves less than not expanding at all: the
  call to the helper replaces about 2/3 of the bytes, and the helper
  itself is emitted once per CGU.

## The census: what each site is

One `site` line per runtime-size copy, giving:
- whether it takes the small tiers;
- whether its block is on a cycle;
- whether its function is under `PLIRON_MEMFAST_SMALLFN`'s op count;
- whether its block or function is cold;
- the **stride**: the largest constant `n` is known to be a multiple of,
  read from the CLIF that computes it (`iconst`, `imul`, `ishl`, `band`
  masks, `iadd`/`select` by gcd);
- the profile count, when there is one.

The 14 inputs, pinned:

| input | sites | small, no loop | small, loop | no small tiers | small, stride 1 | 2-7 | 8-15 | 16-32 | >32 | no small tiers, >32 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| regex-automata | 469 | 181 | 150 | 138 | 65 | 66 | 92 | 24 | 84 | 87 |
| serde-derive | 188 | 74 | 73 | 41 | 92 | 0 | 6 | 6 | 43 | 7 |
| regex-syntax | 151 | 51 | 55 | 45 | 73 | 9 | 11 | 1 | 12 | 5 |
| syn | 125 | 74 | 17 | 34 | 65 | 0 | 0 | 1 | 25 | 13 |
| serde-json | 99 | 56 | 28 | 15 | 75 | 0 | 3 | 6 | 0 | 0 |
| num-bigint | 90 | 19 | 41 | 30 | 14 | 0 | 46 | 0 | 0 | 0 |
| aho-corasick | 81 | 31 | 28 | 22 | 21 | 13 | 9 | 3 | 13 | 8 |
| miniz-oxide | 44 | 10 | 21 | 13 | 23 | 0 | 0 | 0 | 8 | 0 |
| gimli | 18 | 3 | 9 | 6 | 3 | 0 | 6 | 0 | 3 | 3 |
| kernels | 13 | 3 | 9 | 1 | 11 | 0 | 0 | 0 | 1 | 0 |
| **total** | **1,279** | **503** | **431** | **345** | **443** | **88** | **173** | **41** | **189** | **123** |

- **Statically cold sites**: 2 of 1,279. A cold-block or `#[cold]`
  function rule has nothing to work on in this genus.
- **serde-json** (1.0.157, the card's version):
  - 75 of its 84 small-tier sites copy bytes. They are:
    - `Value`'s `Display` through `WriterFormatter`, plain and
      `PrettyFormatter`;
    - `serialize_str`/`serialize_map`/`collect_seq` into a `Vec<u8>`;
    - the thirteen `MapKeySerializer::serialize_{i8..u128,bool}`;
    - `From<&str>`/`From<Cow<str>>` for `Value`.
  - The strided sites are `BTreeMap`'s `VacantEntry::insert_entry`
    (strides 8, 24, 32).
  - So stride pruning gives serde-json little. Its residual is the
    byte-copy class.
- **regex-automata** has the most dead code: 171 sites at strides above
  32 (`[State; _]` and transition tables: strides 448, 720, 800, 3584)
  and 116 at strides 8-32.

**Profile oracle.** `bench/heldout/run.py --only rust-json --pgo` with
the census on prints a count next to every site of the profile-use
build:

- 107 sites have counts.
- 50 sites ran. 49 of them are in loops: 34 warm, 15 at or above the hot
  count of 1,540. The one outside a loop copies 408-byte elements in
  `User::deserialize`.
- All 32 counted sites outside loops in small functions have count 0.
  (`hotloop` already built them without the small tiers.)
- The 287 sites without a count are in build scripts and proc macros.

One workload is not a rule. The x86-64 appbench's serde_json
(`BTreeMap<String, Value>` building) ran the non-loop sites of
`parse_str`, `visit_map` and `BTreeMap::insert` millions of times. The
evidence agrees on two things:
- "in a loop" separates hot from cold well;
- "small function, no loop" is hot for some downstream workloads and
  dead for others.

A library compile sees neither.

## (b) A cheaper version without counts

| rule | static signal | sites | size (est.) | runtime |
|---|---|---:|---:|---|
| **B1 dead tiers by stride** | `n` a known multiple of `S`: no tier below `S` except 0; `S > 32`: plain call | 526 | **about -35 KB** (strides above 32: 312 sites, about -25 KB; 8-32: 214, about -10 KB) | none: only paths that never run go, and each still reaches the libc call |
| B2 cold context | cold block, `#[cold]` function | 2 | ~0 | none |
| B3 loop depth | already the `cyc` split; deeper loops add no signal | - | - | - |
| B4 static fan-in | callers of the function in the same CGU, in loops | a library's hot callers are downstream, not in its CGUs | - | unknowable |
| B5 cheap helper call | outline everything, but call through a private convention: arguments in fixed scratch registers, nothing else clobbered | 934 | up to `OUTLINE=3`'s -88.7 KB | +2-4 instructions per copy instead of +7 |
| B6 size levels | `Target::opt_size` (`-Copt-level=s/z`): never expand | - | - | intended |

**B1.** It is safe whatever the stride analysis says:
- Each pruned tier becomes a branch to the existing libc call. An `n`
  that breaks the stride claim (a wrapped `imul` in strange IR) is still
  copied correctly. The stride only decides what is worth emitting.
- It is deterministic: a pure function of the CLIF.
- It runs fewer compares on every path it changes. A stride-448 copy
  currently tests `n - 16 <= 16` and `n < 16` before it calls libc.

Its per-crate estimates (from the bytes per site above):

| input | saved | ratio |
|---|---|---|
| regex-automata | about -17.6 KB | 1.326x -> about 1.291x |
| miniz-oxide | about -0.9 KB | about -2% |
| aho-corasick | about -2.3 KB | about -1.5% |
| gimli | about -0.7 KB | |
| num-bigint | about -1.8 KB | |
| regex-syntax | about -2.0 KB | |
| syn | about -3.3 KB | |
| serde-derive | about -5.6 KB | |
| serde-json | about -0.7 KB | |

Geomean: 1.142x -> about 1.133x.

**B5** is the one route to the remaining two thirds without a profile.
Today's helper costs about 7 instructions per call on x86-64:
- `call`/`ret`;
- moving three arguments into place;
- `mov %rdi, %rax`;
- the dispatch again;
- caller-saved values around the call.

A helper convention "arguments in fixed registers, preserves everything
else" removes the moves and the clobbers. It needs:
- a vendored Cranelift calling convention (one class per backend);
- helper bodies written against it;
- the lowering emitting calls with fixed-register operands.

Any compiler-emitted out-of-line path could use it as well: panic
formatting tails, bounds-check failures, a shared epilogue. It is
structural: about a week, with regalloc and unwind work on three
targets. It is not a first slice.

**B6** is a correctness-of-intent fix in passing. `MEMFAST` ignores
`Target::opt_size`, so `-Copt-level=s/z` builds still expand every copy.
It does not move the card, which compiles at `-O`.

## (c) The smallest end-to-end slices

**S1 (card, static): `PLIRON_MEMFAST_STRIDE` (default off).**
- In `small_copy_or_call` and `small_copy_or_call_compact`:
  1. Compute the stride once per site (the census's `clif_stride`).
  2. If `S > 2k` (32 bytes with SIMD), emit the plain libc call.
     LLVM does the same, and libc returns on 0.
  3. Otherwise emit only the tiers `>= S`, plus the zero test when
     tiers were dropped.
- Change from today: the tiers dropped route to the libc call.
- Tests:
  - A filetest per stride class.
  - A run test copying every `n` in `0..=4S` with a stride claim that is
    wrong on purpose, to check the fallback.
  - The differential checker on the std and clcg corpora.
- Measures:
  - `ctime.py` sizes on all 14 inputs. Expected: about -35 KB,
    regex-automata about -17 KB, serde-json about -0.7 KB.
  - Held-out exact instruction counts (`irdiff.py` or `ab.py`).
    Expected: equal or lower. A stride-448 site skips two compares.
  - The x86-64 appbench on big-vps.
- Flip it on in a separate commit when the gate, corpus and counts are
  clean.

**S2 (PGO builds): a size predicate.**
- `pgo::size_first(st, block)` holds when:
  - the block's count is 0 in a function the profile saw run (the
    `PLIRON_PGO_COLDFN` rule), or
  - the whole function never ran, or
  - the block is statically cold.
- First consumers:
  1. The copy expansion: a `size_first` site gets the plain libc call.
     Today a count-0 site still gets the `[16, 32]` diamond.
  2. `EPIMERGE`: merge every epilogue of a `size_first` block. The
     `=2` gain logged in `docs/pgo.md`, -19 KB on `ctime-v3`, was lost
     only because static frequencies could not separate hot decode
     returns.
- Measures: held-out `run.py --pgo`, `.text` of the `pliron-pgo`
  binaries, and time against today's `pliron-pgo`.
- Step 0, before writing it: from a held-out profile, measure how many
  of a binary's instructions lie in blocks with count 0. That fraction
  bounds what any count-gated size work can save in a PGO build.

**Not first.**
- B5: structural.
- `-Cprofile-use` interop: no consumer needs it.
- Function-level hot/cold sections: a non-goal in `docs/pgo.md`. It
  moves code; it does not shrink it.

## Side finding: `53c6bb66` costs SIZ

The default flip of `PLIRON_COUNT_SWAP`, `PLIRON_BCHECK_FOLD_REVSUB` and
`PLIRON_LOADPRE_LOOPGUARD` (sortw 1.305x -> 0.908x instructions) costs
regex-syntax +5,712 B (+2.3%, 251,246 -> 256,958) and regex-automata
+4,848 B. `PLIRON_COUNT_SWAP=0` alone gives back all of it: regex-syntax
250,494 B, regex-automata 663,418 B. serde-json does not change. The
lane that owns it should weigh this under the no-trading-gains rule.

## Card integrity: pinned inputs (`64eb9ed7`)

While this was being measured, the cargo registry was refilled with
older crate versions (18:10). `ctime.py` took the newest version present
of each input, so the card's sources changed under it: serde-json LLVM
60,048 -> 54,356 B, regex-syntax 218,052 -> 222,644 B. Every input and
dependency version is now pinned. They are the set that reproduces the
afternoon card's LLVM bytes on all 14 inputs (`PINS` in
`harness/ctime.py`). Two defects that were part of it:

- The standalone regex-syntax input was the string-sorted last `0.8.*`.
- Dependency rlibs were never rebuilt, so each worktree had its own set.

## Tools

- `PLIRON_TRACE=pliron::memfast=debug` prints one `site` line per
  runtime-size copy. Reporting only; uncommitted in this round, it lands
  with S1.
- `bench/heldout/run.py --only PROG --pgo --pgo-env PLIRON_TRACE=pliron::memfast=debug`
  puts the counts next to the census in
  `target/heldout/build-pliron-pgo-PROG.log`.
