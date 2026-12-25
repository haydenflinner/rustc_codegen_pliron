# 2026-12-25: image's tap loops: rotating a two-test header, cold rebuilds

After the fdeflate pair (`2026-12-25-fdeflate-narrowadd.md`) image was
0.9684x LLVM exact. The largest named gaps left were the resampler and
blur rows: `filter_symmetric_row` (6.54M, LLVM 5.21M) and the
`horizontal_sample` / `vertical_sample` tap loops, which ran one `lsl`
per tap for nothing but a panic message.

Four knobs, default on for aarch64 since the flip commit (`_A64`;
`PLIRON_X=1` any target, `PLIRON_X=0` off):

- `PLIRON_LOOPROT_XPRED` (`looprot::rotate`): rotate a header whose exit
  has a second predecessor inside the other successor's region.
- `PLIRON_LOOPROT_SUCCSINK` (`looprot::sink_to_succ`): before such a
  rotation, sink pure header work used only under that successor.
- `PLIRON_JOINCMP_LATE` (step `joincmp2` after `cmpcancel`): `joincmp`
  again, where a known strict order (`i <u n`) on an edge also decides
  `i == n`.
- `PLIRON_COLDREMAT` (step `coldremat` ahead of `panicstub`,
  `clifpeep::cold_remat`): a cold block's operand `x << K` (or another
  cheap op with a constant) defined in hot code is rebuilt in the cold
  block when the hot def's other uses all take a shifted operand.

## 1. `filter_symmetric_row`: the loop that did not rotate

The tap loop is `for (k, w) in kernel.iter().enumerate().take(n)`, which
`jtr0` threads into a header chain:

```text
h:      n == 0       -> E
succ1:  p == end     -> E
body:   ... src[s..s + 4] with s = i << 2 computed in h ...
E:      reads the accumulator
```

`looprot` bailed with `multipred E need {acc}`: `E` has two predecessors,
`h` and `succ1`, and the rotation can only rewrite `h`'s edge. The loop
ran unrotated with a `b` back to the header each trip.

`XPRED` handles the second edge. Every path from the last entry into
`succ1` to `succ1`'s branch runs no copy of `h`: a path through a latch
copy re-enters a successor region, and a path into `E` would reach
`succ1` around it. So the value `succ1`'s region holds is the current
one. The edge passes that region's copy of each value `E` needs, and the
region gets a parameter for each value the edge cannot reuse a slot for.

With `XPRED` alone the loop rotated, but `s = i << 2` became a carried
parameter: the latch recomputed it, and `rangechk` no longer saw `s` as a
multiple of 4, so the two-compare slice check stayed. The fsr repro (a
copy of `filter_symmetric_row`, `fsr.rs`) read 372M instructions against
the default's 341M, though cycles fell 55.5M -> 47.5M.

`SUCCSINK` moves `s` into the body before the rotation. The rule:

- The successor must have `h` as its sole predecessor and no parameters.
- Every use must lie under that successor.
- The successor must dominate a second way into the other successor
  (XPRED's case).
- The loop must have one latch: a multi-latch loop rotates only when its
  header has no live-out work. Sinking that work lifted the guard and
  cost core's `Decimal` loops 4.7k weighted each in `f32`/`f64` `FromStr`.
- Nothing the latch passes back may move: num-bigint-dig's `montgomery`
  lost its post-incremented pointer when the zip's `i + 1` and `select`s
  moved, and blind-sig grew 28%.

Wider versions of the rule cost spills in brotli's literal-cost and
zopfli loops (rust-compression +0.33%, then +0.15% when any
multi-predecessor exit qualified). The final rule wins compression
0.37%.

fsr repro (`/usr/bin/time -l`, two runs):

| build | instructions | cycles |
|---|---:|---:|
| LLVM | 307-310M | 42M |
| default | 340.5-341.5M | 54.8-56.5M |
| XPRED + JOINCMP_LATE + COLDREMAT | 355.8-356.9M | 44.8-46.8M |
| all four | 303.6-304.6M | 40.3-42.4M |

## 2. `COLDREMAT`: the panic's start index

In `horizontal_sample`, `vertical_sample` and the row filter, the slice
check `&src[s..s + 4]` reports `s` on failure. The cold panic tail read
the hot `s = i << 2`, so the `lsl` ran every tap although its other uses
(`[base, i, lsl #2]`) fold the shift. `cold_remat` rebuilds `s` in the
cold block from a disguised copy of `i` (`iadd i, umulhi(0, 1)`, as
`coldargs` does, so the late egraph cannot merge it back), and the hot
`s` dies.

The rule is narrow. Unrestricted, 254 std functions changed (+349
static), all cold code. Now it fires only where every hot use is an
`iadd`/`isub`/`bor`/`band`/`bxor`/`icmp` of a constant `ishl`: 6 std
functions, +10 static. It runs late, ahead of `panicstub` (inside
`coldargs`, earlier, the induction variables had not folded yet).
`COLDREMAT` is most of image's gain: `horizontal_sample` -2.81M and
`vertical_sample` -2.71M.

## 3. `JOINCMP_LATE`: XPRED's pulldown loss

With XPRED, pulldown-cmark gained 0.19% in `escape_html_scalar`:

- Its outer loop `while i < len { scan bytes[i..] }` now rotates.
- The inner scan's guard `p == end`, which `bytescan` turns into its
  16-byte loop's entry, became `i == len` after `cmpcancel`.
- In the default, the header test `i < len` dominates that guard. After
  rotation the guard sits at a join of the entry (`0 <u len`) and the
  latch (`i + 1 <u len`). Each edge decides it, but `joincmp` runs
  before `cmpcancel` and reads no strict order. The rotated loop paid a
  `cmp; b.eq` per escape.

`joincmp2` runs after `cmpcancel` with `strict`: a fact `x <u y` (or
`x u>= y` false) for the compared pair decides `==`/`!=`.

With it, pulldown is -0.12% against the default and compression -0.16%
(XPRED + JOINCMP_LATE only).

`clif-check` could not replay this. `bytescan` reads the escape table's
bytes from `Pipe::const_tables`, which a corpus does not record.
`CLIF_CHECK_TABLES=<index>:<bytes>` now supplies them, with the index as
in the file's `diffcheck-syms` line, for example
`27:z256;34=1;38=2;60=3;62=4` for pulldown's `HTML_ESCAPE_TABLE`.

## 4. Measurements (all four on, against the default at `36da4659`)

**image exact** (callgrind, `irdiff.py --iters 1 --sub`): 0.9684x ->
**0.9420x** (234.38M -> 227.99M), checksums equal. Without `SUCCSINK`:
0.9462x.

| function | delta |
|---|---:|
| `horizontal_sample` | -2.81M |
| `vertical_sample` | -2.71M |
| `filter_symmetric_row` | -0.70M |
| `filter_symmetric_column` | -0.10M |
| `gaussian_blur_indirect_impl` | -0.08M |
| `cast_pixels_by_layout` | +7.5k |

**image macOS** (`bench/popular/run.py image`, 5 rounds, load average
22-25):

| | instructions | cycles | wall |
|---|---:|---:|---:|
| default | 0.9751x | 0.9850x | 0.9839x |
| all four | 0.9486x | 0.9736x | 0.9701x |

**held-out exact:**

| program | delta |
|---|---:|
| compression | -0.372% |
| pulldown | -0.121% |
| blind-sig | -0.094% |
| json | -0.030% |
| regex | -0.007% |
| protobuf | -0.002% |
| blake3 | 0.000% |
| html | **+0.101%** (accepted) |

html's cost:

- `escape_double_quotes_only` +21k: the XPRED cross edge's two register
  copies and a `b` per `memchr` chunk.
- A `Drain` closure in `handle_end_tag` +58k: spill reloads. That
  function compiles identically with and without the knobs in
  `clif-check`, so its change in the build comes from a callee's FASTCC
  clobber set.
- `exec_without_attrs` +29k and `add_execution_branch` +13k:
  `COLDREMAT`/`SUCCSINK` register lotteries.

**popular exact:**

| crate | before | after |
|---|---:|---:|
| rayon | 1.1027x | 1.1003x |
| zstd | 1.1298x | 1.1308x |
| csv | 1.0964x | 1.0966x |
| httparse | 1.1827x | **1.1914x** (accepted) |
| arrow, sha2, blake3, tokio | | unchanged |

httparse is all in `parse_headers_iter_uninit`, which XPRED changes, at
880k per iteration:

- Half is a `b` over a new loop-head alignment pad. That is placement:
  at `PLIRON_PLACE_PHASE=36` on both sides the delta is +0.37%.
- The other half is store pairing: `stp; stp` became `str; stp; stur`
  for the header array entry, because the values come in another
  register order.

Logged as accepted under "no trading gains": image -2.7%, compression
-0.37% and pulldown -0.12% against httparse +0.37% non-placement and
html +0.10%.

**Corpora** (`clif-check codegen`):

| corpus | functions changed | static | weighted |
|---|---:|---:|---:|
| std | 58 | +293 | -3.0k |
| clcg | 242 | +2.4k | +162k (+0.5%) |

The weighted model charges a rotation's guard copies at loop depth and
counts cold code by static depth. It disagreed with execution counts
throughout (XPRED alone was clcg +131k weighted, but held-out better).
The clcg top rows are `VCode`, `Elaborator` and
`affine_const_select`, all better; the worse ones are
`postopt::sink_stores` (+9 instructions in a depth-4 loop) and
`region_census`.

Tests:

- `pliron-clif-opt/tests/looprot_xpred.rs`: a two-test header chain
  rotates; the body offset is not carried. Both tests fail with
  `PLIRON_LOOPROT_XPRED=0`, the second with `PLIRON_LOOPROT_SUCCSINK=0`.
- `tests/joincmp.rs` (`strict_*`, `the_default_joincmp_leaves_it`, the
  non-strict `ule` case).
- `tests/coldremat.rs`: the cold block rebuilds the shift; a plain hot
  use keeps it.

All differentially checked.
