# 2026-12-06: FP-shaped lean-cost inlining

`PLIRON_INLINE_LEANCOST_FP=<n>` is an opt-in shape gate on
`PLIRON_INLINE_LEANCOST`: the callee must carry at least `n` scalar
floating-point arithmetic ops. The count rides the inliner's existing
linear `callee_info` walk and is not even made when the knob is unset.
The point is to keep the nalgebra constant-size-product waiver without
the broad waiver's integer/memory-scaffolding collateral (the 2026-11-29
rejection: narrow game win, mixed rows, +107K package).

Evidence on the wasm kernel module (`harness/v8/variant.sh`):

- default: 153,294 bytes, sha256 `9aa1aa46...`;
- `PLIRON_INLINE_LEANCOST=2`: 152,655 bytes, sha256 `ead05016...`;
- `PLIRON_INLINE_LEANCOST=2 PLIRON_INLINE_LEANCOST_FP=4`: byte-identical
  to default, same sha256.

The rapier2d soft-FEM driver in `target/astdrv` (four squish-style
Neo-Hookean bodies, 60 steps a call, checksums identical) changes from
3,377,927 bytes at default to 3,381,163 with the broad waiver (+3,236)
and 3,381,041 with the FP gate (+3,114): nearly all of the rapier
waiver's accepted callees are the numeric shape, while the kernel
collateral is gone. Four-placement perturbed V8 timing (`--perturb`-style
unused-function and 4-byte-entry grids, median of layout medians):

- LLVM 47.799 ms (47.67..48.25)
- default 59.641 ms (59.43..59.98), 1.248x LLVM
- FP-gated lean-cost 56.348 ms (56.08..56.57), 1.179x LLVM

so the shape gate keeps the documented nalgebra win (about 5.5% on this
driver) without touching the benchmark kernels. `tests/inlinelean` now
mirrors nalgebra's `#[inline(always)]` BLAS helper chain and carries the
same scaffolded product in f32 and i32: with the FP gate the f32 product
is accepted and the i32 one stays a call.
