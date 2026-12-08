# 2026-12-07: backend-owned repartitioning foundation

This is the production-lane follow-up to the spike map in
`2026-12-07-repartition-spike.md`. The lane is still branch-only and still
non-incremental-first. The first implementation step is ownership
consolidation, deliberately before a cost model: copy closure, home election,
and cross-object linkage are now plan data in repartitioned mode instead of
being re-derived by the xcgu workaround layer at predefinition time.

## Ownership boundary

The backend continues to accept rustc's CGU count and names as object slots.
Inside that constraint the plan owns these decisions:

1. **Placement:** `repart::items` returns the complete item list for each
   slot, including required local-copy closure entries introduced by root
   movement. Speculative xcgu copies remain disabled in this mode; they were
   profitability decisions, not correctness closure, and their input was
   upstream membership.
2. **Home election:** `apply_ownership` runs once over the final planned
   slots before codegen. It elects at most one owner for a shared
   internal/inlined implementation and writes that election directly into the
   owner occurrence's `MonoItemData` as hidden-external.
3. **Copy roles:** the same pass records exact `(slot, symbol)` non-owner
   copies in `home_copies`. Codegen no longer infers “is this occurrence a
   copy?” by comparing a global owner map with the CGU name; it asks the
   plan's exact role table through `repart::home_copy`.
4. **Predefinition:** `predefine_fn` does not consult `xcgu::promoted` when
   repartitioning is active. The linkage in `MonoItemData` is therefore the
   linkage emitted; there is no second owner that can flip a declaration
   after the plan has been validated.
5. **Cross-object linkability:** in repartitioned mode
   `xcgu::home_linkable` delegates to the plan's `linkable` table, computed
   from actual planned definitions rather than upstream CGU membership.

The old xcgu implementation is still the non-repart path. Under
`PLIRON_REPART` its speculative-copy producer returns no extra copies, while
its remaining query entry points are either bypassed or delegated to the
plan. That is the migration shape rather than the final deletion shape.

## Correctness invariants

The ownership plan checks the first invariant before objects are emitted;
the test stanza checks the object-level version again after emission.

- **I1 — one strong definition.** A symbol may have at most one strong
  global definition across the planned slot objects. Internal copies are
  object-local; weak/ODR/linkonce items keep upstream's mergeable semantics.
  `apply_ownership` asserts this over the plan. The `repart` stanza emits
  the slot objects and rejects repeated uppercase bindings across them
  (excluding per-object pliron runtime helper symbols, which are not mono
  items).
- **I2 — dependency canon is never claimed.** A concrete nonlocal
  dependency `Item` instance with empty generic args is never elected as a
  downstream hidden-external home. This is the direct invariant violated in
  the xcgulink bug: hidden controls dynamic visibility only, so the
  downstream strong hidden definition still collided with the dependency's
  archive member at static-link time.
- **I3 — non-owners stay local or become imports.** Only the elected owner
  occurrence may be promoted hidden-external. Non-owner copies start as
  local bodies so inlining can use them, and `home_copies` may erase them to
  imports after inlining. There is no state in which two planned objects
  believe they are both the home of the same strong symbol.
- **I4 — cross-object references use planned definitions.** Devirtualization
  and home conversion consult the plan's linkable table, not upstream
  membership. A reference that leaves an object therefore names a definition
  the same plan actually made visible.
- **I5 — ownership does not key contracts by bare symbol after ABI
  rewriting.** Copy-to-import conversion runs before the ABI-rewriting
  passes. Cross-CGU IPO facts are keyed by `(symbol, printed fn type)`, so
  facts from a type-divergent rewritten copy cannot be adopted by a bare
  symbol declaration. The ownership seam removes symbol-only copy identity;
  it does not replace the ABI passes' own obligation to re-index call operand
  metadata when they rewrite a call.

I5 needs precision because the historical stage2 failure had two nearby
parts. The original `sret2reg`/`dead_args` crash was stale per-operand
`CallInfo` after those passes rebuilt calls; the fix there is necessarily in
the ABI rewrite itself. The ownership boundary can and now does prevent the
related copy/fact confusion: a symbol is not a single contract when copies
can be rewritten differently, and a home import is created before those
rewrites rather than after them. The existing
`xfacts_ignore_type_divergent_copies` unit test covers the type-divergent
fact merge; the repart stanza now also runs the sroa pinned/extent corpus
as an eight-slot repartitioned binary.

## Regression oracles

- `test.sh --only=repart` now checks all of:
  - roots really move and the `tests/xcguhome` program output is unchanged;
  - no duplicate strong mono-item binding appears across emitted objects;
  - the sroa ABI/extent corpus runs under eight-way repartitioning;
  - the `xcgulink` dependency-archive oracle passes, including the direct
    relocatable-object link that failed before the 2026-12-06 fix.
- `cargo test -p pliron-ir-opt --lib xfacts_ignore_type_divergent_copies`
  covers the IPO-fact contract boundary.
- The plan-time assertions are unconditional correctness guards, not
  experiment knobs.

## Measurement hook and first calibration data

`harness/repart_size.py` is the committed comparison hook. It builds a
crate in release mode under `off`, `identity`, and `PLIRON_REPART=1`, using
the keyed backend path for each mode; extracts the resulting rlib; and
reports summed text bytes, per-slot text sizes, object bytes, and duplicate
strong bindings. `identity` is the necessary control because it uses the
same ownership machinery with no root movement.

First memchr 2.8.3 numbers after ownership consolidation:

| mode | text bytes | object bytes | slots |
|---|---:|---:|---|
| off | 26,424 | 241,528 | `[19372, 4788, 1588, 564, 96, 16]` |
| identity | 26,520 | 240,016 | `[19404, 4852, 1588, 564, 96, 16]` |
| repart | 26,592 | 261,504 | `[2776, 228, 812, 9164, 7332, 6280]` |

Thus the naive movement that cost +9.9% text over identity in the spike is
now +72 bytes (+0.27%) over identity after ownership consolidation. That is
not a dedup win: object bytes still grow by about 21.5 KB and the slots are
badly imbalanced. It does show that correct copy ownership repairs most of
the naive prototype's text overhead, while leaving the cost problem exactly
where the spike said it was. The object-byte growth is mostly not code in
this build: the section comparison is `__debug_info` +13,766, `__const`
+2,333, `__debug_line` +2,012, `__debug_ranges` -1,120, `__debug_abbrev`
+404, with `__text` the +72 above.

Two calibration probes are already informative:

- `PLIRON_XCGU_MONOMIN=0` (maximally elect homes, even for small shared
  copies) makes memchr text explode to 60,740 bytes, +129% over identity.
  “More dedup” is therefore not the objective. Small local copies often pay
  for themselves by inlining or enabling local-call optimization, while an
  externally visible elected owner is retained even when every local copy
  inlined away.
- `PLIRON_XCGU_HOME_DATA=1` made no difference on memchr in this build.
  Data-held copies mattered in regex-syntax and remain a cost dimension,
  but memchr does not exercise that part of the tradeoff.

The cost model must therefore predict at least copy survival/inlining
benefit and owner retention cost, not merely duplicated MIR size. Real
post-object text bytes are now measurable through `repart_size.py`; the
missing calibration step is connecting those bytes back to plan items and
copy roles.

## Migration path for speculative xcgu copies

Speculative copies should return as explicit plan decisions, not by
re-enabling the upstream-shaped `xcgu::copies` scan:

1. Represent mono items and body-demand edges once in the plan, ideally with
   dense ids rather than repeated `used` query walks.
2. Measure for each candidate copy: local inlining likelihood/benefit,
   local ABI benefit, probability the body survives optimization, owner
   retention cost, and dedup saving if erased.
3. Let placement choose among `local copy`, `import elected home`, and
   `move owner` with hard visibility constraints applied first.
4. Keep the xcgulink invariants as constraints. They are not costs and must
   not be traded away.
5. Only then retire the non-repart xcgu speculative machinery or reduce it
   to a compatibility mode.

## What remains open

- No production cost model exists yet. The greedy MIR-size grouping is still
  only a movement generator and remains nearly text-neutral at best on
  memchr.
- Incremental compilation, wasm, blind devirt, and LTO interaction remain
  excluded or unresolved as recorded in the spike document.
- The object count and slot names are still upstream-owned.
- The object-byte growth is mostly debug/constant metadata on memchr, but it
  still needs explanation item by item; text alone can hide retained unwind,
  relocations, or dead external bodies.
- The lane's honest success criterion remains measured enablement. Even the
  ownership correctness result is useful if size is neutral, but the current
  branch has not yet demonstrated a size win.

## Item-level calibration, same day

The first calibration pass is now implemented end to end. With
`PLIRON_REPART_DUMP=items` the plan emits one tracing row per planned
function occurrence: slot, symbol, rustc MIR size estimate, inlined/root
state, linkage, visibility, and copy role. `harness/repart_size.py` reads
those rows, extracts the objects, infers per-symbol text bytes from sorted
text-symbol addresses and the object section end, filters Mach-O `ltmp` and
backend helper symbols, and correlates the two size series. The inferred
symbol bytes sum exactly to measured section text on memchr, so the object
side of the comparison is internally consistent; remaining error is padding
or helper bytes being charged to the preceding real symbol.

The memchr answer is decisive enough to falsify MIR-size-with-simple-
calibration as the cost model:

| mode | rows | live rows | all-row Pearson | live-row Pearson | inferred text | section text |
|---|---:|---:|---:|---:|---:|---:|
| identity | 137 | 19 | 0.046 | 0.281 | 26,520 | 26,520 |
| repart | 262 | 21 | -0.003 | 0.054 | 26,592 | 26,592 |

Most planned local copies produce zero object text because they inline away
or are erased: 117 of 120 identity local copies and 241 of 245 repartitioned
local copies. Survival is therefore the dominant first-order variable, and
among the few survivors rustc's MIR size estimate still does not rank
emitted text usefully. Examples include small MIR estimates corresponding
to multi-kilobyte emitted search routines after inlining and optimization.
A calibrated linear scaling of MIR size cannot repair that; the model needs
lowered-size estimation or an optimization-aware proxy, plus an explicit
survival probability for each copy role.

This is a negative calibration result, not a failed measurement hook. It
explains why the greedy movement remains text-neutral rather than winning:
the copies that disappear are free in final text but may have paid compile
time, while the few surviving owners/copies dominate emitted bytes. The next
cost-model input should be measured operation/lowering size before dead-copy
erasure, joined to these post-object bytes by `(slot, symbol)`; copy benefit
must then be modeled as survival-weighted local optimization value minus
owner retention and duplicate emission cost. The hard ownership invariant
still held throughout: duplicate strong mono-item bindings were zero in
every measured mode.
