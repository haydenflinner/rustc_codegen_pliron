# 2026-12-25: arrow re-attributed; `PLIRON_ELABKEEP_EXACT`

arrow (the polars slot of `bench/popular`) was the largest gap on the
popular board after tokio converged: exact 1.2984x (LLVM 139.27M, ours
180.84M per iteration, +41.57M). driftsort's merge loop had been
instruction-identical to LLVM's since `PLIRON_A64_FLAGDUP`, so the 1.30x had
no attribution. This note re-attributes it on main (`9b8004b9`'s tree),
fixes the narrowest genus, and leaves the other two as open items.

Tools: `bench/popular/irdiff.py arrow --iters 1 --sub` (per innermost
inlined function, DWARF), callgrind per-address counts on both binaries for
the loop listings. Where one side inlined a callee into another function,
the two rows are netted (the irdiff rows `collect_bool` / `apply_op` and
`BooleanArray::from` / `spec_extend` move between symbols with inlining).

## 1. Attribution (+41.57M)

Three genera, about 33M (78%):

| genus | rows | ours - LLVM |
|---|---|---:|
| A. `collect_bool` bit-pack not vectorized | `arrow_ord::cmp` `is_lt` on `i64` (`collect_bool<apply_op<&[i64]>>` +8.27M against `apply_op<&[i64]>` -2.13M) and on `i32` (`apply_op<&[i32]>` 2.36M -> 8.24M) | **+12.0M** |
| B. 2-lane `f64` select accumulators not SLP-packed | `aggregate_nullable_lanes<f64, Sum/Min/Max, 2>` +5.24 / +3.70 / +3.70 | **+12.6M** |
| C. invariants sunk back into memchr's Rabin-Karp loop | `memchr::memmem::searcher::searcher_kind_neon` 27.16M -> 34.65M self | **+7.5M** |

The rest, about 9M, is small rows, none above 1.8M: the sort
(`small_sort_general`, `sort8_stable`, `sort_impl`) +1.8M,
`UnalignedBitChunk::count_ones` +1.7M, `filter_bits_compress` +
`filter_native<f64>` +1.7M, `Vec<u32>::from_iter(Range)` +1.3M, the
`Int64 -> Float64` cast +1.05M, `aggregate<i64, Sum>` net +0.4M, string
`length_impl<Int32>` +3.4M (pairing not settled), against `take_native`
-0.3M twice and `main` -1.2M.

### A. `collect_bool`

arrow's comparison kernels build the result bitmap 64 lanes at a time:

    for bit in 0..64 { packed |= (f(i + bit) as u64) << bit }

LLVM's loop vectorizer takes it as an OR reduction whose shift amount is
the lane index: per four lanes `cmgt v.4s` against the splatted scalar,
`ushll`/`sshll` to `2d`, `and` with a constant vector of per-lane bit
masks (`1 << bit`, kept in registers and stack slots), an `orr` tree, one
horizontal fold at the end: about 2.3 instructions an element. Ours is
`punroll` x8 scalar, about 7.5 an element: `ldr` (with its own `add idx,
#k`), `cmp; cset; add bit, #k; lsl; orr`. Open: loopvec support for a
reduction `acc |= zext(cmp) << iv`, as `(zext(cmp) & splat(1 << lane))`
per vector with the mask vector stepped by `<< vf` per vector trip. Check
how general it is first: packed bit extraction appears in bitmap and
compression code, but if the rule fires on this kernel shape only it is
overfit and stays opt-in.

### B. nullable `f64` aggregates

`aggregate_nullable_lanes::<f64, _, 2>` keeps two accumulators and walks
the validity bitmap two values a step. LLVM packs the two lanes into one
`v2f64` (SLP): `Min`/`Max` compare with `total_cmp` as vector
`cmlt`/`ushr`/`eor`/`cmgt`, build the null mask from the validity bits and
select with `bit`, 21 instructions a step; ours is scalar, 28
(`mov x, v.d[0]`, `asr`/`eor` per lane, `cmp`/`ccmp`/`fcsel` twice). `Sum`
is 15 scalar instructions a step (`ldp d17, d16; fadd; cmp; fcsel` per
lane) against LLVM's vector loop (8.06M in all). Open: `PLIRON_SLP_ACC`
(`slp.rs`, `run_acc`) takes accumulators that are one op per lane; extend
it to a lane accumulator that is a `select`/`fcsel` of the op and the old
value on a per-lane mask (the mask a lane-wise tree over the bitmap word),
the image resize work being the precedent for the family paying outside
its crate.

### C. memchr Rabin-Karp (fixed below)

    loop {
        if self.hash == hash && is_equal_raw(cur, nstart, nlen) { return Some(cur); }
        if cur >= end { return None; }
        hash.roll(self, cur.read(), cur.add(nlen).read()); // reads self.hash_2pow
        cur = cur.add(1);
    }

licm hoisted both `self.hash_2pow` (`load readonly can_move v0+100`, after
the loop's two exit tests) and `end = hstart + hlen - nlen`. The late
pipeline `egraph` (after `coldrets`) sank the load back into the loop
body, and the compile path's egraph sank `end` (`dgvn` had hoisted it
again): 13 instructions a byte, LLVM 10. `PLIRON_ELABKEEP_DEBUG=1` named
the rule: `break at loop6: orig_in false args_in false`, so the def and
its operand were outside the loop and only the operand rule (`ELABKEEP`
keeps a hoist unless every operand is used in the loop anyway) said sink.
Its `UseBlocks` keeps three use blocks and then answers "used everywhere";
`v0` (`&Searcher`) is read in a dozen blocks of the NEON path.

## 2. `PLIRON_ELABKEEP_EXACT`

Each value also records the headers of the innermost loops its uses sit in
(up to four, blocks outside every loop record nothing), and the operand
rule asks those: a use in loop `inner` is a use in `l` exactly when
`inner`'s header is in `l` (an O(1) interval test). The loop becomes 10
instructions (`ldp w23, w26, [x0, #0x60]` ahead of it).

With every loop, regex's `Fsm::exec_byte` was +447k (+6.2%): its varint
decode loop makes one trip a byte, and the bound its multi-byte path reads
(`p + len - 1`, operands the outer loop's parameters, unused in the inner
loop) moved from that rare path into the inner preheader, once per outer
trip. A licm hoist out of an inner loop pays only if the inner loop makes
more than one trip, which nothing static tells; the old rule had undone it
by accident. So the exact answer is used for outermost loops only, where a
kept value runs once per call; an inner loop keeps the old answer.

Exact instructions (callgrind, aarch64-linux-musl), knob on against main:

| | before | after |
|---|---:|---:|
| arrow | 180.84M (1.2984x) | **176.42M (1.2667x)** |
| zstd, rayon, sha2, csv, httparse, blake3, tokio | | equal to the instruction (csv +0.01M, tokio +0.01M run to run) |
| held-out regex | 45,084,342 | 45,083,800 |
| compression | 38,537,970 | 38,534,874 |
| json | 45,535,527 | 45,529,524 |
| protobuf | 59,179,124 | 59,178,406 |
| blind-sig | 30,625,828 | 30,626,312 |
| blake3, pulldown, html | | within 35 |

In arrow only `searcher_kind_neon` changed (-4.42M an iteration). Test
`pliron-clif-opt/tests/aarch64_elabkeep_exact.rs` (the loop with a cold
call on the hash hit, as memchr keeps `is_equal_raw`; at `=0` the
`#100` load is in the loop body). x86-64 not measured, so the default is
for an aarch64 build (`PLIRON_ELABKEEP_EXACT=1` any target, `=0` off). Crates matrix not run.

After it arrow's gap is +37.15M: A (+12.0M) and B (+12.6M) are 66% of it,
left open (PARITY "arrow").
