# 2026-12-25: png Paeth unfilter, the carried chain (`PLIRON_RECASSOC`, `PLIRON_A64_UABDL`)

image's largest cycles excess against LLVM was png's Paeth unfilter, with
fewer instructions than LLVM. macOS samply, ITERS 200: it took 15.8% of
our time and 12.0% of LLVM's (ours scaled by the 1.02x cycle ratio). Every
sample landed in the 3-byte loop.

## Why fewer instructions ran slower

`slprec` (2026-12-23) turns the loop into one vector tree a pixel, with the
left pixel `a` and the upper-left pixel `c` carried in vector registers.
The 3-byte loop is 34 instructions a pixel; LLVM's is about 45, two lanes
in a vector and the third scalar. The loop is latency-bound: each pixel
reads the pixel just written. The dependent chain from `a` to the next
`a` was 8 vector ops:

    ushll a -> sub (a - c) -> abs -> smin -> cmgt -> uzp1 -> bsl -> add

LLVM's is 7: `and -> uabd -> umin -> cmhi -> bit -> uaddw`, or the `pc`
path through `sub; add; abs`.

Repro `$S/pa/pa3.rs` (png 0.18's aarch64 `filter_paeth` and its 3-byte
loop, 3072-byte rows, 4000 rows, macOS `/usr/bin/time -l`):

| build | instructions | cycles | cycles/pixel |
|---|---:|---:|---:|
| LLVM | 213.7M | 68.4M | 16.7 |
| pliron | 172.0M | 78.9M | 19.3 |
| `A64_UABDL=1` | 172.0M | 76.1M | |
| `RECASSOC=1` | 176.5M | 77.2M | |
| both | 168.0M | 61.4M | 15.0 |

Cycles move about 2M between runs of one binary.

## The two changes

- **`PLIRON_A64_UABDL`** (vendored aarch64 lowering). `iabs(isub(uwiden_low
  x, uwiden_low y))` is one `uabdl` from the narrow vectors, and the
  `uwiden_high` pair one `uabdl2`. Both are new `VecRRRLongOp`s. Paeth's
  `pa = |b - c|` and `pb = |a - c|` were `ushll; ushll; sub; abs` each.
- **`PLIRON_RECASSOC`** (step `recassoc` after `slprec`,
  `pliron-clif-opt/src/recassoc.rs`). The loop may be one block, or a
  header plus a latch that only the header enters. When it carries a
  vector (a parameter whose back-edge argument depends on it), an add/sub
  tree that mixes the carried value with this trip's values is regrouped
  so the carried value enters last. `pc = |(a - c) + (b - c)|` becomes
  `|a + ((b - c) - c)|`, and the add is one `uaddw` from the byte vector
  (an existing vendored rule).

The chain is now 6 ops: `uaddw -> abs -> cmgt -> uzp1 -> bsl -> add`, and
the `uabdl -> smin -> cmgt` and `uabdl -> cmgt -> uzp1 -> bsl -> bsl`
paths are the same length. The two knobs work only together. Alone, the
regrouping keeps `a - c` for its `iabs` and adds an op (+4.5M instructions,
no cycle change), and `uabdl` alone leaves the `pc` path at 8 ops.

## Results (both knobs)

- **image exact** (callgrind): 0.9735x -> **0.9716x**.
  `png::filter::paeth::unfilter` 17.49M -> 17.02M (LLVM 22.67M).
- **image macOS**, 15 rounds:

  | | instructions | cycles | wall |
  |---|---:|---:|---:|
  | default | 0.9797x | 1.0330x | 1.0352x |
  | both knobs | 0.9785x | **0.9764x** | **0.9922x** |

  This is the first image row under LLVM in cycles.
- **Held-out exact:** all eight programs unchanged; the largest move is
  regex +0.0012%. rust-json is +7.9k against the older `lpe1` build, but
  a fresh default build has the same count (rca2 45,600,320 against
  45,600,342): main moved, not the knobs.
- **Corpora:** std and clcg `clif-check codegen`, no function changes.
  std `report --check` under `PLIRON_VERIFY=full` is clean.
- **Popular crates** (exact): zstd, arrow, rayon, sha2, csv, httparse,
  blake3 and tokio are all unchanged, to the 0.01M.

## Flip

`PLIRON_RECASSOC_A64` is in `DEFAULT_ON`, and the vendored `PLIRON_A64_UABDL`
reads `!= "0"`. `RECASSOC` is read only on aarch64, where `uabdl` absorbs the
inner op it keeps. On other targets it would add an op for no gain, so
`PLIRON_RECASSOC=1` turns it on there explicitly. Stanza `slprec` checks
that the default object has `uabdl` and `uaddw` in every width's loop, and
that the off switches remove both.

## Tests

- `pliron-clif-opt/tests/recassoc.rs`: a one-block loop, where both
  regroupings are checked in the interpreter; a header-plus-latch loop; and
  a loop whose vector parameter is not a recurrence, which must be left
  alone.
- Stanza `slprec`: png's own loop at widths 3, 4, 6 and 8 under both knobs
  off and on, output equal to stock under the verifier. On aarch64, with
  the knobs, each loop has `uabdl` and `uaddw`.
