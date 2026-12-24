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

## `PLIRON_SATCLAMP`: the per-pixel conversion

`horizontal_sample`'s per-pixel tail (556,800 outputs) ran about 114
instructions against LLVM's 82. Per channel `NumCast::from(FloatNearest(
clamp(t, 0.0, 255.0)))` is `f > -1.0 && f < 256.0` then `f as u8`, which
lowering makes `ireduce.i8(umin(umax(fcvt_to_uint_sat.i32 f, 0), 255))`.
No pass folded `umax v, 0` (an identity on unsigned values; the egraph
has no such rule), and the `umin` is redundant under the dominating
`f < 256.0`. Step `satclamp` (after `demanded`) removes both: the `umin`
when a dominating edge implies `f < C` (or `f <= C`, or the complement
on an else edge) with `C <= K + 1`; NaN converts to 0, so unordered
outcomes do not matter. `fcvtzu; cmp; csel; cmp; csel` is one `fcvtzu`.

Repro (`clamp; round; as u8` on four floats): 151.8M -> 131.7M
instructions (LLVM 120.8M). image exact 294.70M -> 282.71M (**1.2177x ->
1.1681x**): `horizontal_sample` 105.0M -> 94.4M, `gaussian_blur` and
`cast_pixels_by_layout` a little smaller too. Held-out: blind-sig
-0.176%, the other seven within 1k.

Still in that tail: the float constants 255.0 and 256.0 are
rematerialized (`mov w, #imm; fmov s, w`) at every use, four times a
pixel; LLVM keeps them in registers. And `clamp`'s `t < 0` stays a branch
(LLVM: `fcsel` twice, the select on `t < 0` after `frinta`).

## `PLIRON_ELABKEEP_FC` and `PLIRON_RANGECHK`

The constants: the elaborator rematerializes a constant at each use and
`ELABKEEP_C2` (integers) keeps a two-instruction one hoisted; floats had no
such rule. `PLIRON_ELABKEEP_FC` prices `f32const`/`f64const` (zero and
`fmov` immediates cost one) and keeps the rest where the pipeline hoisted
them. Tail repro 131.7M -> 123.7M (LLVM 120.8M); image exact 1.1681x ->
1.1549x (`horizontal_sample` 94.4M -> 91.1M). Held-out compression
-0.032%, the rest within 3k.

The slice checks: `get_pixel`'s `&data[i..i + 4]` is `i > i + 4` (the end
wrapped) and then `i + 4 > len`, two compares and branches to one panic;
LLVM emits `(i | 3) >= len`. That is exact whenever `K` is a power of two
and `i` a multiple of `K`: without wrap `i | (K - 1)` is `i + K - 1`, and
the one `i` whose end wraps, `2^64 - K`, has `i | (K - 1)` all ones. Step
`rangechk` merges the two when the second check's block is reached from
the first only, does nothing else, and fails the same way (the same block,
or identical cold blocks: edge sinking had copied the panic message's two
stores onto each failing edge). Loop rotation had left the `4` a header
parameter every edge passes the same constant; the step reads through
that. Vertical repro 1.075G -> 1.006G (LLVM 0.946G); image exact 1.1549x
-> **1.1077x** (`horizontal_sample` 91.1M -> 85.4M, `resize` 67.4M ->
62.7M, `filter_symmetric_row` 9.1M -> 8.2M). Held-out: blind-sig +0.097%
(allocator and ChaCha paths, `sub2`), the rest within 1.1k.

## Flip

`PLIRON_SATCLAMP`, `PLIRON_ELABKEEP_FC` (vendored default) and
`PLIRON_RANGECHK` are default on after a clean `harness/gate.py`. Together
on top of `SLP_BYTES`: image exact 1.2177x -> 1.1077x; held-out exact
within noise against the previous tag at each step (blind-sig -0.18%,
then +0.10%, both in its allocator/ChaCha paths). PARITY's popular section
now opens with the `81ff714a` table as the current baseline, image's exact
column updated.
