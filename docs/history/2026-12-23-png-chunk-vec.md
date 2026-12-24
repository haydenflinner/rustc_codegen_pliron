# 2026-12-23: png's chunk unfilter loops vectorize

Follow-on to `2026-12-23-image-resample.md`. After `RANGECHK` the
resampler was within 4M instructions of LLVM's, so `horizontal_sample`'s
remaining gap had been loop *shape* (SLP of the channel sums), not memory
access, and is closed. The image excess (aarch64-linux-musl callgrind,
`bench/popular/irdiff.py image --iters 1 --sub`, by ELF symbol) at
`4257eb8a` was +26M:

| where | ours - LLVM |
|---|---:|
| png filters (sub/up/avg chunk loops) | +6.9M |
| `cast_pixels_by_layout` (RGB <-> RGBA, needs `ld3`/`st3`) | +5.5M |
| fdeflate `compress` | +4.9M |
| `filter_1d` (blur) | +3.9M |
| adler32 / crc32 | +2.7M |
| resample (horizontal + resize + kernel) | +4.0M |
| Paeth | -5.2M |

The gaussian blur's per-pixel `u8 <-> f32` loops are about even: our
`u8 -> f32` is 39 instructions a pixel against LLVM's 26 (LLVM's SLP
`ld1r`/`ushl`/`xtn`), LLVM's `f32 -> u8` calls `try_map` at 50 against
our 38.

## png's chunk loops

png 0.17 unfilters with `for (cur, prev) in
current.chunks_exact_mut(32).zip(previous.chunks_exact(32))`, inner loops of
32 bytes. LLVM vectorizes each body to two 16-byte vectors. We ran them
byte at a time, for four reasons, each now an opt-in knob:

1. **The chunk length is `phi(0, 32)`.** zip's `Option<(&mut [u8], &[u8])>`
   join passes length 0 on the `None` edge, which the exit test then
   leaves. `mintrip` saw a trip count of "0 or 32", split 31+1, and loopvec
   refused a loop of trip <= 33. `PLIRON_SELKNOWN_PARAM`
   (`edgeknown::param_known`): at a use where a live fact contradicts the
   guard of every edge but those passing one constant, the parameter is
   that constant. The guard's condition must be defined strictly above the
   join: a loop header whose exit fact contradicts its own back edge's
   guard (computed in the header) keeps its parameter (test
   `loop_header_param_stays`, which fails without that rule). Only
   constants: a non-constant value broke nothing but bought nothing.
2. **Runtime alias checks.** The row pointers are outer-loop header
   parameters, so loopvec's `norm_root` saw two unknown roots and emitted
   overlap checks. `PLIRON_VEC_PHIROOT` (`loopvec::based_obj`) follows a
   root through the header's entry and back-edge arguments (a self-carry
   plus offsets is the same object) to the `noalias` slice argument or slot
   it is based on.
3. **A loop of one vector trip.** 32 bytes at 16 lanes x unroll 2 is one
   group: the vector loop kept its countdown test and back edge.
   `PLIRON_VEC_ONETRIP` makes it straight-line when the trip is a constant
   one group, no reduction, no resume, and no value of the header escapes.
4. **The average.** loopvec narrows `((a as u16 + b as u16) >> 1) as u8` to
   `(a & b) + ((a ^ b) >> 1)`: `and; eor; ushr; add` a vector.
   `PLIRON_A64_UHADD` (vendored lowering) matches it as `uhadd`.

Repro (`sub` and `avg` over 20,000 rows of 1284 bytes, macOS
`/usr/bin/time -l` instructions): 724M -> 393M (`SELKNOWN_PARAM`) -> 375M
(`PHIROOT`) -> 359M (`ONETRIP`) -> 354M (`UHADD`); LLVM 347M. Checksum the
same at every step.

image exact, all four: 1.1077x -> 1.0941x (`png::filter::filter_internal`
10.6M -> 7.5M), checksums match.

Held-out exact (callgrind, against `rc2` = the current defaults):

| program | all four |
|---|---:|
| blake3 | -5 insns |
| blind-sig | -0.014% |
| compression | -0.018% |
| html | -31 insns |
| json | -0.002% |
| protobuf | -0.001% |
| pulldown | -2 insns |
| regex | -120 insns |

### What did not ship

A first `SELKNOWN_PARAM` took any value, and ran with a `vrp` step ahead of
`mintrip` (to fold the remainder test). That cost json +1.81% and regex
+0.26% (`pfa`: that knob alone gives the same numbers; the other three
alone are flat). Without the `vrp` step and with any value it was flat but
the repro needed neither, so the shipped form is constants-only, no new
step.

### A pre-existing bug the knobs exposed

blind-sig's build panicked in the debug backend (`clifpeep.rs` `cover`:
shift right with overflow, from `mask01`): `cover` computed a 64-bit mask
for an `i128` and shifted it by 64. Fixed unconditionally in `89b07643`
(values wider than 64 bits get the all-ones mask), test
`pliron-clif-opt/tests/cover_wide.rs`.

### Tests

`pliron-clif-opt/tests/selknown_param.rs` (both differentially checked),
stanza `pngchunk` (sub/up/avg/paeth over 15 widths x bpp 1..8 and all 65,536
Avg pairs against a model; stock against `X=0` and the four knobs at `-O`
and `-C opt-level=0`, under `PLIRON_VERIFY=full`; on aarch64 the avg
function must contain `uhadd` with no `ccmp` ahead of it).

## Left

`cast_pixels_by_layout` needs `ld3`/`st3` (LLVM 7.6M, ours 11.6M: at most
about 4M); fdeflate's `compress`, `filter_1d` and adler/crc are the rest.

## Flip

Default on the same night (`DEFAULT_ON` for the three pliron-clif-opt
knobs, the vendored `a64_uhadd_on` reads `!= "0"`), after `harness/gate.py`
passed with them on. Numbers as above: image exact 1.0941x, held-out flat.
