# 2026-12-25: fdeflate's `write_bits` reloads `nbits` (image)

After the crc32 work (`2026-12-25-crc32-pmull.md`), image's largest
instruction gap in code that runs on every image was fdeflate's encoder:
`Compressor::write_data` +1.76M and `write_run` +0.48M exact per iteration
against LLVM. Both are `write_bits`, inlined:

```rust
self.buffer |= bits << self.nbits;
self.nbits += nbits;
if self.nbits >= 64 { self.writer.write_all(..)?; .. }
```

## The reload

In `write_data`'s per-byte loops (a chunk's leading or trailing bytes,
`for &b in &chunk[..] { self.write_bits(..) }`) our loop was 15
instructions to LLVM's 13, and one of them was `ldrb w5, [x19, #0x38]`:
`self.nbits` loaded every trip while `w3` already held it. Both compilers
store `buffer` and `nbits` back each trip (`writer.write_all` may write
anywhere), but LLVM keeps the values in registers.

The CLIF has two reads of the field in the loop body: `load.i8 v0+40` for
the `+=` and `uload8.i64 v0+40` for the shift amount (lowering folds the
`as u64` into the load). loadfwd's load PRE (`pre`) took only plain `load`.
It gave the `load.i8` a loop-header parameter fed by the stores on the back
edges, while the `uload8`, which comes first in the body, stayed a load.

## Change

`PLIRON_LOADPRE_EXT=1` (opt-in): in `pre`'s scan, an extending load whose
narrow location is known at that point (`St::Local`, or `St::In` through
`start_val`, which makes the header parameter) is replaced by
`uextend`/`sextend` of that value. A miss records nothing (the result is not
the location's type). `=2` also calls `edge_pre` for a miss; its
compensating loads are plain `load.<loc type>` from the load's address.

A repro (`write_bits` over a 4 KiB slice into a `Cursor<Vec<u8>>`, 2,000
times, macOS):

| build | instructions | cycles |
|---|---:|---:|
| default | 161.6M | 33.6M |
| `PLIRON_LOADPRE_EXT=1` | 153.4M | 30.6M |
| LLVM | 141.7M | 32.6M |

What is left in that loop is a `mov` between two loop parameters that carry
the same value: PRE gave the cursor's `vec.len` two parameters, which are
equal on every edge only through each other (a cycle of block parameters),
so `sameargs` and `dupweb`, which need the same SSA value on every edge, do
not merge them.

## Measurements

| | image exact | `write_data` | `write_run` | `read_compressed` |
|---|---:|---:|---:|---:|
| default | 0.9760x | 20.12M | 4.09M | 20.29M |
| `=1` | 0.9735x | 19.38M | 4.25M | 20.29M |
| `=2` | 0.9712x | 19.38M | 4.25M | 19.76M |
| LLVM | | 18.36M | 3.61M | |

`write_run` gets worse under both: its inner loop (`while run >= 258`)
loses the reload (14 -> 13 instructions), but the forwarded value holds one
more callee-saved register across the function (`stur x28` and its reload
in every call).

Held-out exact against a fresh default build:

| | blake3 | pulldown | regex | compression | html | json | protobuf | blind-sig |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `=1` | -0.068% | 0.000% | -0.007% | -0.000% | -0.000% | -0.001% | -0.000% | +0.029% |
| `=2` | -0.068% | 0.000% | -0.007% | +0.153% | -0.000% | +0.026% | -0.000% | -0.026% |

(blind-sig's moves are `num_bigint_dig::montgomery`, which shifts by about
±9k between unrelated builds.)

std corpus (`clif-check codegen`, weighted by static loop depth): `=1`
changes 9 functions, static -68, weighted -8,370, none worse
(`miniz_oxide::inflate::core::decompress_with_limit` -6,660). `=2` changes
14: weighted -9,501, but `std::path::Components::next` +1,297,
`miniz_oxide`'s `init_tree` +1,102, `Path::normalize_lexically` +641,
`absolute` +640. Those are the extension cost: `init_tree` read a table byte
once with `ldrb` and compared the zero-extended register three times; with
the byte as an `i8` parameter each compare is `uxtb; cmp`. Restricting
`=2`'s edge PRE to blocks inside loops (tried) did not drop them. The
differential check on std and clcg under `=1` matches the default (3,661 /
33,615 ok, the same inconclusive rows, no panic).

Tests: `pliron-clif-opt/tests/loadpre_ext.rs` (`=1`, the field loaded
before the loop: the `uload8` and an `sload8` in the body read the header
parameter) and `loadpre_ext_edge.rs` (`=2`, no load before the loop); each
fails without its mode.

## Flip (same day)

`PLIRON_LOADPRE_EXT=1` in `DEFAULT_VALUES`. macOS (`bench/popular/run.py
image --rounds 15`, ratios to LLVM): instructions 0.9822x -> 0.9787x,
cycles 1.0226x -> 1.0201x, wall within noise (1.0253x -> 1.0303x, spread
0.3-0.6%). The eight other popular crates: zstd -6k (`decode_literals`),
tokio ±6k in the functions that move between any two builds, the rest
equal. `=2` stays opt-in (compression +0.15%).
