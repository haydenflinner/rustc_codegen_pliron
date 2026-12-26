# Why cranelift-codegen-meta is vendored

Vendored from crates.io cranelift-codegen-meta 0.138.0 so new CLIF
opcodes can be declared. Changes, all in `src/shared/instructions.rs`:

1. `sdot`, `udot`, `udot_acc` pairwise dot-product opcodes (marked
   `PLIRON:`). `sdot`: signed i16xN pairwise dot -> i32xN/2 (x86
   pmaddwd). `udot`: unsigned x * signed y -> i16xN/2 saturating
   (x86 pmaddubsw). `udot_acc`: four-wide u8x4N * i8x4N accumulate
   into i32xN (x86 vpdpbusd); its byte operands are free typevars
   since the 4x lane relation is not expressible with one derived
   typevar level. See cranelift-codegen patch 26 for the x64 rules.

2. `vswizzle`, `vswizzle2` runtime-index swizzle opcodes (marked
   `PLIRON:`). `vswizzle x idx` = `a[i] = x[idx[i] mod N]`;
   `vswizzle2 x y idx` = `a[i] = (x++y)[idx[i] mod 2N]`. The index
   operand is a free typevar (`IdxVec`) — the lane-count/width
   relation to the data vector is enforced in lowering. See
   cranelift-codegen patch 27 for the x64 rules.

3. `vgather`, `vscatter` vector memory opcodes (marked `PLIRON:`).
   `vgather.ty flags p, idx+off` = `a[i] = load(p + idx[i]*E + off)` and
   `vscatter flags x, p, idx+off` = `store(x[i], p + idx[i]*E + off)`,
   where `E` is the lane size of the data vector and `idx` an integer
   index vector (`GatherVec`/`GatherIdx` typevars). `vgather` reuses the
   `Store` instruction format; `vscatter` needed a new `Scatter` format
   (memflags + 3 values + offset32) — see cranelift-reader patch 1 and
   cranelift-codegen patch 28 for the parser/verifier/display arms and
   the x64 rules.

1. `#[inline]` on generated `InstructionData::opcode`, `arguments`,
   `arguments_mut`, `typevar_operand` (`src/gen_inst.rs`). Non-generic
   generated methods don't inline cross-crate in dev builds; these are
   among the hottest calls in the opt pipeline.

4. `x86_pshufb` accepts I8X32 as well as I8X16 (the typevar is now
   `I8x16or32`), matching AVX2's lane-local-in-128-bit-halves semantics.
   Generic `swizzle` remains strict I8X16.

5. `x86_vpalignr`, `x86_vperm2i128`, `x86_vpermq_imm`, and
   `x86_vpshufd_imm` 256-bit immediate-permute opcodes (marked
   `PLIRON:`). These are narrow machine-shaped ops used by pliron's
   immediate 256-bit shuffle recognizer; generic vector shuffles remain
   target-independent. See cranelift-codegen patch 36 for the x64 rules.

6. `x86_vshufpd_imm` and `x86_vblendpd_imm` AVX1 256-bit immediate-permute
   opcodes on `I64x4` (marked `PLIRON:`). Used by pliron's 256-bit shuffle
   recognizer for `_mm256_permute_pd`, `_mm256_movedup_pd`,
   `_mm256_unpacklo/hi_pd`, and `_mm256_blend_pd` without requiring AVX2.
7. `a64_aese` .. `a64_pmull` (2026-12-22, at the end of
   `shared/instructions.rs`, after `black_box`: opcode numbering of
   everything before is unchanged): the aarch64 crypto extension as pure
   CLIF ops, one instruction each in the aarch64 backend
   (`cranelift-codegen/PLIRON_PATCH.md`), semantics in
   `cranelift-interpreter/src/a64crypto.rs`.
- `a64_frinta` (2026-12-23, `PLIRON_A64_FRINTA`; after `a64_pmull`):
  C `round` (ties away from zero) on a 32- or 64-bit float, one `frinta`
  in the aarch64 backend; produced only on aarch64.
- `a64_frinta` on vectors (2026-12-23): the `A64F` type set takes 2 and 4
  lanes too (`f32x2`, `f32x4`, `f64x2`), for loopvec.
- `a64_ld3`/`a64_ld4`/`a64_st3`/`a64_st4` (2026-12-23, `PLIRON_A64_LDN`;
  after `a64_frinta`): aarch64 multiple-structure loads and stores on
  128-bit vectors (`A64V`: 8- to 64-bit lanes). `a64_ldN.T flags p`
  returns N vectors, field `f` lane `k` being element `k*N + f` at `p`;
  `a64_stN a1, .., aN, p` writes the inverse. Produced only by
  pliron-clif-opt's late `ldn` step on aarch64.
- `a64_isb` (2026-12-25, `PLIRON_A64_ISB`; the last op, after
  `a64_st4`): `isb sy`, nullary with `other_side_effects` like `fence`
  (`core::hint::spin_loop` on aarch64); produced only on aarch64.
- `a64_fminnm`/`a64_fmaxnm` (2026-12-26, `PLIRON_A64_FMINMAXNM`; after
  `a64_isb`): IEEE `minNum`/`maxNum` (`fminnm`/`fmaxnm`) on scalar and
  64/128-bit float vectors (`A64FNM`: `f16`/`f32`/`f64`, 1..8 lanes);
  produced only on aarch64.
- `x86_vconcat128`/`x86_vextract128` (2026-12-26, `PLIRON_SIMD_VHALVES`; after
  `a64_fmaxnm`): AVX 128-bit half concatenation (`(i64x2, i64x2) -> i64x4`,
  `vinsertf128`) and half extraction (`(i64x4, imm8) -> i64x2`, 0-op low half /
  `vextractf128` high half).
- `undef` (2026-12-26, `PLIRON_CLIF_UNDEF=1`; after `x86_vextract128`):
  nullary polymorphic unspecified value (never folded to `0`). Lowers to
  zero-byte `GprUninitializedValue`/`XmmUninitializedValue` on x64 and zero
  elsewhere.
