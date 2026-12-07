# 2026-12-07: backend-owned repartitioning spike — feasibility map

Branch: `spike/repartition`. This is a spike document, not a design
commitment. The question is whether pliron can treat rustc's mono-item
partition as advisory, flatten it into a crate-wide mono-item pool, and
re-partition it with backend-owned cost/linkage/copy decisions.

## Boundary rustc actually exposes

`rustc_interface::passes::codegen` calls the backend's
`CodegenBackend::codegen_crate(tcx)` after metadata encoding. The backend
then owns all three phase boundaries that matter here:

- `codegen_crate` — pliron currently delegates to
  `rustc_codegen_ssa::base::codegen_crate`;
- `join_codegen` — pliron currently joins the shared rustc work
  coordinator;
- `link` — pliron currently uses shared `link_binary`.

That means the backend is not forced to use `base::codegen_crate` at all.
It can replace the driver loop. The cost is that everything the shared
loop does has to be reproduced or deliberately dropped: jobserver
scheduling, incremental work-product reuse/copying, module output artifact
handling, allocator-module handling, fat/thin LTO dispatch, diagnostics,
and `--emit` behavior. Nothing in the public backend trait exposes
`start_async_codegen` directly (`rustc_codegen_ssa::back::write` keeps it
`pub(crate)`), so a custom driver cannot reuse the coordinator without
copying its logic.

The smaller seam, and the one this spike uses first, is to keep the shared
driver but treat each incoming `compile_codegen_unit(tcx, cgu_name)` call
as a request to fill one *object slot* of fixed name, not as a command to
emit exactly `tcx.codegen_unit(cgu_name).items()`. The partition query is
already complete before the first backend call, so the first call can read
the whole crate partition and compute a backend-owned assignment. The
slot count and names stay upstream's; contents need not.

## What is hard

### 1. CGU names and object-file identity are externally visible

`ModuleCodegen::into_compiled_module` derives object/bitcode/asm paths
from `module.name` through `OutputFilenames::temp_path_for_cgu`. The
shared linker code then:

- puts every `CompiledModule.object` and `global_asm_object` into rlibs
  (`back/link.rs::link_rlib`) as separate archive members;
- passes them to native links;
- copies them into the incremental cache keyed by module/CGU name;
- emits numbered `--emit obj/asm/llvm-ir` artifacts per CGU.

Therefore a spike can change what goes into each object, but cannot
rename, add, delete, or truly merge CGU objects while using the shared
driver. A valid empty object per unused slot may be possible, but it is
not a free way to change slot count: incremental work products and user
visible artifacts still exist per incoming CGU. Changing the number of
slots is a custom-driver experiment, not a small backend patch.

Archive member granularity is semantically relevant. In an rlib each CGU
object is an archive member and the linker extracts members to satisfy
undefined symbols. Moving a definition between objects changes extraction
behavior even when the final set of bytes is the same. The 2026-12-06
rapier/parry duplicate-symbol failure was exactly in this territory:
`hidden` only controls dynamic visibility; a hidden strong definition in
two archive members is still a duplicate static-link definition.

### 2. Entry-point placement is keyed to the upstream CGU object

`rustc_codegen_ssa::base::maybe_create_entry_wrapper` uses the incoming
`CodegenUnit` object:

- local `main`: only when `cgu.contains_item(MonoItem::Fn(main_instance))`;
- non-local `main`: only in `cgu.is_primary()`.

If a repartition moves local `main` out of its upstream CGU while leaving
this helper unchanged, no wrapper is emitted. Moving it into another CGU
does not help either, because the helper still reads the old CGU. This is
a hard structural constraint unless the backend stops calling the shared
helper or pins entrypoint ownership to the upstream CGU. The spike pins
entrypoint ownership.

Code coverage has a similar placement hook:
`CodegenUnit::is_code_coverage_dead_code_cgu` is consumed by LLVM's
coverage map generation. Pliron does not implement LLVM-style coverage
mapgen today, but a production design cannot ignore it.

### 3. Incremental correctness is dependency-edge correctness, and global
repartitioning widens those edges

`compile_codegen_unit` is not a query. Both LLVM and pliron wrap module
generation in `tcx.dep_graph.with_task(dep_node, ..., Some(hash_result))`.
The `StableHash` impl for `ModuleCodegen<M>` is deliberately a no-op
(`rustc_codegen_ssa/src/common.rs`: CGUs are output nodes), so reuse is
decided by dependency edges plus the presence of a previous work product,
not by hashing module contents.

`determine_cgu_reuse` in `rustc_codegen_ssa::base` tries to mark the
`CompileCodegenUnit(cgu_name)` dep-node green. If green, the previous
object/bitcode is copied without running the backend. Thus every input
that can affect a repartitioned object must have been read inside that
CGU's `with_task`, or reuse can be wrong.

A backend-owned global plan makes each object's contents depend on facts
outside its own upstream CGU. Those dependencies can be recorded honestly
(read the whole partition and every relevant `items_of_instance` query in
each compile task), but then incremental reuse degrades toward
any-change-invalidates-everything. Existing xcgu already moves in that
direction: `mono_table` reads `collect_and_partition_mono_items` and the
transitive use closure from inside module generation. This is not a hard
correctness blocker if all reads are inside `with_task`; it is a hard
performance/design tension. For the first prototype, repartitioning is
explicitly non-incremental unless evidence says otherwise.

A second incremental hazard is behavioral dependence on process-global
state/environment. The dep graph does not know `PLIRON_*` knobs. That is
already true for this backend and is handled operationally by the keyed
backend path, but it remains outside rustc's reuse model.

### 4. Linkage/visibility are consumed outside object emission

The partition's `MonoItemData` is not private backend advice. In
particular `back/symbol_export.rs` reads all CGU items and exports only
entries whose partition data says `Linkage::External` and whose visibility
is sufficient. Those exported symbol tables are encoded for downstream
crates and influence what monomorphizations downstream rustc believes can
be reused from this crate.

Consequences:

- The backend may make a symbol *less* visible only when nothing outside
  the object can require it. Otherwise metadata says a symbol exists but
  the object does not export it.
- The backend may make a symbol *more* visible for crate-local linkage
  repair (the existing xcgu hidden-external homes), because hidden-external
  is still global for static linking but not exported from a DSO.
- It must not reuse a dependency crate's canonical symbol for a downstream
  home. That was the 2026-12-06 archive collision. Correct ownership must
  be keyed by crate identity/instantiation, not just symbol text.
- Explicit `#[linkage]`, `#[no_mangle]`, `#[link_name]`, weak lang items,
  externally implementable items, std-internal symbols, naked functions,
  `#[used]`, FFI/non-Rust ABI entry points, and globals are not freely
  repartitionable/copyable. They are interface facts, not optimization
  opportunities.

`mono_item_linkage_and_visibility` itself is in `rustc_monomorphize` and
not a backend hook. The backend cannot change what downstream metadata
thinks unless it either preserves the externally visible subset of
upstream's decisions or replaces/overrides additional query/provider
behavior (`CodegenBackend::provide` exists and is already used by pliron,
but exported-symbol providers are subtle and crate-wide).

### 5. Exactly-once items stay exactly-once

Statics, `global_asm!`, entry points, naked/extern-indicator functions,
and explicit-linkage items have exactly-once or user-visible symbol
semantics. A flattened pool may move some of them between fixed slots in
principle, but a spike gets no value from doing so. The safe initial rule
is: pin all non-copyable/exactly-once/interface items to their upstream
slot; repartition only ordinary Rust-ABI function bodies and compiler
shims with no explicit symbol interface.

### 6. Thin/fat LTO are module-shape aware

Pliron's fat LTO is a relocatable link of native CGU objects plus objects
extracted from upstream rlibs. It mostly does not care which upstream CGU
object held which body, because everything is linked together. Thin-local
LTO is different: rustc serializes one module per CGU, waits for all
`optimize` calls, then runs backend thin handling per module. Pliron's
`PLIRON_XFACTS_ALL` uses that barrier as its cross-CGU facts barrier and
carries held cgupool keys in serialized modules.

A repartition that preserves slot count/names is compatible in shape with
both paths. A repartition that emits empty slots or changes module count
needs explicit LTO auditing. Cross-crate ThinLTO is already unsupported
and fat LTO is native-object-only, so no new upstream-style IR merging
constraint appears; the hard constraint is artifact shape and the barrier.

## What is soft

- Which ordinary Rust-ABI function body is codegened in which module. The
  builder already handles cross-CGU references by declaring imports.
- MIR size-based grouping heuristics. They are advisory performance data,
  not semantics.
- Local-copy duplication. Rustc itself duplicates `LocalCopy` mono items
  across CGUs; duplicating or eliminating additional internal copies is a
  backend optimization decision if symbol ownership stays correct.
- Internal optimization scope. A CGU can contain arbitrary subsets of the
  crate as long as externally required definitions exist exactly once.
- The order of items inside a module. It affects determinism/performance
  but is backend convention.

## Existing pliron machinery this would subsume

The current implementation already crosses the CGU boundary in three
different places:

1. `src/xcgu.rs` reads the whole upstream partition and use closure to
   choose extra local copies, computes promoted/home symbols, and elects
   homes for rustc's `inlined` CGU-private copies.
2. `src/xcgu_share.rs` builds body templates once per crate and replicates
   them into CGU contexts, with a mutex because pliron contexts are not
   concurrently readable.
3. `src/cgupool.rs` defers optimization/lowering and performs cross-CGU
   facts publication/adoption by ordinal.

These are workaround-grade because ownership is split: rustc's partition
says where mono items and linkage start; xcgu then guesses which copies
exist, where homes are, and which definitions may be promoted; lowering
finally emits binding decisions. The linkage bug fixed on 2026-12-06 was
not a local mistake in one pass; it was a predictable result of copy
visibility having two owners. A backend-owned plan should make that class
impossible by construction: one table decides, for each crate-local
emitted symbol instance, owner slot, linkage, visibility, and whether each
non-owner occurrence is a body, import, or absent.

## Feasible spike shape

The narrow feasible seam is:

1. Keep `base::codegen_crate` and therefore fixed slot names/count.
2. Build a crate-wide plan once per crate from the already materialized
   partition:
   - flatten `(MonoItem, upstream-slot, MonoItemData)` occurrences;
   - pin exactly-once/interface items to their upstream slots;
   - elect exactly one definition owner per movable function symbol;
   - assign movable roots across the existing slots with a simple greedy
     size-balanced algorithm (a placeholder for a real backend cost model);
   - keep or explicitly classify local-copy occurrences rather than letting
     upstream `inlined=true` silently imply emission semantics.
3. In `module_codegen`, emit the plan's items for this slot instead of
   `cgu.items_in_deterministic_order(tcx)`.
4. Initially declare incremental unsupported: if `tcx.sess.opts.incremental`
   is set and repartitioning is requested, either disable repartitioning or
   fatal; do not silently risk reuse.
5. First proof decision: correct-by-construction home/copy ownership,
   including the dependency-concrete-item rule from the 2026-12-06 fix.
   Cost-aware grouping is only there to prove contents can move; it is not
   the performance claim.

This avoids replacing rustc's driver and is small enough to spike. It does
not answer whether changing the number of CGUs is worthwhile; that is a
later custom-driver experiment.

## Dead ends / non-shortcuts found before coding

- “Just use different CGU contents” without pinning entrypoint ownership
  loses the C main wrapper.
- “Just make all duplicate copies hidden-external” reproduces the archive
  duplicate-symbol bug; hidden is not local.
- “Just internalize everything duplicated” breaks weak/std-internal/EII
  and downstream generic reuse cases.
- “Just replace the shared driver” is possible at the trait boundary but
  is not minimal: the async coordinator, incremental artifact cache, LTO
  dispatch, and output artifact behavior are all `pub(crate)` details of
  rustc_codegen_ssa.
- “Postpone all dedup until after inlining” is attractive because survival
  is real backend cost knowledge, but object linking still needs one owner
  decision before independent CGUs lower symbols. The cgupool xfacts
  barrier is a possible future decision point, not a free one.

## Evaluation hooks to preserve

The spike should be measurable even if the first plan is conservative:

- object size and duplicate symbol census per CGU (`nm`/LLVM object tools);
- exact-instruction held-out comparison for `PLIRON_REPART` on/off once
  quiet-machine methodology is appropriate;
- compile-time phase rows (`PLIRON_MODGEN_FILE`, cgupool timings);
- `tests/xcgulink` as the archive-link correctness oracle;
- an opt-in dump of the plan (`PLIRON_REPART_DUMP` or tracing) listing
  owner slot, copy slots, linkage and reason for each movable symbol.

## Open questions for the prototype

- Can planned root movement coexist with the existing xcgu copy analysis,
  which is upstream-membership-based, or must the first prototype pin xcgu
  copy placement and only centralize mono-copy ownership?
- Which exact attribute set must be pinned beyond the current
  `xcgu::copyable` exclusion list?
- Does a valid empty object work on all three object formats if greedy
  grouping leaves a slot empty? (The first plan should avoid empty slots
  instead of answering this.)
- Can incremental reuse remain useful if the plan records only per-slot
  input edges, or does any global plan inherently invalidate all slots?
  This needs an experiment, not intuition.

## Prototype state later on 2026-12-07

A first end-to-end seam prototype exists behind explicit opt-in
`PLIRON_REPART=1` (`src/repart.rs`). It keeps rustc's CGU count and object
names, flattens ordinary non-inlined function roots into one pool, pins
interface/exactly-once items, and greedily reassigns movable roots over the
same slots using rustc's MIR size estimate. `PLIRON_REPART=identity` keeps
upstream placement while using the same ownership tables. The mode is
inactive for incremental compilation, wasm targets, blind `PLIRON_DEVIRT`
builds (whose target promotion table is still upstream-shaped), and one-CGU
crates.

### The important new feasibility fact

The first naive version moved only roots. It failed at link time with
undefined internal symbols: upstream's `inlined=true` local copies are not
optimization decoration, they are part of how the upstream partition makes
every object self-contained. Moving a root can carry a reference into a
slot that never needed that copy before. Therefore “treat the partition as
advisory” is impossible unless copy placement is owned at the same time;
there is no correct root-only repartitioning layer.

The prototype therefore adds a required-copy closure after root placement:
for every body assigned to a slot, walk `items_of_instance`, keep bodies
already present or linkable, and materialize missing copyable Rust-ABI
callees as explicit internal local copies. The copy predicate is split from
xcgu's profitability heuristic: coldness and size do not make a required
copy illegal, while non-Rust ABI, explicit symbol interface, naked/used/
allocator/thread-local/EII/std-internal items do. Statics and `global_asm!`
cannot be copied; hitting an unrepresentable dependency currently abandons
all movement for the crate rather than risking a wrong object. That
all-or-nothing fallback is deliberately conservative spike behavior, not a
design recommendation.

### Ownership failure reproduced, then removed by construction

The first closure version linked but produced duplicate strong hidden
symbols in some configurations. The cause was exactly the split-ownership
hazard this spike is meant to expose: xcgu's `dep_promoted`/copyable
promotion scans still reasoned over upstream membership, while the backend
plan had created additional planned copies. Several objects then promoted
their own copy of the same symbol hidden-external. In repartitioned mode
the prototype now bypasses those scans; mono-copy promotions come only
from the plan-aligned `inlined_home` owner table. Non-owner planned copies
are marked as copy occurrences and sent back to the owner after inlining.
Blind devirt keeps its own upstream-shaped promotion table, so the two
experiments are disjoint for now. This is the small but real
ownership-seam proof: placement, copy occurrence, promotion, and home
election now come from one table.

Concrete dependency items remain pinned and are never elected as downstream
hidden-external homes. `tests/xcgulink` passes with `PLIRON_REPART=1`,
including its direct two-object relocatable-link oracle.

### Correctness evidence collected

All of these were run non-incrementally on macOS/aarch64 with the debug
backend:

- `test.sh --only=repart`: passes. The stanza requires the trace oracle
  that at least one movable root changed slots, runs `tests/xcguhome`
  output unchanged, and reruns the xcgulink archive-link oracle under
  `PLIRON_REPART=1`.
- `PLIRON_REPART=1 test.sh --only=xcgulink,xcgurot,xcgufnptr,asm,unwind`:
  passes.
- `PLIRON_REPART=1 test.sh --only=lto,debuginfo,dbgnested,o0std`: passes.
- `PLIRON_REPART=1 PLIRON_CGUPAR=0 test.sh --only=std,xcgulink`: passes,
  so the seam is not dependent on the pooled finishing path.
- `PLIRON_REPART=1 test.sh --only=pgo,repart`: passes, including the
  profile-generate/use loop. `-Clto=thin` on the small repartitioned test
  also links and runs, but rustc downgrades it to pliron's fat-LTO path
  with the existing “ThinLTO is not supported” warning, so true thin LTO
  remains unproven rather than validated.
- `tests/xcguhome` with `-C codegen-units=8`: 13/21 movable roots were
  reassigned and output matched the oracle.
- `tests/std` with `-C codegen-units=8`: 303/337 movable roots were
  reassigned and the binary ran successfully.
- memchr 2.8.3 `cargo test --release` through `harness/crates.py` under
  `PLIRON_REPART=1`: stock 136/0, pliron 136/0, no pliron-only failures.
  With `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=8` the result was again stock
  136/0, pliron 136/0, no pliron-only failures. A separate forced
  `-C codegen-units=8` lib build reassigned 96/123 movable roots.
- Incremental probe: with `-C incremental=...`, `PLIRON_REPART=1` emits no
  repartition plan and the output remains correct; this confirms the
  documented disable switch rather than incremental compatibility.
- Identity probe: `PLIRON_REPART=identity` on `tests/xcguhome` reassigned
  0/21 roots, added 0 closure copies, and produced the expected output, so
  the mode is a usable control for separating ownership-table overhead from
  movement.

This is not yet gate evidence for the branch as a whole; it is evidence
that the prototype seam is coherent.

### Measurement hooks and first census

`PLIRON_STATS=1` prints a one-line plan summary (`moved/movable`, slot
count, closure-copy count). `PLIRON_REPART_DUMP=1` adds per-slot item and
MIR-size census lines. `PLIRON_REPART` is intentionally a keyed backend
path input; `PLIRON_REPART_DUMP` is reporting-only and ignored by
`harness/backend_path.py`.

On `tests/xcguhome` with eight forced slots, summing Mach-O `__TEXT` over
objects gave 6,775 bytes for the default backend and 5,609 for
`PLIRON_REPART=1`. This is only a hook sanity check, not a performance
claim: the prototype currently disables speculative xcgu extra copies, so
the comparison confounds ownership/regrouping with a missing optimization.
Likewise the object balance changed (default max/min slot text 2,166/240;
repart 1,247/172), showing that the fixed-slot contents really did move.

The memchr control is more informative because `identity` uses the same
ownership path with no movement. With eight forced slots, memchr's summed
object `__TEXT` was 48,081 bytes upstream, 48,257 with
`PLIRON_REPART=identity`, and 53,026 with `PLIRON_REPART=1` (+9.9% over
identity). Slot text sizes went from upstream `[4872..8496]` and identity
`[4968..8496]` to `[1040, 1203, 2140, 4876, 7521, 8714, 12158, 15374]`:
the naive MIR-size greedy plan both added 146 closure copies and badly
misestimated emitted-text cost. That negative result is useful evidence —
the ownership seam works, but MIR size is not the backend cost model, and
copy cost must be part of placement rather than repaired after it.

### What the prototype does not yet prove

- It does not subsume speculative xcgu copy placement. `extra` copies are
  disabled in repartitioned mode because their input membership is still
  upstream-shaped. The next real step is to express the xcgu fixpoint over
  planned slots, ideally with dense mono-item ids rather than duplicate
  query walks.
- It does not implement a backend cost model. MIR size greedy balancing is
  a wire-format proof. The useful next measurement is survival-weighted IR
  size or post-inline operation count, not more MIR heuristics.
- It does not solve incremental. Honest dependency edges for a global plan
  would likely invalidate all slots on broad input changes; a useful
  incremental design probably needs backend-owned whole-crate work products
  or a custom driver, not piecemeal reuse of upstream CGU objects.
- It does not change slot count or object count. That requires replacing
  more of `rustc_codegen_ssa::base::codegen_crate`/async-codegen behavior.
- It does not yet address fn-ABI-granularity attribute desync. Centralized
  linkage/copy ownership is a prerequisite for owning call rewrites, but
  the prototype does no new call rewriting.
- The all-or-nothing copy-closure fallback is crude. A production-shaped
  algorithm should compute dependency affinity before assignment and move
  or pin strongly coupled roots as a group.

## Spike assessment

For fixed-shape, non-incremental native compilation there is no hard
blocker found. The backend can reinterpret upstream CGUs as object slots,
move ordinary roots, and keep linking correct if — and only if — copy
placement and symbol ownership move behind the same boundary. That “if” is
the main spike result: partitioning cannot be half-owned. The correct lane
is not a small repartitioning patch on top of xcgu; it is a replacement
mono-item ownership plan that xcgu's speculative copies become a client of.

The direction is worth a real lane if the user values the ownership cleanup
and future size/dedup decisions enough to accept a non-incremental-first
design. It is not worth doing as a subtle incremental-compatible patch:
that path appears to preserve the wrong ownership boundary while giving up
most of incremental reuse anyway.
