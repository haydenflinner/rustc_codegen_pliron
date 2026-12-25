# 2026-12-25: png's `filter_internal` (zip joins, trailing-zero compares)

Runtime polish lane, after `PLIRON_INLINE_SMALLSLOT=16` put image at
0.9918x exact. png 0.18's encoder `filter_internal` was the largest item
left in image: 8.12M exact against LLVM's 4.69M.

## The shape

`filter_internal` runs four `chunks_exact(32)` zips (Up: 2 streams, Sub
and Avg: 3, Paeth: 5), each followed by a scalar remainder, and a `0..bpp`
loop. Each zip's `next` is an if-converted `Option` join: the header tests
`len >= 32`, the two arms join the cursors, and the join tests the
`Option` again. After the niche fold that re-test reads `brif (c == 0)`,
the end test negated. Every stream's `None` goes to one remainder block,
which recomputes the remainders from `len & 31`.

`split_rejoin_tests` (step `nfold0`, default on for aarch64 since today)
already split such a join, but only a positive re-test whose two
successors had no other predecessor.

## Four knobs

A repro (`filter_internal` copied verbatim, 50000 x the four filters,
1200 bytes, `tests/pngzip` is the checked version) on macOS, retired
instructions:

| build | instructions |
|---|---:|
| LLVM | 225.1M |
| default | 363.3M |
| + `PLIRON_REJOIN_MULTI` | 306.6M |
| + `PLIRON_TZCMP` | 280.0M |
| + `PLIRON_EDGESINK_NOBACK` | 267.5M |
| + `PLIRON_TOPPAGE_LATE` | 261.8M |

Cycles: default 56M, all four 40M, LLVM 36M.

1. **`REJOIN_MULTI`.** The negated re-test is read through `neg_root`
   (`icmp eq|ne b, 0` of a 0/1 compare result), and a successor may have
   other predecessors when nothing past the join reads its values under
   that successor (such a read would need a block parameter). The niche
   fold left the re-test in its own `icmp; brif` block, so under the knob
   `nfold0` runs `fusechains` first. Joins found unsplittable no longer
   hold their blocks against another candidate (they share the remainder
   exit), so the scan runs again without them.
2. **`TZCMP`** (new step after `ivmerge`). Every chunk test is
   `len >= 32` on a length that starts as `n & !31` and steps by 32. The
   step computes known trailing zero bits (constants, `band` the max,
   add/sub/or/xor/select the min, `imul` the sum, `ishl` by a constant;
   block parameters by an optimistic fixpoint), and an unsigned compare
   against `K` with no multiple of `2^t` strictly between 0 and `K` is a
   zero test: `uge/ult K` for `1 <= K <= 2^t`, `ugt/ule K` for
   `K < 2^t`. aarch64 `cbz` instead of `cmp #0x20; b.hs`.
3. **`EDGESINK_NOBACK`.** `edgesink` moved the cursor steps onto the back
   edge, which needs a block of its own there (`add; add; b header`
   after the test). The knob leaves a back edge's computation in the
   latch. On the std corpus it is +0.03% weighted alone (mixed), and
   held-out does not move.
4. **`TOPPAGE_LATE`** (step `toppage2`, not wasm). The out cursor's
   `p + 32 == 0` test (the iterator's end in the niche) survived to the
   end. `fold_top_page_tests` runs again late and also reads `(p + k) ==
   K` as `p == K - k`, so the access through `p` that dominates it folds
   it.

After them the four main loops are LLVM's size (ours/LLVM: Up 13/11, Sub
11/12, Avg 23/23, Paeth 50/49). What is left is the remainders (LLVM
vectorizes them at VF=8; our loopvec refuses the Paeth remainder,
"interior block params") and the `0..bpp` loop. `PLIRON_VEC_REM=1` takes
the repro to 256.1M; it was measured mixed elsewhere and is not proposed.

## A bug `REJOIN_MULTI` found

The clcg corpus under the knobs had one verifier failure: regalloc2's
`greedy::build_home_live`, `uses value v3785 from non-dominating inst`.
Two candidates split in one round, the second's test passing the first
join's value on its edge. Fixes to readers of a join are applied after
all the copies, so the second test's copies kept the first join's value,
which the first split deletes. The same holds for a join's body and its
arms' jumps. Such a candidate now waits a round
(`split_rejoin_tests_with`, `copied`/`wait`, unconditional). The default
mode can meet the same shape (two joins with single-predecessor
successors that share no block), but no corpus function or build had it:
mostly the two candidates share a block (the exit, or the first's
successor is the second's branch block) and `taken` keeps them apart. Test
`rejoin_waits_for_a_join_whose_test_reads_another_join` (fails without
the guard).

## Measurements (all four on)

- image exact (callgrind): 0.9918x -> **0.9801x**; only
  `filter_internal` moves: 8.12M -> 5.67M (LLVM 4.69M). `REJOIN_MULTI`
  alone: 0.9861x, `filter_internal` 6.74M.
- image macOS, 15 rounds: instructions 0.9979x -> 0.9864x, cycles 1.0439x
  -> 1.0338x (load average 21; seven rounds at load 26 read the cycles
  the other way, +1.0%: `filter_internal` is about 3% of the workload).
- held-out exact against the `SMALLSLOT=16` default: blake3, pulldown,
  regex, compression, html within 0.000%, json +0.001%, protobuf
  +0.002%, blind-sig +0.002%. With `REJOIN_MULTI` alone blind-sig read
  +0.101% (malloc/montgomery, its build noise).
- std corpus (`clif-check codegen`): 45 functions change, weighted
  instructions -1.20% (`core::num::bignum` -61.7k from `REJOIN_MULTI`),
  static +0.06%. Per knob, weighted: `REJOIN_MULTI` -1.197%, `TZCMP`
  0.000%, `EDGESINK_NOBACK` +0.031%, `TOPPAGE_LATE` -0.044%.
- Corpora replay with `PLIRON_VERIFY=full --check`: std and clcg clean
  (after the fix above).

`TZCMP`, `EDGESINK_NOBACK` and `TOPPAGE_LATE` read `PLIRON_X=1` (any
target), `PLIRON_X_A64=1` (aarch64, where they were measured) and
`PLIRON_X=0` (off). `REJOIN_MULTI` is `=1`/`=0` only: it acts inside
`nfold0`, which is aarch64's by default.

## Default on

Flipped in the commit after the opt-in one: `PLIRON_REJOIN_MULTI` in
`DEFAULT_ON`, and `PLIRON_TZCMP_A64`, `PLIRON_EDGESINK_NOBACK_A64`,
`PLIRON_TOPPAGE_LATE_A64`. x86-64 and wasm were not measured, so those
three stay opt-in there (`=1`).
