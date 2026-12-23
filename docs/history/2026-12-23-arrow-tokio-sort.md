# 2026-12-23: arrow and tokio attributed, the sort loops

Popular crates, aarch64-linux-musl callgrind exact counts
(`bench/popular/irdiff.py CRATE --iters 1 --sub`), at b4753aa0:
arrow 1.348x, tokio 1.242x, rayon 1.196x. Neither arrow nor tokio had been
attributed before.

## arrow (+48.4M): half of it is a sort

arrow's driver sorts a `(u32, i64)` index by key
(`sort_unstable_by(|a, b| a.1.cmp(&b.1))`, core's ipnsort), filters with
string and integer predicates, and aggregates. By function (pliron - LLVM):

| row | delta | what |
|---|---:|---|
| `partition_lomuto_branchless_cyclic` | +39.1M | LLVM inlines it into `quicksort` (-28.9M on its side) |
| `bidirectional_merge`, `sort4_stable`, `median3` | +7.4M | small-sort pieces; LLVM's `small_sort_general` -9.1M |
| `BooleanArray::from` (string predicate) | +8.45M | |
| `collect_bool` for `i64 < k` | +8.27M | |
| memchr searcher (`rabinkarp` lines) | +7.5M | |
| `apply_op` `i32 < k` | +5.9M | |
| `aggregate_nullable_lanes` f64 sum / min / max | +5.2M / +3.7M / +3.7M | |
| `length_impl` | +3.4M | |
| `take_native` (two instances) | +1.8M each | |

By line: `cmp.rs:2316` (`three_way_compare`) +15.6M, `f64.rs:1375-1376`
(`total_cmp`'s bit flip) +9.9M, arrow-ord `sort.rs:639` +6.8M. So the
gap is not mostly arithmetic over arrays. About half is the sort, and
the rest is compare kernels that build bitmaps and null-aware
aggregates. The bitmap and aggregate kernels are the next arrow item.

## The sort loop (arrow and rayon)

Repro: `Vec<(u32, i64)>` of 1<<20 sorted by `.1`. macOS retired
instructions: LLVM 254.9M, pliron 320.6M. The hot loop is
`partition_lomuto_branchless_cyclic`, unrolled by two: 25 instructions
against LLVM's 19. The excess:

1. **`cset; add` instead of `cinc`, twice.** The aarch64 rule
   `PLIRON_CINC` existed but tested the compare with
   `value_has_multiple_uses`. That mark is transitive: a counter that the
   back edge passes and the exit reads has two uses, so the mark spreads
   to the compare and the rule never fired in a loop. The fix tests the
   direct use counts of the compare and of its `uextend`
   (`value_direct_use_count`). The `uextend` half came from the unit
   test `cinc_declines_multiuse`, which the first version failed: the
   gate caught it.
2. **`sub x7, x1, #16; add x1, x7, #16`.** `bump_hoist`'s phase 2 kept
   the first `p - 16` in the header, a plain address, as the bump, and
   rebuilt every later `p` from it. `PLIRON_BUMPHOIST_CURSOR=1` keeps only
   a step that an edge into the header passes back. Loop 23 -> 21, repro
   303.9M -> 286.9M; but httparse 1.4094x -> 1.4281x and nothing else
   moved, so it stays opt-in.
3. **The pivot key is reloaded every trip.** LLVM proves that the stores
   to `v[1..]` miss `v[0].1`. `PLIRON_SCOPED_PHI_RO=1` / `_ALL=1` made it
   worse (323M). Open.

`PLIRON_CINC` with the fix (default on since this round, `=0` off):

| crate | before | after |
|---|---:|---:|
| rayon | 1.1963x | 1.1388x |
| arrow | 1.3477x | 1.3213x |
| csv | 1.1020x | 1.0962x |

blake3, zstd, sha2, httparse, ripgrep, tokio and image were unchanged.
Held-out exact counts were within noise (json -1.1k, blind-sig +7k, which
is its RNG band, the rest within ±600). It is an aarch64 lowering rule,
so there is no x86-64 leg. The stanza `cinc` checks every predicate on
i32/i64/u32/u64 against stock and a branchy model at `-O` and
`-Copt-level=0`, and requires ≥ 8 `cinc` in the object (1 before the
fix, 20 after).

### rayon is a different sort

rayon sorts `u32` with its own pdqsort (`rayon::slice::sort::recurse`,
`partition_in_blocks`). With CINC its two trace loops (`*end_l = i as u8;
end_l = end_l.add(cmp as usize)`) are 7 and 8 instructions, against
LLVM's 8 and 8. The gap is the cyclic swap loop: 18 instructions a trip
against LLVM's 10, run 802k times (about 6.4M of `recurse`'s +7.1M):

```
add x22, x18, x17 ; ldrb w22, [x22, #1]     start_l[i + 1]
add x26, x20, x17 ; ldrb w28, [x20, x17]    start_r[i], again
ldr w27, [x5, x22, lsl #2]
add x28, x28, #1  ; neg x28, x28            -(start_r[i] + 1)
str w27, [x3, x28, lsl #2]
...
add x22, x17, #1 ; cmp x30, x22 ; b.ls exit
mov x17, x22 ; b top
```

- **`mov; b` on the back edge.** The loop block is rotated in the final
  CLIF. But the exit block computes `start_r` from the *old* counter
  (`v212 + ss2`), while the back edge passes `v75 = v212 + 1`. The two
  overlap, so regalloc copies on the back edge and the split edge needs a
  jump. LLVM rewrites exit values in terms of the incremented value.
  `PLIRON_EXITPOST=1` (vendored compile path, after the egraph, which
  would fold `(p + c) - c` back to `p`) does the same. A header parameter
  `p` whose every back edge passes `a = p + c`, read in a block outside
  the loop that `a`'s definition dominates, is read there as `a - c`.
- **`add; neg` for `-(x + 1)`.** `PLIRON_NEGNOT=1` (vendored egraph
  rule) rewrites it to `~x`, one `mvn`. Upstream has only the reverse.

The standalone repro (`partition_in_blocks`' swap loop with local offset
arrays) goes from 18 to 16 instructions with `EXITPOST` and to 14 with
both. Left over: the two index `add`s, where LLVM steps `start_l` and
`start_r` as pre-indexed pointers, and the reload of `start_r[i]`, which
was loaded as `start_r[i + 1]` one trip earlier. The reload stays because
loadfwd has no proof that the stores to `v` miss the stack offset arrays.

| crate | CINC | + NEGNOT | + EXITPOST | both |
|---|---:|---:|---:|---:|
| rayon | 1.1388x | 1.1129x | 1.1179x | 1.0918x |
| httparse | 1.4094x | 1.4094x | 1.4187x | 1.4187x |
| csv | 1.0962x | 1.0962x | 1.0972x | 1.0972x |

With both, the other seven crates do not move. NEGNOT on held-out:
within noise (protobuf -1.0k, blind-sig -0.9k in its RNG band, the rest
±100). EXITPOST's httparse delta is all unconditional `b`: the same code
in registers, except that a loop head moved onto a 64-byte line, so the
preheader jumps over its pad (280k) and one more fallthrough became a
jump. That is placement, but the popular crates have no placement
harness to prove it.

x86-64 (big-vps, 8-app + appbench-ext, exact `instructions:u`, each knob
alone against the default):

| knob | syn | serde | toml | flate2 | tiny-skia | hashbrown | petgraph | rest |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `NEGNOT=1` | +0.037% | +0.001% | -0.005% | 0 | -0.009% | -0.378% | +0.022% | 0 |
| `EXITPOST=1` | +0.037% | +0.128% | -0.008% | -0.265% | -0.032% | +0.757% | +0.130% | 0 |

(hashbrown's RandomState moves it ±0.3% between runs of one binary.)
NEGNOT leaves both suites' `.text` the same size. Both stay opt-in. NEGNOT
could be flipped after a wasm module check. EXITPOST needs a placement
verdict on aarch64 and a look at serde_json and petgraph on x86-64.

## tokio (+66.5M): calls and drop glue in poll state machines

tokio's driver runs a ping-pong of tasks on the current-thread runtime
and a semaphore, so it is new territory: none of our benches polls
futures. By function:

- `catch_unwind`'s `do_call` closures around task polls stay out of line:
  8.86M + 5.9M + 2.36M + 1.5M. A small `do_call` does inline (checked
  with a scratch `catch_unwind(|| small())`), so this is the cost model
  on big scheduler closures, not a structural refusal.
- Guard drop glue stays out of line: `ResetGuard` 3.26M,
  `[Waker]` 2.93M, `RestoreOnPending` 1.58M, `MutexGuard` 1.57M. Line
  `ptr/mod.rs:853` (`drop_in_place`) adds up to +10.7M.
- `memset` +5.75M, where LLVM has none (its call site is not traced
  yet; a zeroing that LLVM expands inline or drops).
- `poll_acquire` +8.1M, `PollFn::poll` +7.7M, the ping-pong closure
  +11.6M, `wake_by_val` +5.2M.
- LLVM inlines `Context::enter` and the runtime's thread-local access
  (-16.4M and -10.1M rows on its side, where those bodies are part of
  their callers).
- Atomics differ in the other direction: LLVM calls the outline atomics
  (`__aarch64_ldadd8_relax`, `__aarch64_cas8_acq_rel`), and we inline
  LSE/LL-SC sequences. That is not where the gap is.

So the tokio genus is inlining around poll. Closures that run once per
poll, and guards whose drop is a few stores, are calls. Each poll also
pays a TLS lookup that LLVM's inlined `Context::enter` folds away. The
next step is an inliner remark run (`PLIRON_REMARKS`,
`harness/remarks.py --callee do_call`) to see which threshold refuses the
`do_call` closures, and why `ResetGuard`'s drop (two stores to a TLS
cell) is not lean. No fix this round.

## cast_pixels (image): what stride-3 vectorization needs first

image's Rgba -> Luma path (`clamp_rgb_luma` over `f32` pixels, +32M) is
run by LLVM 16 pixels an iteration with `ld3.4s` and `fmla.4s`. A scratch
copy (`luma`: `dst.iter_mut().zip(src.chunks_exact(3))`, coefficients
zipped with the pixel; `luma_idx`: `src[3 * i + k]` with `i <
min(dst.len(), src.len() / 3)`) shows that the de-interleave is not the
first thing missing:

- `luma`: loopvec bails with "gather loop ... not innermost". The 3-trip
  pixel loop is still a loop when loopvec runs. It is unrolled later, so
  the final code looks scalar and straight.
- `luma_idx`: "early exit needs no stores, no reducs". The bounds checks
  `3i + k < len` stay in the loop. `i < len / 3` implies them, but
  `bcheck` does not see through the `udiv`.
- loopvec already has strided lane-gather streams (stride >= 2, loads
  only, per-lane loads joined by `insertlane`). Once either loop reaches
  it, the three channel streams are three stride-3 gathers.

Design, in order:

1. Get the pixel loop into loopvec's shape. Either run a full `unroll` of
   constant-trip inner loops ahead of `loopvec` (the zip trip is the
   `chunks_exact` constant), or teach `bcheck` that `i < n / k` bounds
   `k * i + j` for `j < k`. Each is a small pass change, and either one
   alone vectorizes with gathers.
2. Interleaved emission. When a loop has `k` (2..4) gather streams with
   stride `k` at offsets `0..k` from one base, load `k` contiguous
   vectors and de-interleave. On aarch64 this would be a vendored
   `a64_ld3`/`ld4` op (multi-result, as with the crypto ops). Elsewhere it
   is `2k` two-input `shuffle`s (wasm `i8x16.shuffle`, x86 `pshufb` /
   `shufps`). The matching store side (`st3`, Rgba -> Rgb in
   `cast_pixels_from_subpixels`, +5.4M) can follow.

Sizing: step 1 is about a day and is where the first win is. Step 2 is
two or three days on aarch64 (op, lowering, interpreter support for
diffcheck, then loopvec) plus the shuffle fallback. Neither part is a
cheap "stride-3 only" subset, because the gather streams already cover
the cheap part. Parked as a documented follow-up. Step 1 should come
before step 2.

## Review these

- `PLIRON_BUMPHOIST_CURSOR` stays opt-in: a repro win and httparse +1.3%.
- `PLIRON_NEGNOT`: aarch64 rayon -2.3%, nothing else moves, x86-64 flat.
  A flip candidate once the wasm bench module is checked.
- `PLIRON_EXITPOST`: rayon -1.8%, httparse +0.66% in `b`s over a pad
  (placement?), x86-64 mixed (hashbrown +0.76%, serde +0.13%, flate2
  -0.27%).
