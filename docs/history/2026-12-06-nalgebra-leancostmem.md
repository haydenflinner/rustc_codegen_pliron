# 2026-12-06 — nalgebra simplified-size cost-model audit

Item 3's original failure mode is no longer present on main. In the
current rapier2d driver (`target/astdrv/warmhotfp2.wasm`, the default
pipeline after `PLIRON_INLINE_HOTWARM=2`), `assemble_operator` is 10,136
bytes and has 15 calls: six cold `panic_bounds_check`, two
`RawVecInner::grow_amortized`, one each of `slice_index_fail`,
`panic_fmt`, `handle_alloc_error`, the three libm trig calls, and
`NeoHookeanConstraint::hessian`. There are no nalgebra product calls;
LLVM's 7,209-byte `assemble_operator` also keeps `hessian` out of line.
The small matrix products the item was written for have already crossed
the boundary. The remaining 1.16x driver gap is downstream memory/control
codegen around those matrices, not a missing product inline.

The memory-forwarding half of the proposed simplified-size cost model was
still given one bounded prototype: `PLIRON_INLINE_LEANCOST_MEM=1`, with
the memory-aware walk confined to the FP-shaped lean-cost waiver so the
V8 size estimate would keep the plain walk. It was not selective. Against
the same driver baseline:

- module: 3,351,782 -> 3,603,140 bytes (+251,358);
- functions changed: 125, with `sweep_time_of_impact_composite`
  +127,531 B and the soft-contacts vertex scan +103,773 B;
- `assemble_operator`: 10,136 -> 10,186 bytes;
- placement timing, equal checksums: 55.037 ms baseline versus 54.622 ms
  with the waiver (LLVM 47.440 ms in the same run).

The broad `PLIRON_INLINE_SPECMEM=1` control showed the same shape
(+237,261 B module, 54.620-54.826 ms across runs). Even if the sub-1 ms
median movement is real, it is bought by flattening large numeric
collision/solver meshes, not by admitting the fixed matrix products; the
cost is far outside the size/performance envelope accepted elsewhere in
this lane. The prototype was reverted and neither knob is flipped or
landed.

Consequence for the worklist: item 3's inlining-cost premise is closed as
reached/refuted. A constant-trip-loop-at-unrolled-size cost model no
longer has its motivating call boundary in `assemble_operator`; further
asteroids headroom belongs to item 2's residual scalarization, fixed-loop
control, and memory-shuffle investigation rather than to a broader inline
size waiver.
