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

Held-out exact counts with `UNROLL_EXITS=8 UNROLL_SYM_NATIVE=1` against
the default: every program within 700 instructions (compression -609,
html +15, pulldown +5, regex -240, blind-sig -11.8k inside its run-to-run
spread, json +21, protobuf +699, blake3 +1). Corpus replays
(`PLIRON_VERIFY=full --check`): std 3,661 ok / 468 inconclusive, clcg
33,615 / 3,448, chrono 281 / 26, the same rows as the default.

## All six together, and the flip

The wasm bench module with all six: 100,015 -> 99,996 B (grisu
`format_exact_opt` +17 ops, u32 `Display::fmt` -38 ops), kernel times
within noise (geomean 0.891 against 0.892).

`bench/popular/run.py --rounds 3` (macOS, instructions / cycles against
LLVM, default -> all six):

| crate | instr | cycles |
|---|---:|---:|
| ripgrep | 1.0395x -> 1.0391x | 1.046x -> 1.061x |
| rayon | 1.1950x -> 1.1960x | 1.238x -> 1.235x |
| sha2 | 1.5114x -> 1.5115x | 1.024x -> 1.023x |
| httparse | 1.4786x -> **1.3940x** | 1.142x -> **1.105x** |
| csv | 1.0944x -> 1.0936x | 1.001x -> 1.006x |
| blake3 | 1.0091x -> 1.0086x | 1.035x -> 1.040x |
| zstd | 1.2226x -> 1.2224x | 1.130x -> 1.137x |
| image | 2.4175x -> **1.9652x** | 2.433x -> **1.632x** |
| arrow | 1.3966x -> 1.3932x | 1.016x -> 1.012x |
| tokio | 1.2441x -> 1.2441x | 1.323x -> 1.321x |

Instructions move only in image and httparse; the cycle moves elsewhere
are the run's spread (the same binaries' code for those crates did not
change by more than the instruction column shows). Flipped on the same
day: `VEC_MASKCMP`, `IFCONV_TRI`, `VEC_IABS`, `VEC_TRIPLIN`,
`UNROLL_SYM_NATIVE` in `DEFAULT_ON`, `UNROLL_EXITS=8` in
`DEFAULT_VALUES`; the `pngfilt` and `unrollexit` stanzas now run the off
switches. x86-64 not measured.

## sha2's instruction residual (item 3)

macOS run.py says 1.51x instructions and 1.02x cycles. The exact count
(aarch64-linux-musl callgrind, `bench/popular/irdiff.py sha2`) is 1.250x
(27.16M against 21.73M a run), and 99.9% of the gap is
`sha2::sha512::soft::unroll::compress`: the software SHA-512 both sides
run (sha256 uses the crypto ops and is at parity). So it is real work,
not crypto-op density. Static classes of that function, per 128-byte
block (it is one straight line of 80 rounds):

| class | LLVM | ours |
|---|---:|---:|
| all | 2,417 | 3,100 |
| stack loads / stores | 52 / 37 | 241 / 167 |
| `add` | 842 | 1,029 |
| plain `eor` / `and` / `bic` | 160 / 240 / 80 | 311 / 311 / 9 |
| `eor ..., ror #k` / standalone `ror` | 448 / 288 | 448 / 288 |

- Rotates fold into `eor` exactly as LLVM's (the callgrind line table
  charges `rotate_right` +2.4M, a DWARF artefact).
- `ch = (e & f) ^ (!e & g)`: the egraph turns `!e & g` into
  `(e & g) ^ g` inside the xor (`x ^ (g & !e)` comes out as
  `(e & g) ^ (x ^ g)` even alone): four instructions where `and; bic;
  orr` are three, 80 a block. Making `bnot` cheaper in the extraction
  cost (1 instead of 3) does not change it, so some rule replaces the
  node rather than offering an equal-cost one; not found yet.
- Spills: in the crate's build the message schedule is computed in
  batches of about eight words ahead of the rounds that use them (that is
  also where the extra adds are), all of them live across those rounds.
  A standalone copy of the same source (`compress_block` inlined into the
  block loop, same target) keeps the schedule interleaved, as the source
  is written, and still spills 130 loads / 124 stores against LLVM's 16
  / 13: register pressure over an 80-round straight line, the genus of
  item 4's `UNROLL_PATHVAL` spills. `PLIRON_LASTUSE=0` saves 19 loads
  there (27.16M -> 27.05M in the crate), other placement knobs nothing.
  Parked: cycles are at parity, and the fix is scheduling for pressure
  ahead of regalloc2, not a pass knob.

Item 4 (`PLIRON_UNROLL_PATHVAL`'s SHA-512 `step_by(16)` unroll spilling)
is the same register-pressure question and stays parked with it.
