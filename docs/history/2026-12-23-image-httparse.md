# 2026-12-23: image's png filters, httparse's byte scan

Follow-up to `2026-12-22-png-filter-vec.md` (SELKNOWN_IMPL,
VEC_SHORTUNROLL, VEC_XARGS, default on: image 2.428x -> 2.298x).

## Is the png genus a mixed-width problem?

Mostly no. The 2026-12-22 note guessed that Avg, Paeth and `sum_buffer`
widen through `u16`/`u64` and that loopvec needed a mixed-width body
(widen, compute, narrow). Reading png 0.18's code says otherwise:

- **Avg** is `(a & b) + ((a ^ b) >> 1)` on `u8`, the overflow-free
  halving add. Pure `u8`. Its 32-byte chunk loop already vectorized
  (10 vector ops); the per-row remainder loop fails "non-linear param"
  and needs `PLIRON_SELKNOWN_COND`, which costs blind-sig +9.6%.
- **Paeth** (`filter_paeth_fpnge`, the encoder's form) is
  `max(b,c) - min(b,c)` absolute differences and a mask select, all on
  `u8`. Its only blocker was `(a < c) == (c < b)`: an `icmp eq` of two
  masks, which loopvec did not know is itself a mask.
- **`sum_buffer`** sums `(b as i8).unsigned_abs()` into a `u64`. loopvec
  has supported widening reductions (`Reduc.widen`, `u8 -> u64` through
  `uaddlp` chains) for a long time. The blockers were an abs triangle
  ifconv left as a branch, no `iabs` lane op, and a trip count of
  `(p + 32) - p` that the constant-trip rules could not read.

So the png filters needed three small loopvec facts and one ifconv
shape, not a structural project. Mixed-width bodies (`u8` loads widened
to `u16` arithmetic and narrowed back for the store) remain a real gap
for other code, such as `CicpRgb::cast_pixels_by_layout` below. None of
image's png filter hot paths needs them.

## The four knobs (opt-in)

- `PLIRON_VEC_MASKCMP`: `icmp eq|ne` of two masks is a mask
  (`loopvec.rs`, the `can_vec`/`masks` propagation). Emission needed no
  change. `paeth` is 45 vector ops.
- `PLIRON_IFCONV_TRI`: `brif c, T, J(x)` with `T -> J(y)` and `J` a pure
  forwarder. `resolve_arm` walked both arms through `J` to the loop
  header: a chained fold, which the `flat_loop` gate refused, so the
  near merge was never tried. The new form merges at `J`, under the same
  `flat_loop` gate. A first version without the gate if-converted
  brotli's `is_mostly_utf8` ASCII fast path (a predictable branch in a
  branchy loop): rust-compression +0.93% exact.
- `PLIRON_VEC_IABS`: `iabs` is a lane op (NEON `abs`, x64 128-bit
  `pabs*`, wasm `i8x16.abs`; not in AVX2 wide mode).
- `PLIRON_VEC_TRIPLIN`: `loopidiom::ins_eval_lin` folds a difference of
  two offsets of one value (`base + k` linear forms) for the
  `SHORTUNROLL`/`XARGS` constant-trip checks.

`sum_buffer` (aarch64) is now `ldp q; abs.16b; uaddlp.8h; uaddlp.4s;
uaddw/uaddw2.2d` per 32 bytes.

### Numbers

image (popular, exact instructions per iteration, aarch64-linux-musl
callgrind): 2.298x -> 2.058x with `MASKCMP` alone, 1.961x with all four
(474.55M against LLVM's 242.02M). `png::filter::filter` (the adaptive
`sum_buffer` scoring) +24.6M -> +0.95M against LLVM; `filter_internal`
left the top of the table.

Held-out exact (all four on, against default): regex -0.071%, html
+0.020%, json +0.001%, compression/pulldown/protobuf/blake3 within 20
instructions, blind-sig within its noise (two default runs differ by
0.1%; the knobs read -0.2% in one run and +0.15% in another).

Corpus replays (`PLIRON_VERIFY=full --check`): std and clcg (every 2nd)
identical to default. Stanza `pngfilt`: png 0.18's real `avg`, `paeth`
and `sum_buffer` against scalar models (bpp 1/3/4/8, lengths 0..300),
at -O and -O0 under each knob; on aarch64 `paeth` has `cm*.16b` and
`sum_buffer` `abs.16b` with the knobs.

## What is left in image (1.961x)

By function, against LLVM (exact, per iteration):

| function | gap |
|---|---|
| `horizontal_sample` (inlined into `resize` by LLVM) | +105M net |
| `CicpRgb::cast_pixels_by_layout` | +61.3M |
| `fdeflate` `read_compressed` | +20.3M |
| `png::filter::paeth::unfilter` | +19.4M (1.85x) |
| `gaussian_blur_indirect_impl` | +10.4M |
| `roundf` (libm call) | +6.0M |

- `paeth::unfilter` is serial across pixels (each output feeds the next
  pixel's `a`). LLVM's lead is SLP over the 3 or 4 channels. That is our
  `slp` pass's territory, not loopvec's.
- `roundf`: `f32::round` is a libm call from `intrinsic.rs`; LLVM emits
  `frinta` on aarch64. An `a64_frinta` CLIF op (meta, MInst rounding
  mode, emission, interpreter for diffcheck) would remove the call. Not
  done: 1.3% of image.
- `uaddlp` stubs (simd-adler32, 0.27M): still calls.

## httparse (1.495x)

Attribution (exact, steady-state iterations): 94.5% of the gap is in
`parse_headers_iter_uninit`. By source line, the top entries (option.rs
`copied` 14M, `NonNull::add` 6.5M, `NonNull::eq` 4.9M, `enumerate` 2.5M,
`to_ne_bytes` 2.6M, about 34M together: 70% of the gap) are one loop:
`simd/neon.rs` `offsetnz`'s `clz`,
`for (i, b) in x.to_ne_bytes().iter().copied().enumerate() { if b != 0
{ return i } }`, inlined four times (name/value, low/high half). LLVM
unrolls it fully into a branchless `tst`/`csel` chain. We stored the
`u64` to the stack and ran a 5-instruction byte loop.

`unroll`'s trip walk had two problems with it:

1. Slice-iterator trips need `p == end` decided by offsets of one base
   (`PLIRON_UNROLL_SYM`, wasm-only as a measurement boundary).
   `PLIRON_UNROLL_SYM_NATIVE=1` turns it on for native too.
2. The data exit (`b != 0`) is undecidable, and the walk kept an
   undecided branch only when its other side traps (`UNROLL_GUARD`).
   `PLIRON_UNROLL_EXITS=<n>` keeps up to `n` exits (`keep_exit`). Loop
   values used past the loop are handled by `close_exits`:
   - a dedicated exit block (every predecessor in the loop) gets a
     parameter per value its region reads, and each copy's exit edge
     passes its own value;
   - a value every exit sees as one outside value (a parameter the loop
     passes along unchanged) is that value;
   - a use that no kept exit reaches (the exhausted path) takes the last
     trip's value, as before.

`clz8` alone: 36 instructions, no frame, one `lsr; tst; b.ne` per byte.
httparse exact 1.495x -> 1.409x (141.50M against 100.40M); checksums equal
LLVM's. Three of the four inlined copies unroll. The others carry the
last byte into a merge of a kept exit and the final path (`v627` in
`block396`), which needs SSA repair through the merge. The rest of the
gap is the scalar loops' cursor handling (`iter.rs:90/128/180`, the
`lib.rs:97` token table) and the parse driver.

Correctness: stanza `unrollexit` (clz, index plus running sum, two exits
to different places, `position` into a join, an inner fixed loop under a
runtime one, a carried last byte) at -O/-O0 against stock and models.
Corpus std/clcg/chrono replays are identical to default with the knobs
on.

Held-out and popular numbers for `UNROLL_EXITS`: see below.
