# 2026-12-06: game_asteroids residual loops and the bunroll-cap probe

PARITY item 2 was reprofiled at dsa `fcdee4d8c6a5` with the lean-cost FP
inlining already default-on. `game_asteroids` was 22.96 ms/call under
LLVM and 25.62 under pliron. The clearest independent self-time row was
`SoftFemSystem::assemble_operator` (+92 ms sampled); the apparent
`ConjugateGradient::solve` regression mostly disappears once LLVM's
separate `BlockMatrix::mul` attribution is added back, and the new
`SkylineCholesky::factorize` row is likewise mostly an inlining
attribution difference.

V8 machine-code profiles say the residual problem is loop structure, not
primarily frame overhead. LLVM's `assemble_operator` was 2,552 sampled
machine instructions with `cmp`/`cbz` loop control under 1%/0.5%; pliron
was 3,760 instructions with `ldurb` 10.3%, `cmp` 9.6% and `cbz` 4.1%.
The hot pliron regions are repeated fixed-trip zero/copy loops and
memory-to-memory matrix shuffling; LLVM leaves more straight-line scalar
f32 arithmetic. Static wasm agreed: LLVM had 3,640 whole-body ops with
258 `f32.mul` and 133 `local.set`; current pliron had more rolled loop
structure and hundreds of extra local/memory moves, even though the small
nalgebra products are now inlined.

A targeted trace (`PLIRON_OPT_FNS=~assemble_operator`,
`pliron::unroll/bunroll=trace`) shows the existing rounds already do
substantial work: the first `unroll` round unrolled 8 loops, the later
`unroll2` rounds unrolled 7 and then 1. The survivors are not a simple
cap problem. Exact `unroll` rejects them on data-dependent interior
branches (`undecided ... brif`), while late `bunroll` rejects them for a
mix of `iv`, `nested`, block-count and body-size reasons. The triangular
outer product nest (`block38` in the traced build) repeatedly survived as
`body`: its pre-clone body is over the 256-instruction late cap.

The bounded experiment was therefore `PLIRON_UNROLL2_BUNROLL=1024` on the
small rapier2d driver. It did flatten more of the nest, but the result
was the wrong trade: `assemble_operator` grew 12,862 -> 13,098 wasm
bytes, the driver module grew 3,674,230 -> 3,701,206 bytes, and the
placement-perturbed driver median got worse, 58.24 -> 59.40 ms (LLVM
48.34; checksums equal). V8 does not reward flattening the whole nest:
LLVM itself keeps 11 loops, and the extra straight-line body costs more
in code size/register pressure than the removed loop control repays.
The cap raise is rejected.

Current interpretation: the next useful lever is selective unrolling or
memory promotion of the small fixed-size zero/copy/matrix loops, not a
larger whole-nest `bunroll` body cap. In particular several survivors
rejected as `iv` are cursor-shaped fixed array loops; teaching late
`bunroll` their induction form (or otherwise exposing their constant
trip without cloning the large outer product body) is the plausible next
step, but it was not implemented in this bounded exploration.

Follow-up IR evidence narrowed the shuffle further. In the final CLIF,
`assemble_operator` still carries hundreds of explicit slots; the live
small-matrix temporaries include a 36-byte slot and a 72-byte aggregate.
One representative 36-byte temporary is written as four f32 values, its
address is passed to a remaining helper call, and the 36-byte result is
then reloaded as integer words and stored into the FEM object. That is
not primarily a loop-unroll failure: the small matrix is materialized in
memory because a helper boundary forces memory representation, after
which copy elision can only shuffle the words. The truer lever is to
inline or scalarize the remaining small fixed-matrix helper calls (and
then let slotprom/loadfwd keep the values in registers); cursor-form
`bunroll` remains useful afterward for the fixed loops, but it is not
the first-order cause of the mem-to-mem traffic.
