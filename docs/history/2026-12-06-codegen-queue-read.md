# 2026-12-06: codegen queue read after the dims mechanism answer

The standing codegen queue is mostly closed or design-scale. The dims
mode-6 experiment remains bounded but has small expected value: once4 is
already documented opt-in and the upside is a few percent of one wasm
workload plus some CRDT rows. The asteroids thread is attribution-complete
and likewise design-scale.

The better newly tractable item is the duplicate monomorph/xcgu linkage
question exposed while measuring rapier2d exactly: rust-lld rejects the
link because rapier2d and parry2d objects both define small generic
trait-method bodies such as `Triangle::project_local_point_and_get_location`.
That is not just a measurement inconvenience. It sits at the intersection
of correctness debt (callee-side IPO/xcgu audit), code size (duplicate
copies surviving across archives), and the xcgu survivor-aware work that
landed today. `src/context.rs` already has a deliberate rule that only a
promoted item's home definition may become hidden-external and extra CGU
copies stay internal; the rapier/parry duplicate means either that rule
is not covering this shape or the emitted linkage/visibility does not
match it. A bounded first step is to reproduce with one small generic
across two crates and inspect the object binding (`nm`/`readelf`) before
touching policy.

Recommendation: take that linkage audit before dims mode 6. It is
cleanly pausable: the reproduction and object-binding evidence are useful
even if the fix waits for tomorrow's flip/parity evidence.
