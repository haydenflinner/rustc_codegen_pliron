# 2026-12-06 — nalgebra simplified-size cost-model audit

Item 3's original failure mode was re-audited on main. The final wasm is
not by itself decisive — waffle can inline a helper after the IR passes,
too late for the caller's scalarization — so the check used
`PLIRON_REMARKS` from a default-pipeline rapier2d rebuild. There is no
score rejection for the motivating small matrix product at
`assemble_operator`. The remaining fixed-size nalgebra score rejection
there is instead `Matrix<f, 3, 1> - Matrix<f, 3, 1>` (`n=587`, `fp=2`,
`cost=587`, `t=512`), repeated at three sites; the FP-shaped lean-cost
waiver never evaluates it because its rolled loop body carries only two
floating-point ops. In the final wasm `assemble_operator` is 10,136 bytes
and has 15 calls: six cold `panic_bounds_check`, two
`RawVecInner::grow_amortized`, one each of `slice_index_fail`,
`panic_fmt`, `handle_alloc_error`, the three libm trig calls, and
`NeoHookeanConstraint::hessian`. LLVM's 7,209-byte `assemble_operator`
also keeps `hessian` out of line.

Simply lowering the FP shape gate to admit that subtraction was measured
(`PLIRON_INLINE_LEANCOST_FP=2`): the fixed subtraction bodies disappear,
the module shrinks slightly (3,351,782 -> 3,350,787 bytes) and
`assemble_operator` drops 10,136 -> 10,071 bytes, but placement timing
regresses reproducibly with equal checksums — 54.917 versus 56.031 ms in
the first run and 54.561 versus 56.003 ms in the reverse-order repeat
(LLVM about 47.3 ms). The small helper is smaller, but inlining it is a
real runtime loss, so `FP=2` is rejected and the constant-trip/unrolled
shape refinement it would motivate is not a promising lever here.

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
not shippable. The motivating product no longer appears in the IR
rejection evidence, the one smaller remaining fixed-vector subtraction is
a measured loss when admitted, and memory-forwarded scoring is broad
collateral. A constant-trip-loop-at-unrolled-size cost model therefore
has no positive target left in `assemble_operator`; further
asteroids headroom belongs to item 2's residual scalarization, fixed-loop
control, and memory-shuffle investigation rather than to a broader inline
size waiver.
