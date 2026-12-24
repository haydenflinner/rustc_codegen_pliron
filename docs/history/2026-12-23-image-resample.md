# image's resampler: where the 69M went (2026-12-23, late)

At c91bf109 image exact was 1.3741x, and `horizontal_sample` (105.0M,
LLVM inlines it) looked like the largest residual. By ELF symbol, steady
state (`--sub`), the resize work is ours 210.4M against LLVM's 141.1M
(LLVM's `resize` 79.7M plus 61.4M that callgrind charges to the
`lanczos3_kernel::call` symbol: the same addresses, both `resize`'s code).
Split by loop:

| piece | trips | LLVM insn/trip | ours | gap |
|---|---:|---:|---:|---:|
| `vertical_sample` tap loop (inlined in `resize`) | 2.368M | 21 | 35 + 5 | +45M |
| `horizontal_sample` tap loop | 2.259M | 12.6 (`ld4`, unrolled 8) / 16 | 14 + 7 | +9M |
| `horizontal_sample` per output pixel | 0.557M | 82 | ~114 | +18M |

The memory pattern is the same on both sides (one strided pixel load per
tap, a row apart in the vertical pass). The vertical gap is shape: LLVM
loads the RGBA8 pixel as one word and SLP-vectorizes its four channels
(`ld1r; ushl; xtn; bic; ushll; ucvtf; fmul; fadd`), we kept four scalar
lanes (`ubfx; uxtb; ucvtf; fmul; fadd` each). `PLIRON_SLP_ACC` did not
take it: the operand column is `fcvt_from_uint.f32` of `i8` values, bytes
of one `i32` word, which no pack read.

## `PLIRON_SLP_BYTES`

A new slp pack (`Pack::WordBytesF32`): a column of four
`fcvt_from_uint.f32(x_k)` where byte 0 of `x_k` is byte `k` of one `i32`
word and its other bytes are known zero becomes `scalar_to_vector`, two
`uwiden_low`s and one `f32x4` `fcvt_from_uint` (`fmov; ushll; ushll;
ucvtf`). The byte tracker (`byte_src`) follows `ireduce`, `uextend`,
whole-byte shifts and `band`/`bor` with constants or with a side whose
byte is known zero; image's lanes go through slotprom's byte inserts
into the loop-carried `channels4` word (`[255; 4]` then a 4-byte copy),
nine levels deep. Lane `k` must be byte `k` (a swapped `bgra` stays
scalar).

Repro (`tests/slpbytes`' `vsample`, 640x480): 1.569G -> 1.075G
instructions (LLVM 0.946G). image exact 332.55M -> 294.70M (**1.3741x ->
1.2177x**), `resize` 105.3M -> 67.4M; checksums unchanged. Held-out exact
against the defaults: blind-sig +0.045% (`montgomery` -12k; allocator
and ChaCha paths), the other seven within 1k instructions.

The vertical loop is now 27 instructions a tap against LLVM's 21. What
is left there: `&data[i..i + 4]` checks `i > i + 4` and `i + 4 > len`
apart (LLVM: one `(i | 3) >= len`, `i` a multiple of 4), the row `left +
i` is rebuilt from the enumerate counter each trip (and the weight
pointer from it too), and `uextend(y) * w + x` is `mov; madd`, not
`umaddl`.

Flipped default on after a clean gate (186 jobs).
