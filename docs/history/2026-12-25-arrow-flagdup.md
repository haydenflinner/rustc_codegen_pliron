# 2026-12-25: arrow's small sort, FLAGDUP on aarch64

## 1. Re-measure on current main

Coordinator item (1) was "the arrow small-sort path, the last named arrow
residual". Re-measured at `6e3202ec` (`bench/popular/irdiff.py arrow
--iters 1 --sub`, aarch64-linux-musl, exact): arrow **1.3081x** (+42.92M
over LLVM's 139.27M). At the 2026-12-23 attribution
(`2026-12-23-arrow-tokio-sort.md`) it was 1.348x, and the sort rows
(`bidirectional_merge`, `sort4_stable`, `median3`, partition) were about
+7.4M. Now:

| row | pliron - LLVM |
|---|---:|
| `small_sort_general` | +1.46M (10.56M vs 9.10M) |
| `sort8_stable` | +0.68M |
| `sort_impl` | +0.69M |
| `quicksort` | +0.10M |
| `median3_rec` | about -0.08M |
| `sort_primitive` | +3.41M, offset by LLVM's inlined `from_iter` (-3.41M) |

So the campaign since then (`REPART_FNPTR`, `LICM_FROZEN_LOOP`, `CINC`,
`NEGNOT`, `EXITPOST`, the inliner work) bought about 5.3M of the 7.4M. The
larger arrow rows now are elsewhere: `BooleanArray::from` +8.45M (LLVM's
`spec_extend` -7.9M), `collect_bool` for `i64 is_lt` +8.27M, memchr's
`searcher_kind_neon` +7.49M, `apply_op::<i32>` +5.88M, the
`aggregate_nullable_lanes` sum/max/min rows +5.2M/+3.7M/+3.7M,
`length_impl` +3.4M.

## 2. `small_sort_general`, instruction by instruction

The hot instance is `small_sort_general<(usize, i64), sort_unstable_by(..)>`
(16-byte elements keyed by the `i64`). Two loops carry the gap:

- `insert_tail`: ours 11 instructions a trip (`sub; ldr q; str q; cmp;
  b.eq; sub; ldr; add; cmp; mov; b.lt`, 372k trips), LLVM's 10 (two
  rotated copies, 362k trips together). The sift pointer and its key's
  address are two `isub base, i` with bases 8 apart; LLVM keeps one
  address and loads the key at `[p, #-0x18]`. None of `PLIRON_ADDRDIST`,
  `_INV`, `REBASE`, `MEMREBASE` changes it. Left: about 0.37M.
- `bidirectional_merge`: ours 29 a trip, LLVM's 23 (121k trips). Six
  `cmp`s where LLVM has two (each `cset` and `csel` on an `icmp` lowers its
  own `cmp`, and `icmp sge a, b` next to `icmp slt a, b` is another), and
  `merge_down`'s `p.wrapping_sub(is_l as usize)` is `cset; neg; add lsl #4`
  (CLIF `p + (-(uextend c) << 4)`) where `sub lsl #4` does.

## 3. FLAGDUP on aarch64 (`PLIRON_A64_FLAGDUP`)

The emit-time FLAGDUP elision (`machinst/vcode.rs`: a compare with the
same key and unchanged operand registers as the tracked flag state, only
flag-free instructions between, is dead) was x64-only: aarch64 never
implemented `flag_kind`. The new one (`isa/aarch64/inst/mod.rs`) calls the
zero-destination `cmp`/`cmn`/`tst` (register or immediate) and `fcmp`
`Cmp`, keys them by form, size and immediate encoding, and calls `Neutral`
what `nzcv_free` lists minus SP pre/post-indexed accesses, plus the flag
readers that write no flags (`csel`, `cset`, `csetm`, ...). Post-index
fusions at emission push their base onto `preg_ops`' defs, so a writeback
in the stream invalidates the state; edits check their destination.

Corpus (`clif-check codegen`, aarch64): std 215 functions change, static
-856 (-1.5% of them), weighted -0.8%; clcg 1,355 functions, static -5,871.
No function gets bigger: the elision only deletes.

Exact counts against the default at `6e3202ec`:

| program | delta |
|---|---:|
| arrow | 1.3081x -> 1.3031x (-0.71M) |
| csv | -0.21M (-0.04%) |
| rayon | -0.08M |
| tokio, zstd | -0.05M, -0.04M |
| sha2, httparse, blake3 | 0 |
| html | -66.7k (-0.073%) |
| regex | -17.5k (-0.04%) |
| json, protobuf, pulldown | -5k, -3k, -2k |
| blind-sig, compression, blake3-scalar | within 1k |
| image | -2k |

`PLIRON_FLAGX=1` (the cross-block mode, propagating the state over a
single-predecessor edge) adds std -212 static / -10.6k weighted on top. It
is opt-in on x86-64 too, and on aarch64 it would need a review of the
emitted in-edges the CFG does not list (EDGEHOIST retargets, TAILDUP
copies): not done.

## 4. `x + (-y << k)` (`PLIRON_A64_NEGSHL`)

First an egraph rule, `x + (-y << z) = x - (y << z)` (the mirror of
upstream's `x - (-y << z) = x + (y << z)`): arrow -0.38M, but rayon
+68k: the cheaper `isub` made if-conversion turn `partition_in_blocks`'s
block-end pointer steps (`l = l.add(block_l)` when `start_l == end_l`)
into `csel`s, two more instructions a block. clcg: 1,480 functions, 131
worse. As an aarch64 lowering rule instead (`iadd_ineg_ishl_right/_left`,
`sub_shift`), the mid-end sees nothing: std 11 functions, all better;
clcg 651, static -1,181, weighted -164k, 29 worse (register allocation
ripples). Exact: arrow -0.38M, rayon -0.02M, the rest within 1k but
blind-sig +22.9k (allocator functions +16k; `montgomery` +9.4k with its
code byte-identical between the two builds: data, not code).

Output checksums of all eight popular crates are equal to the default's
under each knob.
