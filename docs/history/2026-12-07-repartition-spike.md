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
