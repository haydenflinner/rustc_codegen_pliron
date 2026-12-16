# 2026-12-16 stepcache: LRU eviction + cross-edit key stability

Two `PLIRON_STEPCACHE` disk-tier pieces, motivated by the Krabby
query-system posts (context-free, cross-compilation KV cache — the
disk tier's unrealized design center). Measured and verified on
Windows (`desktop-e1abthn`), leaf-N generated crates,
`-O -Ccodegen-units=1`, `harness/stepcache_probe.py` (new, in-repo).

## Baseline health at 41e7e033

The disk tier still worked after two weeks of merges: leaf-2000
prime all-miss, identical recompile 2001/2001 pipe hits
byte-identical, comment edits hit everything. One regression-class
bug found (below).

## Eviction (`PLIRON_STEPCACHE_MB`, default 2048, 0=uncapped)

Before: the cache grew without bound (131–190MB/crate measured in
the 12-03 work). Now: LRU eviction by file mtime across both trees,
hits touching their file (pipe hit touches the pipe file; step-file
loads touch once per use — pipe-hit functions never read their step
files, so step files of fully-cached functions age out first, the
correct ordering). Scan runs at most once per process on the first
store, synchronously (rustc processes are short-lived; a detached
thread would die mid-scan), rate-limited across processes by the
`.evictscan` marker (one scan/minute for a whole cargo build).
Correctness needs no coordination: every IO failure already degrades
to a miss, so a deleted file is just a future miss.

Verified (leaf-300, 10MiB cap, 10 distinct-content rounds):
sizes 4.0, 7.8, 11.6 then plateau at ~11.7MiB for the remaining
rounds, evict rows firing each round; warm recompile after the
rounds still hit 301/301 — LRU+touch preserves the hot working set
under a cap smaller than cumulative writes.

## Cross-edit key stability: the namespace!=0 renumbering bug

Measured at HEAD: a single edit that made `probe()` do an atomic
load invalidated **every pipe key in the module** — 0 hits / 2002
misses, versus 2001/2001 hits for pure-arithmetic and comment edits.
`PLIRON_CACHE_KEYDBG=1` (new instrumentation: per-component key rows,
plus `curdbg`/`uendbg` decomposition) isolated it:

- `fnh` unmoved, `cur` moved for all 61/61 functions including
  pure-arithmetic leaf functions with no references of their own.
- Decomposed: `stencil`/`srcloc`/`derived` stable, **`uen` moved**.
- Entry level: every function carries a namespace-1 (data object)
  reference, keyed `raw:1:4` before the edit, `raw:1:9` after — the
  edit inserted data objects into the module's numbering, shifting
  every index, and `UKey::Raw` keyed the raw module-local index.
  These objects are compiler-generated (`$unwind$N`-style, often
  carrying relocations), so they are not in `const_tables` and even
  their *symbols* are positionally numbered — neither index nor
  symbol is edit-stable.

Fix, two parts:

1. **Keying**: namespace!=0 entries with `const_tables` bytes key by
   content (`UKey::Data`) — covers the folding-observable case
   (`memcmpk`/`bytescan`/`constload` read only `const_tables`).
   Entries without known content key as `UKey::Opaque(namespace)` —
   namespace alone. Passes cannot observe anything about an opaque
   object beyond reference identity, and identity is structural:
   two references compare equal iff they share a table position,
   which the positional entry sequence already preserves. The old
   `fn_inputs` `const_tables` loop dropped as redundant (cur now
   pins the same bytes positionally).
2. **Remap**: namespace!=0 entries rebind *positionally* on replay —
   the consumer's own same-position table entry, exactly what an
   uncached compile of this input would reference. (Producer and
   consumer are the same logical function; insertion order is
   deterministic, and the pipe key pins the per-position content
   sequence.) Refuses the hit on table-length mismatch. This replaces
   verbatim index reuse, which only worked when numbering didn't
   shift — i.e. never across the edits that matter.

Result: the atomic-load edit went 0/2002 hits to **2001/2002 hits**
(only the edited function misses), with cached-vs-uncached object
output byte-identical under renumbered remap. Cache footprint for
the probe workload roughly halved (27.7 vs 55.3MB) — keys no longer
duplicate per edit.

`PLIRON_CACHE_KEYDBG`/`curdbg`/`uendbg` rows are measurement-only,
excluded from read-recording like the other cache knobs.

## Cross-project validation (the Krabby scenario proper)

Two independent cargo projects (`proja`/`projb` in different
directories, separate target dirs) both depending on `regex-syntax`,
built release with the backend, `-Ccodegen-units=1`, one shared
`PLIRON_CACHE_DIR`:

- proja prime: 12.3s, 443/443 misses (cold).
- projb build: **5.5s, 437 hits / 6 misses** — 98.6% of the shared
  dependency compile reused across project boundaries, no shared
  state but the cache dir. That is the context-free
  cross-compilation reuse the Krabby posts describe, working today.
- The 6 misses are exactly the `main`-crate glue — `main`,
  `lang_start` monomorphized over it, the backtrace shim, the
  call_once vtable shim — mangled with the user crate's own name
  (`5proja`/`5projb`): inherently project-specific, correctly
  missing. **Every shareable function hit: all 437 regex-syntax
  functions reused cross-project.** Verified by key-row diff: the
  only cross-project key differences are the main-glue symbols.
- Cache cost: 144MiB for the two-project dep graph — bounded now by
  `PLIRON_STEPCACHE_MB`.

Multi-CGU memcache validation (leaf-2000, `-Ccodegen-units=4`): warm
2001/2001 hits byte-identical; atomic edit 2001 hits + 1 miss,
byte-identical against a cold recompile. The positional remap is on
the default-on memcache path too (strictly more correct than the old
verbatim-index reuse, which across CGUs could only hit when module
numbering happened to align).

Scale validation on `syn` (features=full, real heavyweight graph —
syn+quote+proc-macro2+unicode-ident, ~2400 cached functions): projA
prime 26.1s / 2328 cold misses, projB cross-project **2429 hits /
6 misses = 99.8% hit rate**, 13.8s. Hit rate holds at scale; the
misses are again the main-crate glue. Wall-time ratio (26→14s) is
smaller than the hit rate because the residual is rustc frontend +
proc-macro host compilation + link — work outside the backend,
exactly Krabby's large-projects point.

## End-to-end reality check (the Krabby large-projects point)

Same machine, same dep graph (syn full + regex-syntax, release):
stock LLVM cold (default parallel CGUs) **10.5s**; pliron cold
1-CGU no cache 16.9s; pliron cold priming 22.6s (+34% prime cost —
hashing+serialization+disk); pliron warm **100%-hit** cache 14.1s.
Read: even a perfect cache does not beat stock LLVM cold end-to-end
at this scale — the residual (rustc frontend, lowering, emission,
link, replay IO) exceeds LLVM's whole pipeline. The cache is a
multiplier on compile-time work, not a substitute for backend
throughput; the CMP-axis campaign stays primary, and prime/store
cost is now a measured +34% target, not a suspicion. Caveat: the
1-CGU pin is not the default config; multi-CGU parallelism changes
cold numbers, less so warm ones.

## Warm-build anatomy (where the 14.1s actually goes)

Per-phase trace aggregation on the 100%-hit warm build (2866
functions, syn+regex-syntax graph; CPU-time aggregates, wall 14.6s
with ~2x cargo process parallelism):

| phase | CPU | what |
|---|---|---|
| `*iropt*` | **10.26s** | pliron-IR opt pipeline — *uncached entirely* |
| `*pipeline*` | 7.43s | CLIF-opt stage — **all hit-path cost** (key+lookup+deserialize+remap, 2.6ms/fn) |
| `*compile*` | 4.97s | vcode emit+regalloc — uncached |
| `*phaseB*`+`*phaseA*`+`*pA-lower*` | 9.15s | lowering stages — uncached |

Strategic read: the stepcache covers one slice of the backend, and
even there the hit path costs as much as emission. The two big
uncached items are the IR-level pipeline (`*iropt*`, no caching at
all) and lowering+emission. End-to-end parity cannot come from this
cache architecture alone — it comes from pass throughput (the CMP
axis: alloc-churn, shape gates, inliner cost) with caching as a
multiplier where hit cost is small relative to the pass work saved.
The hit-path cost itself (key hashing of large input stencils +
output deserialization, 2.6ms/function) is the first target if the
cache line continues: cheaper keys (structural hashing once at
construction rather than rehashing the stencil per lookup) and/or
whole-object caching above the emission boundary.

What this wave still delivers, independent of that verdict: bounded
cache size (hygiene — the feature was a disk bomb), cross-edit key
stability (0/2002 → 2001/2002 on the atomic-edit case — without it
the cache was useless in the edit-compile loop), validated
cross-project reuse (99.8% at syn scale), and the measurement
harness + anatomy above.

Known wart found: `PLIRON_TRACE_FILE` is a recorded env read, so
compiles that differ only in trace-file path (or toggling it) cannot
share variants — pure observability knobs shouldn't key. Same class
as the already-excluded cache knobs; the exclusion wants care
(`tracing_on()` has behavioral tentacles) — documented, not fixed.

## KNOWN SHARP EDGE: cross-shape hits crash emission (unresolved)

Measured 2026-12-16 late: entries written by a **1-CGU** compile,
read by a **multi-CGU** compile of the same crate graph, hit fine
(245 hits fire) and then **panic in emission** —
`cranelift-object backend.rs:782`: `data_objects[id].unwrap()` on a
module-level DataId the consumer module never declared. Repro:
prime with `-Ccodegen-units=1`, then build the same graph with
default CGUs against the same `PLIRON_CACHE_DIR` (xcross.py in the
session log). The reverse-direction and within-shape cases are
clean: multi-CGU prime → multi-CGU warm is 3740/3740 hits, no
crash, 10.2s wall (vs 20.8s prime — at parity with stock LLVM's
10.5s cold end-to-end); 1-CGU → 1-CGU is the validated case all
day. Within one multi-CGU build, cross-crate sharing across
differently-partitioned crates also works.

Not root-caused yet. Eliminated: input-side positional alignment
(uendbg rows show position-wise key agreement across shapes for
shared functions — the hits are structurally correct as far as the
input tables describe). Suspicion points at emission-time module
entity binding: something the replayed output references is not
declared in the consumer module — candidates are xcgu stub copies
(`FnJob::stub`, tableless prebuilt bodies) interacting with the
remap, or partition-dependent import declaration sets that input
lowering does not recreate on the hit path. Further eliminations (same night): passes never create module data
objects — `const_tables` is read-only for `memcmpk`/`bytescan`/
`constload`, so pipeline-materialized references are not the
mechanism; output tables are append-only prefixes of input tables,
and the input-vs-output length guard already refuses hits where the
pipeline appended references (positions therefore can't dangle
through table growth). Emission is byte-identical work hit-vs-miss,
so the crash must come from reference *content* the replay installs
differently than an uncached compile — pointing back at the
positional rebind interacting with something shape-dependent in how
consumer modules bind data objects (import declaration discovery),
not at the keying. Memcache on/off does not change the crash
(cross-process hits are disk-tier by construction).
Structural facts established the same night: cranelift-module
requires user-name indices to *be* module entity ids
(`DataId::from_name`/`FuncId::from_name` convert `User{ns,index}`
directly, no indirection), and inside the function every user-name
use indirects through the `user_named_funcs` dedup table
(`ExternalName::User(UserExternalNameRef)` in ext funcs, global
values, everywhere), so `reset_user_func_name` covers all uses and
the positional rebind is total. Analysis says the rebind cannot
dangle: hit keys pin per-position namespaces and content of the
input table, output tables are input tables plus appends
(PrimaryMap has no deletion; rewrite-in-place does not shift
positions), and the length guard refuses appended outputs. One of
those premises must be false in practice — the next step is
empirical: log per-position namespace/index mismatches in
`uen_remaps` (`PLIRON_CACHE_KEYDBG`) and capture which table
entries the crashing CGU's replayed functions carry versus what
its own lowering produced. A soundness hardening worth landing
with the fix regardless: refuse the hit unless each output
position's namespace agrees with the consumer input entry at the
same position (the rebind currently trusts positional alignment
without checking).
**Until resolved, use
the disk tier at a fixed codegen-units count** — the validated
configuration. A correct-conservative guard (keying module shape)
was considered and rejected as unroot-caused; the mechanism may be
within-reach-of-memcache too, and that tier is default-on — the
diagnosis matters beyond the disk tier.

## Not done / next

- `-g` debuginfo: measured — the tier is bypassed *entirely*
  (zero lookups, not even misses). The gate is the correctness
  guard in `pipeline.rs`: `values_labels` name the CGU's variable
  pieces and keys don't cover them, so a hit would replay another
  function's labels. Fixing means keying/replaying labels
  (per-value content, same remap class as uen) — the top
  dev-loop-value follow-up, since dev profiles compile with
  debuginfo by default.
- Prime cost (+30% CPU measured 12-03) — the hash/serde/write cost
  of a cold cache; matters for one-shot builds, not for the
  dev-loop/warm-cross-build case this work targets.
- Step-level hit rows are not logged (pipe-hit/miss only); the
  partial-invalidation fallback is invisible in the probe counts.
- Emission-artifact caching (A5) untouched.

## CGU scheduling (the other Krabby item — analysis, no change)

Checked whether the CGU pool needs demand-driven prioritization of
the Krabby kind. It is already demand-aware at the granularity where
cross-CGU dependencies exist: workers pull whatever job unblocks
their own module's output, and the one cross-CGU edge (xfacts
publish/adopt) is ordinal-ordered by construction. The remaining
scheduling latency is crate-graph level — Cargo's serialization of
rustc invocations — which is outside the backend's reach and exactly
Krabby's integrated-cargo point. Conclusion: nothing to grab here;
the cache is the exploitable item, which is what this wave did.
