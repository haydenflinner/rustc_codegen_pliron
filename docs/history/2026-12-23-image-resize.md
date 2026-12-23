# 2026-12-23: image resize, the "inlining" question, cold callees

Dispatch: two crates were thought to share an inlining defect. image's
`horizontal_sample` (+141M against LLVM, which inlines it into `resize`)
and rayon's 1.20x ("a cold callee inlined into a hot wrapper").

## Review these

- `PLIRON_INLINE_COLDONCE=1` (existing, opt-in) stays opt-in. It moves
  zstd from 1.265x to 1.113x and pulldown-cmark by -4.2%, but costs
  protobuf +0.30% (with `PLIRON_MEMFAST_SMALLFN=2048`; json +0.83% without
  it), so flipping it would trade one gain for another. See "Cold callees"
  below.

## horizontal_sample is loop code, not an inlining gap

The inliner refuses `horizontal_sample` by score (about 1,388 ops, cost
1,928 against a threshold of 440). Inlined, it would still be the same
loop. LLVM's `resize` + `horizontal_sample` comes to 140.9M; ours was
105.3M + 141.0M. The difference is in the inner loop over the weights:

```rust
for (i, w) in ws.iter().enumerate() {
    let p = &image[(y, left + i)];        // 4 channels, f32 after the row cast
    t.0 += p[0] * w; t.1 += p[1] * w; t.2 += p[2] * w; t.3 += p[3] * w;
}
```

LLVM vectorizes it 8 wide over the weights: a countable multi-exit trip
count with a scalar epilogue. Its remainder loop packs the four channels
(`ldr q; fmul v.4s by element; fadd v.4s`). Ours was scalar: four
accumulators, 32 instructions per weight. image's
`filter_symmetric_row`/`column` (`mul_add` into four accumulators) and
`gaussian_blur` have the same shape.

`PLIRON_SLP_ACC=1` (`slp.rs`, `run_acc`, ahead of the store-seeded packs)
packs loop-carried lane accumulators:
- Header params, each passed back by one in-loop op (`fadd`, `fmul`,
  `iadd`, `isub`, `fsub`, `fma`, `band`/`bor`/`bxor`) that reads the param
  once, at an accumulator position. The param is read nowhere else in the
  loop, and the result only on the back edge.
- Consecutive such lanes with the same op, type and block, 8 or 16 bytes
  together (16 only on x86-64), whose other operand columns pack with
  `Ctx::pack` (vector loads, splats, constants, deeper trees; a gather at
  the root refuses).
- The group becomes one vector param, and the lane ops one vector op at
  the last lane's position. Uses past the loop read `extractlane`. Each
  entry edge passes a splat, a `vconst` or an `insertlane` chain of the
  initial values.
- Lanes keep their own order of operations, so results are bit for bit
  the scalar ones (checked against a model written without lanes).
- Bug found on image (`filter_symmetric_column`, four groups in one
  loop): the second group took params that the first had re-created
  (old param -> alias of the new one), and outside uses through the alias
  were left on a detached param. Aliases are now resolved and the analyses
  invalidated after each group. `tests/slpacc`'s `col16` fails the
  verifier without the fix.
- Under the knob, `cross_block_load_safe` also lets a `notrap` load stand
  between a lane's load and the emission block. `zip` over two slices
  bounds-checks each pair and loads block by block (`cdot`).

`horizontal_sample`'s loop is now `ldr s; ldr q; fmul.4s v, v[0];
fadd.4s`, 19 instructions a weight. LLVM's 8-wide main loop is the rest of
the gap. That needs loopvec on a loop with a data-dependent bounds exit
plus deinterleaved loads: not done.

`PLIRON_A64_FRINTA=1` (aarch64): `f32::round`/`f64::round` were calls to
libm's `roundf`/`round`. The call also cost the callers spills
(`clamp_rgb_luma` reloads its constants after each call). They are now the
CLIF op `a64_frinta` (vendored meta, interpreter, aarch64
`FpuRoundMode::TiesAway32/64`), one instruction, as LLVM emits it.
`tests/frinta` checks a sweep of 65,536 f32 bit patterns, f64 edge cases
and a round-and-clamp loop against a `trunc`-built model and stock.

image exact (aarch64-linux-musl callgrind, per steady-state iteration):

| | ours | x LLVM |
|---|---:|---:|
| default (db19c6ff) | 445.83M | 1.842x |
| `SLP_ACC=1` | 420.29M | 1.737x |
| `SLP_ACC=1 A64_FRINTA=1` | 392.86M | 1.623x |

By function, against default: `horizontal_sample` 141.0M -> 105.0M,
`filter_symmetric_row` 12.3M -> 9.1M, `filter_symmetric_column` 8.3M ->
4.1M, `gaussian_blur_indirect_impl` 10.4M -> 7.3M, `roundf` 6.0M -> 0.

Held-out exact with both knobs, against default: every program within
1,000 instructions (json +929, regex +121; blind-sig reads -11k and +14k in
two builds of the same tree). The nine other popular crates are
identical with `SLP_ACC` (arrow 1.3477x, blake3 1.0112x, zstd 1.2651x,
rayon 1.1963x, csv 1.1020x, sha2 1.2496x, httparse 1.4094x, ripgrep
1.0839x, tokio 1.2418x). The wasm bench module is byte-identical. The std
and clcg corpora replay clean under `PLIRON_VERIFY=full`.

## Cold callees: rayon's premise does not hold, zstd's does

rayon's gap is pdqsort loop shape (unchanged by any inliner knob). The
cold-callee-into-hot-wrapper defect is ruzstd's. `#[cold]
write_bits_64_cold` goes into `write_bits_64` for free (single caller).
At n=193 the wrapper is then too big for its 34 sites in
`encode_sequences` & co.

`PLIRON_INLINE_COLDONCE=1` (a `#[cold]` callee gets no free single-caller
inline): zstd exact 1.2651x -> 1.1126x (`write_bits_64` gone into its
callers; `decode_sequences`, `DecodeBuffer::repeat` inlined).

Held-out exact (d: default, c: COLDONCE, m: COLDONCE + `MEMFAST_SMALLFN=2048`):

| program | d | c | m |
|---|---:|---:|---:|
| compression | 38,526,159 | 38,526,342 | 38,526,318 |
| html | 92,808,775 | 92,403,994 (-0.44%) | 92,392,044 |
| pulldown | 46,819,306 | 44,849,913 (-4.2%) | 44,842,493 |
| regex | 45,281,525 | 45,297,653 (+0.036%) | 45,298,317 |
| blind-sig | 30,769,886 | 30,796,191 (+0.085%) | 30,790,054 |
| json | 46,527,220 | 46,912,686 (+0.83%) | 46,527,295 |
| protobuf | 59,795,058 | 59,978,582 (+0.31%) | 59,974,302 (+0.30%) |
| blake3 | 46,972,382 | 46,972,388 | 46,972,382 |

- json's loss is `memcpy` calls (+551k): `extend_from_slice` now inlines
  into functions over `MEMFAST_SMALLFN`'s 1024 ops. At 2048 json is back
  to default.
- protobuf, by function (m against d): `RawVecInner::grow_amortized`
  (-3.02M) now sits inside the `#[cold]` `do_reserve_and_handle` (+1.55M).
  `string::merge`'s closure call (-755k) became
  `bytes::merge_one_copy` (+732k), plus line-level shifts in `raw_vec`,
  `bytes` and `str::validations`. Net +180k.
- The same wrapper shape (a small `reserve` around a `#[cold]` grower)
  gains in zstd and loses in protobuf. No narrower rule found that keeps
  both.

## ruzstd's constant-8 `memcmp`: `PLIRON_MEMCMPK_LATE`

fdeflate and ruzstd do not share a gap (see "fdeflate" below). ruzstd's
match finder (`MatchGenerator::next_sequence`, LLVM inlines it into
`compress_to_vec`; the two sides' totals there are within 8M) called
`memcmp(p, q, 8)`, `mov x2, #8; bl memcmp; cbz w0`, once per 8-byte chunk
of `mismatch_chunks::<8>`: 18.2M instructions in libc's `memcmp`.
`PLIRON_CLIF=next_sequence` shows why `memcmpk` (step 34) left it. There
the length is `select(c, 8, len)` (the `chunks_exact` zip's `Option`).
After `looprot` it is a loop header parameter that every edge passes 8,
and only `ivrefold`'s parameter folds make it the constant. A standalone
copy of the function expands the compare at the first run; only the big
function's shape reaches the late form (a small program built to show it
did not).

`PLIRON_MEMCMPK_LATE=1` adds step `memcmpk2` (the same pass) after
`loadfwd2`, ahead of `egraph2`. zstd exact **1.2651x -> 1.1598x** (the
`memcmp` row is gone and `next_sequence` is +100.7M against LLVM's
inlined `compress_to_vec`, from +113M). The held-out programs are
unchanged: blind-sig read +50k, but its binary is byte-identical apart
from the header (RNG). The other nine popular crates are unchanged, and
std/clcg/smoke replay clean under `PLIRON_VERIFY=full`.

## fdeflate

Attribution only. fdeflate's decompression is at parity net:
`read_compressed` is +20.2M, but LLVM inlines it into
`Decompressor::read`, which reads -19.2M for us (net about +1M). Its
compression side has `write_bits` +3.0M and `write_data` +1.9M. None of
it is ruzstd's genus. ruzstd's rows:

- `next_sequence` +113M (the hash `key()` with `% slots.len()`,
  match_generator.rs:122/153/246);
- `decode_sequences_without_rle` +47.3M, net -4.5M against LLVM's
  `decode_sequences` + `update_state`;
- `write_bits_64` +39M (the cold-callee case, `COLDONCE`);
- the 8-byte `memcmp` above;
- `compress_block` +12.2M;
- `DecodeBuffer::repeat` +10.6M.

## cast_pixels is a de-interleave, not a widening chain

`cast_pixels_by_layout<u8, u8>` (+32M) is the Rgba -> Luma path through
`f32` buffers (`cast_pixels_by_fallback`: expand, drop alpha,
`clamp_rgb_luma`). In this build `clamp_rgb_luma<u8>` is already fully
unrolled and keeps `coef` in registers; the stack round trips seen
earlier are gone. What is left per pixel (about 22 instructions):

- three null tests of the inner `rgb.iter()` cursor: `cbz x0` on the
  chunk pointer, then `cmn x0, #4` / `cmn x0, #8` on `p + 4`/`p + 8`;
- a reload of `coef[2]`;
- scalar `fmadd`s.

LLVM runs 16 pixels an iteration with `ld3.4s` (stride-3 de-interleave)
and `fmla.4s` by lane. The gap is loopvec's missing interleaved loads
(stride 3, also `cast_pixels_from_subpixels` Rgba -> Rgb, +5.4M). No u8 ->
u16 widening chain is involved, so the narrow subset the task named would
not move it. The null tests need a non-null proof for a pointer induction
variable that starts at a slice parameter; `PLIRON_NN_KOFF=2` covers it
and is measured mixed on x86-64.

## x86-64: the 2026-12-23 defaults

Measured on big-vps at b50fa3a6 (release `.so`), 8-app appbench,
`perf stat` `instructions:u`, min of 3, each knob turned off alone
against the default. `.text` compares mark knobs that never fire there.

| off | `.text` | syn | serde | toml | regex | flate2 | sha256 | tiny-skia |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| all seven | differs | +0.02% | +0.02% | -0.005% | 0 | +0.17% | 0 | 0 |
| `IFCONV_TRI` | differs | +0.02% | +0.02% | -0.005% | 0 | +0.01% | 0 | 0 |
| `UNROLL_EXITS` | differs | -0.01% | 0 | 0 | 0 | +0.17% | 0 | 0 |
| `UNROLL_SYM_NATIVE` | differs | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `SLP_ACC` | differs | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `VEC_MASKCMP` | identical | | | | | | | |
| `VEC_IABS` | identical | | | | | | | |
| `VEC_TRIPLIN` | identical | | | | | | | |

hashbrown_100k (RandomState: its count moves ±0.3% between runs of one
binary) is left out. So on x86-64 the defaults are flat to slightly
helpful (flate2 -0.17% from `UNROLL_EXITS`) and nothing gets worse.
appbench-ext (lz4, fft, petgraph, bigint, chacha), all seven off against
the default: every workload within 0.02% of instructions. No x86-64
scoping needed.
