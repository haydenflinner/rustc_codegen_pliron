# png filter loops: zip's `Option` selects and short vector loops (2026-12-22)

Item 4 of the popular-crate fix list: image is 2.43x LLVM's exact
instructions, and the png filters were 11.3M -> 131.4M of it (sweep note:
`2026-12-22-popular-crates.md`). LLVM's `filter_internal` arms are 32-byte
`ldp q; sub|uhadd; stp q` loops over zipped row slices; ours were scalar.
Three knobs, landed opt-in (`868edb0f`, `15db3d53`) and default on since
the flip that follows them (`=0` off each).

## The shape

```rust
let mut out_chunks = output.chunks_exact_mut(32);
let mut cur_chunks = current.chunks_exact(32);
let mut prev_chunks = previous.chunks_exact(32);
for ((out, cur), prev) in (&mut out_chunks).zip(&mut cur_chunks).zip(&mut prev_chunks) {
    for i in 0..32 { out[i] = cur[i].wrapping_sub(prev[i]); }
}
```

Scratch repro and timing driver: `up` (the shape above), `plain` (a
three-way zip of byte iterators), `avg` (`c - (c + p) / 2` through `u16`).
loopvec's refusals: `plain` and `avg` "non-linear param", `up`'s inner loop
"trip <= 33 below one vector group", the outer loop "gather loop".

## Causes, in order

1. **zip's `Option` after if-conversion.** Each `zip::next` level is a
   join `B(p) <- (32 | 0)` on the "has next" test `c`, then
   `select c, p, old` and a test `select(c, item, 0) == 0`. A chunk's length
   reaches the inner loop as a chain of those selects, so its bounds checks
   stay, and the pointer params of `plain`'s loop are selects on the loop
   condition. `PLIRON_SELKNOWN_COND=1` (opt-in since 2026-11-17, never
   measured alone) already fixed `plain`: 124 ms -> 6.8 ms on the driver,
   LLVM 6.3 ms. The chunk length needs more (`PLIRON_SELKNOWN_IMPL=1`,
   `edgeknown.rs`):
   - `select(c, a, K) != K` implies `c` and `a != K`, recursively
     (`sel_implied`), through single-edge join params (`fwd_param`);
   - a select arm that is a parameter of the select's own block takes the
     one argument the edges where `c` can hold pass (`param_arms`: `32`);
   - a decided select's arm may itself be a decided select (one per zip
     level), followed at each use;
   - a header compare `p cc K` that every incoming edge decides (a
     constant, or the predecessor's branch on the same compare of the
     argument) becomes a jump (`param_cmps`): with the length a constant,
     a rotated `for i in 0..32` enters with 0 and comes back over
     `i + 1 <u 32`, so the checks `i <u 32` go;
   - `selknown` also runs as `selknown0` ahead of `mintrip`: with the
     checks still there, `mintrip` split the inner loop into a 31-trip
     counted pre-loop and one checked trip.
   `IMPL` does not need `COND`: `param_arms` reads the side of a branch on
   `c` that an edge's landing block hangs off. (A first version turned
   `COND` on with it, which costs blind-sig +9.6% instructions, `COND`
   alone the same; `plain` needs `COND`, the chunked loops do not.)
2. **A trip below one vector group.** loopvec's group is 64 bytes for
   `u8` (unroll 4); `count_trip_max` says 33 (one above the trips).
   `PLIRON_VEC_SHORTUNROLL=1`: such a loop, when its trip is a constant,
   takes the largest power-of-two unroll that one trip fits (two 16-byte
   vectors) instead of staying scalar. With runtime trips too it cost
   html-rewriter +0.6% (macOS instructions; short names).
3. **The last group of a post-tested loop.** A do-while loop's vector count
   is `(iters - 1) & -G` so that the scalar epilogue, which runs its body
   before its test, gets at least one trip, unless `exit_bare` lets the
   epilogue skip to the exit when nothing remains. `exit_bare` needs an
   arg-free exit, and the inner loop's exit is the outer loop's header
   with its args: 32 trips gave 0 vector groups and 32 scalar trips.
   `PLIRON_VEC_XARGS=1`: split that exit edge and plan again, for a
   constant trip of at least one group (a runtime trip pays the skip test).

## Numbers

Driver (macOS, `n = 4109`, 100k calls, ms; noisy host):

| | LLVM | default | `IMPL` | all three |
|---|---:|---:|---:|---:|
| `up` | 7.2 | 183-195 | 161-181 | 23-37 |
| `avg` | 8.8 | 164 | 113 | 115 |
| `plain` | 6.8 | 149-157 | 6.5 | 6.5 |

`up` is now `ldp q; sub.16b; stp q` per chunk behind a runtime overlap
check (the chunk pointers carry no `noalias`); LLVM's is the same loop
without the check.

image (`bench/popular`, aarch64 musl callgrind exact, steady-state
iteration): 587.7M -> 555.2M, **2.428x -> 2.294x**; `filter_internal`
100.2M -> 68.7M (LLVM 4.7M), no other function moves by more than noise.
macOS `run.py`: 2.546x -> 2.419x instructions, 2.515x -> 2.429x cycles.
`IMPL` alone is 2.562x there (+0.6%): its folds without the vector loop
cost a little. With the constant-trip rules and without `COND`: exact
2.298x (`filter_internal` the same 68.7M).

Held-out, all three on (final form), callgrind exact: rust-html-rewriter
92,790,276 -> 92,790,337 (+61), blind-sig 30,776,108 -> 30,791,128
(+0.049%), regex 45,344,499 -> 45,313,690 (-0.068%); blake3, pulldown,
compression, json and protobuf within 170 instructions of the default.

Corpus replays with all three on (`clif-check report --check`,
`PLIRON_VERIFY=full`): std 3,661 ok / 468 inconclusive, clcg every 4th
8,422 / 844, both as without them. Stanza `pngfilt` (each knob set at
-O and -O0 against stock rustc and a scalar model; `up` and `sub` must be
vector code with all three, scalar without).

## What is left of image's filters

(Corrected 2026-12-23: Avg and Paeth are pure `u8` in png 0.18 and the
widening reduction already existed; see `2026-12-23-image-httparse.md`.)

`filter_internal`'s other arms and `filter`'s adaptive scoring widen:
Avg is `(a + b) / 2` through `u16` (LLVM `uhadd`), Paeth takes `i16`
absolute differences (`uabd` / `cmhi` selects), `sum_buffer` sums
`(b as i8).unsigned_abs()` into a `u64` (`uadalp`). loopvec refuses
them at the narrowing store ("store value"): it has no mixed-width body.
That genus (widen, compute, narrow; widening reductions) is the next
step, together with `paeth::unfilter` (+19.4M, per-pixel serial
dependency: LLVM keeps it scalar but tighter).

Not filters: Lanczos `horizontal_sample` (+141M: f32 kernels, `roundf` a
libm call, LLVM `frinta`), `CicpRgb::cast_pixels_by_layout` (+62M) and
`fdeflate` `read_compressed` (+20M). Also two `uaddlp` stubs
(`__pliron_llvm_aarch64_neon_uaddlp_*`, simd-adler32, 0.3M): a NEON op
with a CLIF form, like the pairwise ops.

## Flip

Default on (`DEFAULT_ON`) after the held-out exact counts above and:
popular crates' macOS instructions within +-0.2% (arrow -0.5%); the wasm
bench module the same size (one function's locals renumbered). x86-64 was
not measured.
