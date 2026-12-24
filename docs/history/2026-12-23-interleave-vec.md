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

## The luma loop (later the same day)

`for (rgb, pix) in obuffer.as_chunks::<3>().0.iter().zip(out) { luma =
rgb.iter().zip(coef).fold(..mul_add..); *pix = clampu8(luma) }`: after
the above, 13.9M of `cast_pixels`' 20.1M, 29 instructions a pixel. What
kept it scalar, and what took it:

- The inner zip unrolls, and its `Some` arms test `p == 0`, `p + 4 == 0`
  and `p + 8 == 0`, where `p` is the outer zip's `Option` join param. The
  tested values are `select 1, (p + 4), 0` (unroll decides the
  iterator's `p == end` but leaves the select), and the egraph then
  writes `p + 4 == 0` as `p == -4`. `derived` could not help: lowering
  marks rustc's own inbounds GEPs only under `PLIRON_INBOUNDSNN`, and
  the base recorded for the step is the iterator pointer slotprom later
  replaces. `PLIRON_UNROLL_NULLFOLD` (inside `unroll2`):
  `fold_const_selects`, then `fold_nulls_late` (takes `p == 0` through
  the join), and after unroll2's egraph `fold_top_page_tests`. That
  rule: an `i64` `p == K` with `-4096 <= K < 0` is false where a load or
  store through `p + off` (`K + off` still in the top page) dominates the
  compare. The access ran, so `p + off` was mapped, and no user process
  on aarch64 or x86-64 maps the top page of the address space (not
  wasm32: its pointers are `i32`). cp.rs 2.774G -> 2.406G.
- `coef` goes through `array::IntoIter`: per pixel `store.i32 coef[2]`
  into a stack slot and reload it as `f32` (copied in 8-byte words, so
  the first reload is an `i64` that covers padding).
  `PLIRON_LDFWD_PUN`: a scalar load forwards from a same-size store of
  the other kind through a `bitcast`. The `f32` load that the first
  `loadfwd` rewrote through the copy needs a second `loadfwd`, which
  `UNROLL_NULLFOLD` runs at the end of `unroll2`. 2.406G -> 2.344G.
- loopvec: under `NARROWLD` a mixed loop stores `ireduce.iN x` with `x`
  a lane value (`narrow_lanes`: one shuffle packs each lane's low bytes,
  then a scalar store of `vf * N/8` bytes), a lane-width scalar of either
  kind splats at its own type (the `i32` clamp bounds next to `f32`
  lanes), and `a64_frinta` is a lane op. Vendored: vector `frinta`
  (FRINTN with U set), the meta type set, the interpreter lane by lane.
  2.344G -> 1.835G (LLVM 1.124G); output equals LLVM's at 13 sizes
  from 1 to 4097 pixels, with coefficients that overflow and go negative.

image exact with all five knobs: 344.28M -> 340.79M (**1.4081x**),
`cast_pixels_by_layout` 20.1M -> 16.6M. Held-out as with three. Over
eight probe builds blind-sig moved between -0.03% and -0.30% (its
allocator and RNG noise). std, clcg (every 4th) and smoke replay clean.
Tests: `clamp_to_byte_store_*`, `top_page_test_after_an_access_folds`,
`int_store_forwards_to_a_float_load`. The first and last fail without
their code.

The gather is now the cost: per group of 4 pixels, 3 loads, 6 `tbl2`
(each needs its two sources in consecutive registers: about 12 `mov`s),
and 6 mask loads from the constant pool. That is phase 3's target.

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

## Image's own luma loop (evening)

The repro vectorizes; image's `clamp_rgb_luma` loop inside
`cast_pixels_by_layout::<u8, u8>` does not. Each blocker, peeled in
probe builds (none landed unless said):

1. The `Option<&[f32; 3]>` null test. After `unroll2` it reads
   `select(1, p, 0) == 0`, `p` a parameter of the zip's join, which
   re-tests the dominating `i < n` (`brif v1479`) that chose `0` or
   `slot + 12*i`. `split_rejoin_tests` refuses it (the exit has other
   predecessors). `brthread` inside `unroll2` threads the `None` edge to
   the exit; then `p` is `slot + 12*i` with a deleted inbounds base, which
   only the `ext` `NonNull` (`tomb_pair`, as `nfold2` builds it) proves:
   `with_sites_nodt` has no `deref` map. With both the test goes.
2. A re-test of `i < n` the header's branch already decided (a bare
   `brif` block left once licm empties it). `brthread` again ahead of
   loopvec removes it.
3. The coefficients: `store.i64` of a `[f32; 2]` word into the closure's
   slot each trip, read back as two `f32`s. A narrowing pun in `loadfwd`
   (`f32` from one half of a wider integer store) forwards them, but it
   costs `horizontal_sample::<Rgba<u8>>` 105.0M -> 139.4M (+34M; it broke
   something the tap loop needed, not looked into), so it is out.
4. A loop-carried `f32` param whose back-edge value is the coefficient
   and whose only use is past the loop (`array::IntoIter` state):
   `non-linear param`. Not solved.
5. loopvec's budget: `MAX_CONV = 4` conversions per function, and the
   function has one loop per colour layout in each `match` arm. The first
   four arms (other layouts) took it, so the luma loop and the RGBA -> RGB
   copy were never planned. `PLIRON_LOOPVEC_CONV=<n>` (new knob) raises
   it: at 8 (16 gives the same) image exact 340.79M -> 337.46M
   (**1.3944x**), `cast_pixels_from_subpixels` 3.93M -> 0.61M,
   `horizontal_sample` unchanged. Under the default knobs `=8` changes
   nothing in image (368.30M -> 368.35M: the copy needs `VEC_ILV`),
   held-out within 0.03% (compression -0.031%, the rest within 2k),
   rayon and arrow identical; 12 corpus functions change (11 are
   `core::slice::sort` in clcg), std and clcg replay clean under
   `PLIRON_VERIFY=full`. It stays opt-in with the interleave knobs.

With 1 and 2 on and 3, 4 open, `cast_pixels_by_layout` was 16.3M ->
17.3M (the threaded code without the vector loop), so 1 and 2 wait for
4. The luma loop is about 9M of image's 95M gap; the remaining work is
4 (a "last value" param: exit value `select(trips > 0, X, entry)`), then
1-3 as knobs.

## The flip (night)

The placement verdict (four phase copies, flip0 against flip0 with the
six knobs) called both held-out moves real: rust-compression +0.270%
non-nop (+119k loads, all in `BrotliCreateHqZopfliBackwardReferences`)
and pulldown -0.257% (`scan_code_fence` -102k). Bisected on compression:
`SELKNOWN_VEC` alone +0.312% (and all of pulldown's win), `VEC_NARROWLD`
alone +0.313%, `UNROLL_NULLFOLD`, `LDFWD_PUN` 0, `VEC_ILV` -0.011%,
`LOOPVEC_CONV=8` -0.031%. Each of the first two lets loopvec take one
loop in that function: a `[u32; 38]` fill of `0x0fffffff` (two unrolled
vector trips and a 6-trip scalar tail instead of 38 scalar stores). The
pre-regalloc CLIF differs only there. The loss is at `hq.rs:429`
(`ComputeDistanceShortcut`, inlined): `max_backward + gap` lived in x28
and is now reloaded from the stack once a call, because x28 went to
another value. Two attempted cures did not move it: restricting the
post-loopvec `indvars` round to the loops loopvec built (the first
suspect; the CLIF diff showed it was innocent), and rematerializing a
`stack_addr` at the hoist point of the use's loop instead of keeping the
egraph's one merged copy (`stack_addr ss40` lives from the fill block
into the later loops). The second alone gives the same +120k, so the
line is a register lottery in an 1,800-instruction function. Accepted
and logged; all six flipped (`DEFAULT_ON`, `PLIRON_LOOPVEC_CONV=8` in
`DEFAULT_VALUES`). Popular table at the flip: PARITY.md.

## Items 1-3: the null test, the re-test, the closure slot (night)

Order as planned: the `Option<&[f32; 3]>` null test and the dominated
re-test first, without the carried "last value" param (item 4).

- **Re-test and null test** (`PLIRON_VEC_NNTHREAD=1`). Inside `unroll2`,
  after `UNROLL_NULLFOLD`'s `fold_const_selects`, `brthread` runs once:
  the zip join's second `i < n` test is decided by the dominating one,
  so the edge goes straight to the body, and `nfold2` then folds the
  null test with its `ext` `NonNull` proof (the pointer is `base + 12i`
  of a non-null base). A step `vecprep` ahead of `loopvec` runs
  `brthread` again (licm leaves a bare re-test in the preheader) and
  drops the dead header params of every lane-typed innermost loop
  (`edgeknown::lane_typed_headers`: no call, no vector, nothing wider
  than 64 bits; `lane_loop_headers` wanted an exit-condition select the
  threading had already removed). The luma loop reached loopvec with
  kinds `[S12, S1]` and failed on `addr load.f32`.
- **The closure slot** (`slotpun.rs`, in `vecprep`). The loop stored the
  `[f32; 2]` coefficient pair into a non-escaping stack slot as one
  `i64` each trip and read it back as two `f32`s. Within a block, a load
  wholly covered by an earlier store to the same non-escaping slot reads
  the stored value: same type an alias, same size a `bitcast`, a wider
  integer store `ushr`/`ireduce`(/`bitcast`) on a little-endian target.
  Stores to slots no load reads then go. The luma loop vectorizes
  (4 x f32).
- **json +0.99%** with that alone: the threading left serde_json's
  one-byte literal `memcpy(d, lit, n)` with `n` a block param every edge
  passes 1, and `memcall` inlined only `iconst` lengths.
  `PLIRON_MEMCALL_PARAM=1` takes a param every incoming edge passes the
  same constant (entry params excluded). Alone: json -0.277%, blind-sig
  -0.031%, the rest within 0.008%.
- **valgrind** SIGILLed on image under callgrind: the aarch64 `movi`
  encoder picked `movi v.4s, #0, msl #8` for a lane of `0xff`, an
  encoding valgrind's decoder does not know (the native run was right).
  `ASIMDMovModImm` now tries the single-byte `LSL` form first, as LLVM
  does (unconditional, `PLIRON_PATCH.md`).

Image exact 337.46M (1.3944x) -> 332.55M (**1.3741x**),
`cast_pixels_by_layout` 17.25M -> 11.63M (LLVM 7.58M); the repro
`cp2.rs` 2.18G -> 1.68G instructions (LLVM 0.94G). Held-out exact with
both knobs against the flipped defaults: regex -0.458%, json -0.509%,
pulldown -0.244%, blind-sig -0.052%, html +0.041% (accepted),
compression +0.014%, protobuf +0.004%, blake3 0. Gate clean with both in
`DEFAULT_ON`. Left: item 4 (a loop value read past the loop: the luma
loop's tail still runs scalar for the last pixel of a row) and phase 3
(`ld3`/`st3` instead of wide loads and shuffles).
