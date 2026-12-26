# Why cranelift-interpreter is vendored

Vendored from crates.io cranelift-interpreter 0.138.0 because its `step`
matches `Opcode` exhaustively, and the vendored cranelift-codegen adds
`x86_psadbw`, the x86 SHA-NI ops, `ctz_nonzero`, `sdot`/`udot`/`udot_acc`, `vswizzle`/`vswizzle2`, and the x86 immediate 256-bit permutes.
Changes, all in `src/step.rs`:

- arms for those opcodes (marked `PLIRON:`), with the immediate-permute
  arms unimplemented like the other machine-specific x86 shuffle opcodes;
  the dot-product arms
  compute the pairwise/quad sums lane-wise, 128-bit only like the
  rest of this interpreter;
- `vgather`/`vscatter` arms (marked `PLIRON:`): per-lane
  `p + idx[i]*E + off` loads/stores via `checked_load`/`checked_store`,
  sign-extended index math like HW;
- `bitcast` between a scalar and a vector, or between vectors with different
  lane counts, now reinterprets bytes (marked `PLIRON PATCH:`). Upstream
  returned `bitcast.i64x2 (i128)` as a single i64 scalar, which made the
  differential checker report a false miscompile in `vecslot`.
- `calculate_addr` sign-extends the load/store offset immediate to the
  address type (marked `PLIRON:`). Upstream zero-extends it, so a pass
  folding `iadd base, -K` into `load base-K` computed `base + 0xFFFFFF0`
  and produced bogus `heap_oob` traps / wild writes in the differential
  checker. Real codegen sign-extends Offset32. (`stack_addr`'s offset
  path via `sum_unsigned` shares the latent issue; nothing in our
  pipeline emits negative stack-slot offsets yet.)

Used by `pliron-clif-opt`'s differential checker (`src/diffcheck.rs`).
Drop this copy once those opcodes are upstream or no longer vendored.
- `uload32`/`sload32` extend to `i64` (marked `PLIRON:`). Upstream
  extends to the controlling type, which for these two opcodes is the
  *address* type: right with 64-bit addresses, an `I32` result with
  32-bit ones (wasm32), which made the differential checker report
  false miscompiles after the `uload32` step.
- `a64_*` crypto ops (2026-12-22, `src/a64crypto.rs` + the arm in
  `step.rs`): ARM ARM pseudocode for AES, SHA-1, SHA-256, SHA-512 and
  PMULL, checked against Apple M-series hardware on 100k random inputs per
  op when written (and by the `a64crypto` stanza on every run).
- `a64_frinta` (2026-12-23): `f32::round`/`f64::round` of the operand
  (ties away from zero), the arm next to `Nearest` in `step.rs`.
- `a64_frinta` on vectors (2026-12-23): the arm goes lane by lane
  (`unary`).
- `a64_ld3`/`a64_ld4`/`a64_st3`/`a64_st4` (2026-12-23, `step.rs`, ahead of
  `ExtractVector`): element `e` of the interleaved memory goes to (comes
  from) field `e % N`, lane `e / N`; the store reads the vector type with
  `type_of` (a raw `V128` argument reports `I8X16`).
- `a64_isb` (2026-12-25, `step.rs`, the `Fence` arm): no effect a single
  thread can see.
- `a64_fminnm`/`a64_fmaxnm` (2026-12-26, `step.rs`, next to `Fmax`): IEEE
  `minNum`/`maxNum` (one NaN returns the number, both NaN returns `a`,
  `-0`/`+0` canonicalized), scalar and lane-by-lane on vectors.
