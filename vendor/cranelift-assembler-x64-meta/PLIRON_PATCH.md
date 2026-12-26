# Vendored cranelift-assembler-x64-meta 0.138.0

Build-time instruction tables for `cranelift-assembler-x64`. Vendored to add
encodings upstream doesn't define; changes are marked `PLIRON:` in source.
Submit upstream once proven, then drop this copy.

1. `src/instructions/avg.rs`: `psadbw`/`vpsadbw` (SSE2 `66 0F F6`,
   VEX.128.66.0F `F6`). The codegen-meta ISLE generator picks these up
   automatically as `x64_psadbw_a_or_avx`.

2. `src/instructions/wide.rs` (new, PLIRON-only): VEX.256 and
   EVEX.512 forms for the wide-vector op set — float add/sub/mul/
   div/min/max/sqrt/fma/round for ps and pd, broadcasts, int
   add/sub/mul/avg/abs/sat/min-max/compares/shifts, vpmovsx/zx
   extends, vpack/vpshufd/vpermps, vmovmsk/vptest, vextract/insert
   lane-chunk ops. Operands use the `xmm_m256`/`xmm_m512` memory
   locations (see cranelift-codegen patch 23/24); byte/word
   512-bit forms are gated `avx512bw`, `vpmullq` on `avx512dq`.

3. `src/instructions/wide.rs`: dot-product family — `vpmaddwd`/`vpmaddubsw`
   Y (avx2) and Z (avx512bw), `vpdpbusd` Y (avx_vnni), H (avx512vnni+vl),
   Z (avx512vnni). Feeds the `sdot`/`udot`/`udot_acc` CLIF opcodes
   (cranelift-codegen patch 26).

4. `src/instructions/wide.rs`: runtime-index permutes — `vpermd`/
   `vpermps` X/Z (avx512f, +vl at 128), `vpermq`/`vpermpd` X/H/Z
   (EVEX reg-index qword permute; avx512f, +vl at 128/256), and
   `vpermt2d`/`vpermt2q`/`vpermt2ps`/`vpermt2pd` X/H/Z two-source
   forms (index is the read-write first operand). Feeds
   `vswizzle`/`vswizzle2` (cranelift-codegen patch 27).

5. `src/instructions/wide.rs`: x86 VSIB gather/scatter — VEX
   `vpgatherdd/dq/qq/qd` + `vgatherdps/dpd/qpd` X/Y (avx2; mask operand
   is declared first since the generated `read_write_xmm` operand
   collector ties a `rw` write to use-index 0) and EVEX
   `vpgather*`/`vgather*`/`vpscatter*`/`vscatter*` H/Z forms (avx512f,
   +avx512vl for ymm-index forms). All `.custom(Encode)` — emitted via
   `emit_vsib` in cranelift-assembler-x64. Feeds `vgather`/`vscatter`
   (cranelift-codegen patch 28).

6. `src/generate/inst.rs`: generated `visit` methods call
   `RegisterVisitor::start_instruction("<table-name>")` before visiting
   operands. This supports exact instruction-aware operand constraint
   selection for x64 allocation-time memory operands
   (`PLIRON_X64_ANYMEM`).

7. `src/instructions/wide.rs`: AVX2 lane/byte permute encodings —
   `vpshufb` Y, `vpalignr` YI, `vperm2i128` YI, and immediate `vpermq`
   YI. These complete the 256-bit encodings needed by the x64 AVX2
   lowering work; the shuffle/permute ISLE users are added incrementally
   with their correctness proofs. The packed-square-root entries use
   opcode 0x51 (0x59 is multiply), lane broadcasts use the architectural
   0x78/0x79/0x58/0x59 opcodes (the 0x7A..0x7D forms are #UD), and
   `vzeroupper` has a zero-operand custom encoding (`C5 F8 77`).

8. `src/instructions/sha.rs` (new, PLIRON-only): SHA-NI
   `sha256rnds2`/`sha256msg1`/`sha256msg2` legacy encodings (`0F 38
   CB/CC/CD`). `sha256rnds2` models its implicit round-key input as the fixed
   xmm0 operand so regalloc sees the xmm0 constraint; the read-write state
   operand is tied to the destination. Adds the `sha` CPU feature to the DSL.

9. `src/instructions/wide.rs`: AVX1-compatible VEX.256 float bitwise and
   shuffle encodings (gated strictly on `avx`, no `avx2`): `vandps`/`vandnps`/
   `vorps`/`vxorps` Y, `vandpd`/`vandnpd`/`vorpd`/`vxorpd` Y, `vperm2f128` YI,
   `vshufpd` YI, and `vblendpd` YI. Feeds AVX1 `ymm` lowering for `f64x4`/`f32x8`
   and `PLIRON_AVX1_YMM=1` (cranelift-codegen patch 37).

10. `src/instructions/wide.rs`: `vfmaddsub213pd` (`66 0F 38 A6 /r`, `W1`) and
    `vfmsubadd213pd` (`66 0F 38 A7 /r`, `W1`) Y forms (gated on `fma`), feeding
    opt-in `PLIRON_X64_FMADDSUB=1` for alternating `fma`/`fneg`/`fma`/`vblendpd`
    complex multiplies.

11. `src/dsl/features.rs`, `src/instructions.rs`, `src/instructions/clmul.rs`:
    `pclmulqdq` feature and `pclmulqdq` (`66 0F 3A 44 /r ib`) / AVX
    `vpclmulqdq` (`VEX.128.66.0F3A.W0 44 /r ib`) encodings, feeding
    `x86_pclmulqdq` (`PLIRON_X64_PCLMULQDQ=1`).
