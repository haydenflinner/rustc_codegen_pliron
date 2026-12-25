# aarch64 LLVM intrinsics: what the backend does with each

stdarch's `aarch64` and `arm_shared` modules name 2,772 `llvm.aarch64.*`
intrinsics (`link_name`s, 2026-12-22). A call to one goes, in order, to:

1. a lowering in `src/simd.rs` (`llvm_x86_intrinsic`, which despite its
   name also takes the aarch64 names below): CLIF ops, inline;
2. else a stub function `__pliron_<name>` (`src/asm.rs`
   `llvm_intrinsic_stub`), whose body is `aarch64_stub_body`'s assembly:
   correct, but a call per use, and nothing optimizes across it
   (`pliron-clif-lower/src/lower.rs` `neon_pairwise` turns a few stub
   calls back into CLIF);
3. else a stub whose body is `brk #1`: the program traps (SIGTRAP) when it
   gets there. Since 2026-12-22 the compile says so: one warning per name
   per crate ("rustc_codegen_pliron has no lowering for the intrinsic
   `...`: every call to it executes `brk #1` and traps at run time"), an
   error under `PLIRON_INTRINSIC_FATAL=1`. x86-64's fallback is `ud2`,
   reported the same way. Stanza `trapwarn`.

## Inline (no call)

| family | names | since |
|---|---|---|
| AES `aese` `aesd` `aesmc` `aesimc` | 4 | 2026-12-22, `PLIRON_A64_CRYPTO` |
| SHA-1 `sha1c/p/m/h/su0/su1` | 6 | 2026-12-22, `PLIRON_A64_CRYPTO` |
| SHA-256 `sha256h/h2/su0/su1` | 4 | 2026-12-22, `PLIRON_A64_CRYPTO` |
| SHA-512 `sha512h/h2/su0/su1` | 4 | 2026-12-22, `PLIRON_A64_CRYPTO` |
| PMULL `neon.pmull64` | 1 | 2026-12-22, `PLIRON_A64_CRYPTO` |
| SHA3 `eor3s/u`, `bcaxs/u` (4 types each), `rax1`, `xar` | 18 | 2026-12-22, `PLIRON_A64_CRYPTO` (were `brk #1`) |
| `neon.tbl1..4`, `neon.tbx1..4`, `.v16i8` and `.v8i8` | 16 | 2026-12-22, `PLIRON_A64_TBL` (the `.v8i8` ones were `brk #1`) |
| `isb` (`core::hint::spin_loop`) | 1 | 2026-12-25, `PLIRON_A64_ISB`, default on (CLIF `a64_isb`, turned back from the stub call in `lower.rs`) |

The crypto ops are `a64_*` CLIF ops (vendored cranelift-codegen-meta),
one instruction each on aarch64; tbl/tbx are CLIF `swizzle` (`tbl1` is one
`tbl`; `tbl2..4` and `tbx` are a few instructions, where LLVM has one).

## Stubs (a call each)

About 380 NEON names (`neon.umaxp`, `neon.uqxtn`, `neon.pmull.v8i16`,
`neon.rshrn`, ...), the eight `crc32*` and `dmb`/`dsb` (`isb` without `PLIRON_A64_ISB`): see the
match in `aarch64_stub_body`. Each costs a call and its argument moves;
the hot ones are worth an inline lowering (as tbl was for httparse).

## Still `brk #1`

NEON 519 names / 105 ops; other 23; SVE 1806

| NEON op | names | type suffixes |
|---|---:|---|
| `vcmla` | 20 | `rot0.v2f32`, `rot0.v2f64`, `rot0.v4f16`, `rot0.v4f32`, `rot0.v8f16`, `rot180.v2f32`, `rot180.v2f64`, `rot180.v4f16`, `rot180.v4f32`, `rot180.v8f16`, `rot270.v2f32`, `rot270.v2f64`, `rot270.v4f16`, `rot270.v4f32`, `rot270.v8f16`, `rot90.v2f32`, `rot90.v2f64`, `rot90.v4f16`, `rot90.v4f32`, `rot90.v8f16` |
| `ld2` | 15 | `v16i8.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4bf16.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8bf16.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld2lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld2r` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld3lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld3r` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld4lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `ld4r` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st1x2` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st1x3` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st1x4` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st2lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st3lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `st4lane` | 14 | `v16i8.p0`, `v1f64.p0`, `v1i64.p0`, `v2f32.p0`, `v2f64.p0`, `v2i32.p0`, `v2i64.p0`, `v4f16.p0`, `v4f32.p0`, `v4i16.p0`, `v4i32.p0`, `v8f16.p0`, `v8i16.p0`, `v8i8.p0` |
| `vluti2` | 12 | `lane.v16i8.v16i8`, `lane.v16i8.v8i8`, `lane.v8bf16.v4bf16`, `lane.v8bf16.v8bf16`, `lane.v8i16.v4i16`, `lane.v8i16.v8i16`, `laneq.v16i8.v16i8`, `laneq.v16i8.v8i8`, `laneq.v8bf16.v4bf16`, `laneq.v8bf16.v8bf16`, `laneq.v8i16.v4i16`, `laneq.v8i16.v8i16` |
| `suqadd` | 10 | `i32`, `i64`, `v16i8`, `v1i64`, `v2i32`, `v2i64`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `usqadd` | 10 | `i32`, `i64`, `v16i8`, `v1i64`, `v2i32`, `v2i64`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `vcadd` | 10 | `rot270.v2f32`, `rot270.v2f64`, `rot270.v4f16`, `rot270.v4f32`, `rot270.v8f16`, `rot90.v2f32`, `rot90.v2f64`, `rot90.v4f16`, `rot90.v4f32`, `rot90.v8f16` |
| `vcvtfp2fxs` | 10 | `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64`, `v2i32.v2f32`, `v2i64.v2f64`, `v4i16.v4f16`, `v4i32.v4f32`, `v8i16.v8f16` |
| `vcvtfp2fxu` | 10 | `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64`, `v2i32.v2f32`, `v2i64.v2f64`, `v4i16.v4f16`, `v4i32.v4f32`, `v8i16.v8f16` |
| `vcvtfxs2fp` | 10 | `f16.i32`, `f16.i64`, `f32.i32`, `f64.i64`, `v1f64.v1i64`, `v2f32.v2i32`, `v2f64.v2i64`, `v4f16.v4i16`, `v4f32.v4i32`, `v8f16.v8i16` |
| `vcvtfxu2fp` | 10 | `f16.i32`, `f16.i64`, `f32.i32`, `f64.i64`, `v1f64.v1i64`, `v2f32.v2i32`, `v2f64.v2i64`, `v4f16.v4i16`, `v4f32.v4i32`, `v8f16.v8i16` |
| `fmulx` | 9 | `f16`, `f32`, `f64`, `v1f64`, `v2f32`, `v2f64`, `v4f16`, `v4f32`, `v8f16` |
| `sqshlu` | 8 | `v16i8`, `v1i64`, `v2i32`, `v2i64`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `vsli` | 8 | `v16i8`, `v1i64`, `v2i32`, `v2i64`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `fcvtas` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtau` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtms` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtmu` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtns` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtnu` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtps` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `fcvtpu` | 6 | `i16.f16`, `i32.f16`, `i32.f32`, `i64.f16`, `i64.f64`, `v1i64.v1f64` |
| `shsub` | 6 | `v16i8`, `v2i32`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `uhsub` | 6 | `v16i8`, `v2i32`, `v4i16`, `v4i32`, `v8i16`, `v8i8` |
| `vluti4q` | 6 | `lane.v16i8`, `lane.x2.v8bf16`, `lane.x2.v8i16`, `laneq.v16i8`, `laneq.x2.v8bf16`, `laneq.x2.v8i16` |
| `famax` | 5 | `v2f32`, `v2f64`, `v4f16`, `v4f32`, `v8f16` |
| `famin` | 5 | `v2f32`, `v2f64`, `v4f16`, `v4f32`, `v8f16` |
| `fp8` | 5 | `fscale.v2f32`, `fscale.v2f64`, `fscale.v4f16`, `fscale.v4f32`, `fscale.v8f16` |
| `facge` | 4 | `i32.f16`, `i32.f32`, `i64.f64`, `v1i64.v1f64` |
| `facgt` | 4 | `i32.f16`, `i32.f32`, `i64.f64`, `v1i64.v1f64` |
| `frecpe` | 4 | `f16`, `f32`, `f64`, `v1f64` |
| `frecps` | 4 | `f16`, `f32`, `f64`, `v1f64` |
| `frsqrte` | 4 | `f16`, `f32`, `f64`, `v1f64` |
| `frsqrts` | 4 | `f16`, `f32`, `f64`, `v1f64` |
| `frecpx` | 3 | `f16`, `f32`, `f64` |
| `frint32x` | 3 | `v2f32`, `v2f64`, `v4f32` |
| `frint32z` | 3 | `v2f32`, `v2f64`, `v4f32` |
| `frint64x` | 3 | `v2f32`, `v2f64`, `v4f32` |
| `frint64z` | 3 | `v2f32`, `v2f64`, `v4f32` |
| `raddhn` | 3 | `v2i32`, `v4i16`, `v8i8` |
| `rsubhn` | 3 | `v2i32`, `v4i16`, `v8i8` |
| `bfdot` | 2 | `v2f32.v4bf16`, `v4f32.v8bf16` |
| `faddv` | 2 | `f32.v2f32`, `f64.v2f64` |
| `fmax` | 2 | `f16`, `v1f64` |
| `fmaxnm` | 2 | `f16`, `v1f64` |
| `fmin` | 2 | `f16`, `v1f64` |
| `fminnm` | 2 | `f16`, `v1f64` |
| `fmlal` | 2 | `v2f32.v4f16`, `v4f32.v8f16` |
| `fmlal2` | 2 | `v2f32.v4f16`, `v4f32.v8f16` |
| `fmlsl` | 2 | `v2f32.v4f16`, `v4f32.v8f16` |
| `fmlsl2` | 2 | `v2f32.v4f16`, `v4f32.v8f16` |
| `ld1x2` | 2 | `v4bf16.p0`, `v8bf16.p0` |
| `ld1x3` | 2 | `v4bf16.p0`, `v8bf16.p0` |
| `ld1x4` | 2 | `v4bf16.p0`, `v8bf16.p0` |
| `ld3` | 2 | `v4bf16.p0`, `v8bf16.p0` |
| `ld4` | 2 | `v4bf16.p0`, `v8bf16.p0` |
| `scalar` | 2 | `sqxtn.i32.i64`, `uqxtn.i32.i64` |
| `sdot` | 2 | `v2i32.v8i8`, `v4i32.v16i8` |
| `sqabs` | 2 | `i32`, `i64` |
| `sqadd` | 2 | `i32`, `i64` |
| `sqdmull` | 2 | `v2i64`, `v4i32` |
| `sqrshl` | 2 | `i32`, `i64` |
| `sqsub` | 2 | `i32`, `i64` |
| `st2` | 2 | `v4f16.p0`, `v8f16.p0` |
| `st3` | 2 | `v4f16.p0`, `v8f16.p0` |
| `st4` | 2 | `v4f16.p0`, `v8f16.p0` |
| `udot` | 2 | `v2i32.v8i8`, `v4i32.v16i8` |
| `uqadd` | 2 | `i32`, `i64` |
| `uqrshl` | 2 | `i32`, `i64` |
| `uqsub` | 2 | `i32`, `i64` |
| `usdot` | 2 | `v2i32.v8i8`, `v4i32.v16i8` |
| `abs` | 1 | `i64` |
| `bfcvt` | 1 | — |
| `bfcvtn` | 1 | — |
| `bfcvtn2` | 1 | — |
| `bfmlalb` | 1 | — |
| `bfmlalt` | 1 | — |
| `bfmmla` | 1 | — |
| `fabd` | 1 | `v1f64` |
| `fcvtxn` | 1 | `v2f32.v2f64` |
| `fmaxnmv` | 1 | `f32.v2f32` |
| `fmaxv` | 1 | `f32.v2f32` |
| `fminnmv` | 1 | `f32.v2f32` |
| `fminv` | 1 | `f32.v2f32` |
| `smmla` | 1 | `v4i32.v16i8` |
| `sqdmulls` | 1 | `scalar` |
| `sqshl` | 1 | `i64` |
| `sqshrn` | 1 | `i32` |
| `srshl` | 1 | `i64` |
| `ummla` | 1 | `v4i32.v16i8` |
| `uqshl` | 1 | `i64` |
| `uqshrn` | 1 | `i32` |
| `urshl` | 1 | `i64` |
| `usmmla` | 1 | `v4i32.v16i8` |

| other | names |
|---|---|
| `addg` | `llvm.aarch64.addg` |
| `crypto.sm3partw1` | `llvm.aarch64.crypto.sm3partw1` |
| `crypto.sm3partw2` | `llvm.aarch64.crypto.sm3partw2` |
| `crypto.sm3ss1` | `llvm.aarch64.crypto.sm3ss1` |
| `crypto.sm3tt1a` | `llvm.aarch64.crypto.sm3tt1a` |
| `crypto.sm3tt1b` | `llvm.aarch64.crypto.sm3tt1b` |
| `crypto.sm3tt2a` | `llvm.aarch64.crypto.sm3tt2a` |
| `crypto.sm3tt2b` | `llvm.aarch64.crypto.sm3tt2b` |
| `crypto.sm4e` | `llvm.aarch64.crypto.sm4e` |
| `crypto.sm4ekey` | `llvm.aarch64.crypto.sm4ekey` |
| `fjcvtzs` | `llvm.aarch64.fjcvtzs` |
| `frint32x` | `llvm.aarch64.frint32x.f64` |
| `frint32z` | `llvm.aarch64.frint32z.f64` |
| `frint64x` | `llvm.aarch64.frint64x.f64` |
| `frint64z` | `llvm.aarch64.frint64z.f64` |
| `gmi` | `llvm.aarch64.gmi` |
| `hint` | `llvm.aarch64.hint` |
| `irg` | `llvm.aarch64.irg` |
| `ldg` | `llvm.aarch64.ldg` |
| `rndr` | `llvm.aarch64.rndr` |
| `rndrrs` | `llvm.aarch64.rndrrs` |
| `stg` | `llvm.aarch64.stg` |
| `subp` | `llvm.aarch64.subp` |

SVE (1806 names, 436 ops; the backend has no SVE at all): `ld1` 45, `ldff1` 45, `st1` 45, `ldnt1` 29, `stnt1` 29, `dup` 19, `clasta` 14, `clastb` 14, `ldnf1` 13, `sqdecp` 11, `sqincp` 11, `trn1` 11, `trn2` 11, `uqdecp` 11, `uqincp` 11, `uzp1` 11, `uzp2` 11, `zip1` 11, `zip2` 11, `sqadd` 8, `sqsub` 8, `uqadd` 8, `uqsub` 8, `whilege` 8, `whilegt` 8, ...

How the list was made: every `link_name = "llvm.aarch64..."` in
`library/stdarch/crates/core_arch/src/{aarch64,arm_shared}` of the pinned
toolchain's `rust-src`, run through a copy of `aarch64_stub_body`, minus the
names `src/simd.rs` lowers. A name here is reached only if a crate calls
the intrinsic on a path the compiler instantiates; crates that probe CPU
features at run time (`is_aarch64_feature_detected!`) can carry such a
path and never take it.
