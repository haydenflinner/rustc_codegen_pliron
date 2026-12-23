# 2026-12-23: interleaved vectorization, phases 1 and 2 (opt-in)

The arc: loops over interleaved records (RGB/RGBA pixels, stereo
samples) that LLVM vectorizes with `ld3`/`ld4`/`st3` and we left scalar.
image's `cast_pixels_by_layout::<u8, u8>` (RGBA f32 -> RGB f32 through a
stack chunk, then luma and clamp) was 40.0M exact instructions against
LLVM's 7.6M; `horizontal_sample`'s tap loop is the same shape.

All three knobs are opt-in. Together: image exact **1.5218x -> 1.4225x**
(`cast_pixels_by_layout` 40.0M -> 20.1M, `cast_pixels_from_subpixels`
5.4M -> 3.9M). The checksums match the default build. Repro `cp.rs` (the
copy and luma loops alone, 200 rounds) goes from 5.21G to 2.78G
instructions (LLVM 1.12G).

## Phase 1: getting the pixel loops to loopvec

`PLIRON_SELKNOWN_VEC` (`edgeknown::vec_loop_conds`, steps `selknown` and
`mintrip2`):

- `zip(a.chunks(4), b.chunks_mut(3)).take(n)` if-converts its `Option`
  joins into `select c, p + 4, p` on the header's own exit condition.
  `selknown` folds such a select only on the stay side of the exit edge,
  and only in a *lane loop*: innermost, no call, no vector or >64-bit
  value. That is exactly the set of loops loopvec could take.
- The unfolded twins are left dead, and they kept the carried `p` param
  alive. `jumpthread::remove_dead_webs` is a value-level liveness pass
  where only a `select` is transparent. It drops dead param/select webs,
  limited to webs that touch the headers of those loops.
- `take(n)` is a second counter exit, which loopvec treats as an early
  exit. `mintrip2` (mintrip again after `selknown`) gives the loop a
  counted pre-loop of `umin` trips.

The proof obligation the dispatch worried about (`i < n/3`) did not have
to be discharged: the iterator's own exit test is the trip count once
the select web is gone.

## Phase 2: mixed widths and interleave groups

`PLIRON_VEC_NARROWLD` (loopvec mixed mode): a loop whose lanes are all
one width W may also read narrower elements. A `u8` load becomes a
`vf`-byte scalar load plus `scalar_to_vector` and `uwiden_low` (or
`swiden_low`), and `fcvt_*` ops are lane ops. An in-body `stack_addr` is
invariant (the chunk buffer `array::from_fn` fills), and `loopidiom`
clones it.

`PLIRON_VEC_ILV` (loopvec `interleave_groups`): strided accesses with one
root and stride S (2..=4 elements), at whole-element field offsets, form
a group.

- A load group loads S full vectors per `vf` lanes and builds each
  field's vector with `shuffle`s (`build_lanes`: two sources per
  shuffle, bitcast through `i8x16`).
- A store group needs all S fields stored and none read. Its vectors are
  composed back from the lanes' sources.
- A load group whose last field is below S-1 (RGB read out of RGBA) keeps
  the last vector iteration scalar (`keep_last`), so no lane reads past
  the slice.
- Two members of one group never get a runtime overlap check against
  each other. Before this the check always failed and the vector loop
  never ran.
- The vector width is 128 bits.

No `ld3`/`ld4` yet: aarch64 lowers each shuffle as `tbl2` with a
constant-pool mask (phase 3).

## Measurements

Popular image exact (callgrind, `--iters 1`): base 368.30M (1.5218x);
`SELKNOWN_VEC` + `NARROWLD` 349.58M (1.4444x); all three 344.28M
(1.4225x).

Held-out exact, all three against the default:

| program | change |
|---|---|
| blind-sig | -0.268% |
| pulldown-cmark | -0.272% |
| regex | -0.072% |
| rust-compression | +0.301% |
| the other four | within 0.001% |

compression's cost is all in `BrotliCreateHqZopfliBackwardReferences`
(+122k) and comes from the dead-web sweep (no web sweep: flat). The
loopvec remarks of that function do not change. It is register
placement after the web's params go. It survived three narrowings of
the sweep: select-only webs, lane-loop headers, and headers whose exit
select VEC folded. Logged here as the knob's measured cost.

The std and clcg corpora (every 4th function) replay clean with all
three knobs on under `PLIRON_VERIFY=full --check`.

Tests: `pliron-clif-opt/tests/loopvec_narrowld.rs`. The u8 -> f32 map
and the RGBA -> RGB group each fail with their knob off.
`dead_select_web_params_go` shows `remove_dead_params` leaving the web
that `remove_dead_webs` drops.

## What is left in cast_pixels (by line, nl1 build)

- The luma loop (`cicp.rs:1272/951/948/955`, `f32.rs:2029` round, about
  10M). The unrolled inner `rgb.iter().zip(coef)` leaves null tests on
  `stack_addr + 12*i` pointers that ranges cannot bound (the bound comes
  through the magic-multiply division of `3*count`). It also needs
  narrow stores (`f32 -> u8` saturating) in mixed mode, a vector round
  (`a64_frinta` is scalar) and `fma` lane ops.
- `cast_pixels_from_subpixels` u8 4 -> 3 (`cicp.rs:1350/1356`, about 3M).
- Shuffle quality: masks are reloaded from the constant pool, and
  `tbl2` needs two consecutive registers (two `mov`s). `ld3`/`ld4`/`st3`
  emission (phase 3) replaces the whole gather.
- `horizontal_sample` (105M, which LLVM inlines into `resize`): its gap
  is the per-output epilogue and the tap loop, not `ld4` alone.
