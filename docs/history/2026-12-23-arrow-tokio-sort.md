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

## The partition call and the pivot reload (second round)

Two halves, both now default on (`PLIRON_REPART_FNPTR`,
`PLIRON_LICM_FROZEN_LOOP`).

**Why the partition did not inline.** `quicksort::partition` does not call
`partition_lomuto_branchless_cyclic` by name. It calls
`(const { inst_partition::<T, F>() })(v, pivot, is_less)`: a call through a
constant function pointer. In one CGU the IR inliner sees the constant and
inlines it. But the repartitioner (`src/repart.rs`) cuts sort instances
away from their callers, and it gives a callee a cut-edge copy only if
`direct_call_insts` lists the call. That function took `FnDef` callees
only, so the partition was never copied and stayed a call in every CGU
that sorts. `PLIRON_REPART_WHY=lomuto` shows it. `REPART_FNPTR` evaluates
the operand (`const_fn_ptr`: instantiate, `eval`, a pointer whose
allocation is `GlobalAlloc::Function`) and lists the instance.

**Why the pivot reloads once inlined.** The ask was whether this is
scoped noalias or trivial escape analysis. It is neither, quite. The pivot
is `&v[0]`, not a local copy: lomuto swaps it into the slice's first
element and passes `&v[0]` and `&mut v[1..]`. So nothing about a local
escaping applies. The proof is the `&T` freeze. rustc marks `pivot:
&T` noalias readonly, and the inliner already records it
(`inline::frozen_args`, the `region_frozen_op` record, `ofz` in licm).
That record says no one writes those bytes while the inlined body runs.
licm ignored the record whenever its clobber scan flagged a writer
(`nw_w == 0`), a guard added after blind-sig's `div_rem` livelock
(2026-11-06). Every store in the partition loop shares the pivot's root
(`v + 16 + 16k` against `v + 8`), so the scan always flagged them, and the
record never helped where it mattered. `ArmBnd` proves `base + 16 + 16k`
disjoint from `base + 8`, but not a shifted counter.

`LICM_FROZEN_LOOP` trusts the record despite flagged writers when two
things hold:

- every block of the loop carries a region label nested in the record's
  region, so the whole loop runs while the freeze holds (div_rem's loop
  had unlabelled blocks), and
- the loop writes only through plain stores.

A store through the load's own root still refuses. Two more pieces were
needed:

- **Fact transfer.** When the pipeline merges two values, the fact
  transfer replaced the survivor's `operand_frozen` records instead of
  uniting them. quicksort inlines partition twice, so only one instance
  kept a record.
- **Record keys.** licm now also reads a record under the alias or
  single-source parameter its key became.

Test `pliron-clif-opt/tests/licm_frozen_loop.rs` (the positive case fails
with the knob off; an unlabelled or foreign-region latch keeps the load).
Stanza `sortfnptr`: three sort instances at 16 CGUs, the output equals
stock under every knob combination, and no `partition_lomuto` symbol is
left with `REPART_FNPTR` (6 without).

The 16-CGU repro, three sorts (instructions): LLVM 558.8M, before 615.7M,
`REPART_FNPTR` alone 701M (inlined, pivot reloaded every trip), both
643M. With both, the inner partition loops are 19/19/15 instructions, as
when they were out of line.

| | arrow | rayon | held-out |
|---|---:|---:|---|
| before | 1.3212x | 1.1388x | |
| both | **1.3107x** | 1.1388x | regex +0.05%, the rest within noise |

arrow's hot partition loop is now exactly LLVM's: 19 instructions, 3.67M
trips on both sides. rayon does not move, so the premise that "rayon and
arrow move together" did not hold. rayon's pdqsort is its own code
(`partition_in_blocks`) and already kept its pivot in a register. Its gap
is the cyclic swap loop (`NEGNOT`, `EXITPOST` above). `FROZEN_LOOP` alone
changes none of the ten popular crates; it needs the inlined partition.
The regex +22.9k is `REPART_FNPTR` alone: `Compiler::compile_finish` now
takes `from_iter_in_place` (+337k against -281k), a compile-phase function
that runs once per regex. Logged in "Review these". arrow's remaining sort
gap is the small-sort path: LLVM's `small_sort_general` (9.1M) against our
inlined insertion loop plus `bidirectional_merge` +4.1M, `sort4_stable`
+2.0M and `sort_primitive` +3.4M.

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

### Inliner remarks (second round)

The run: `PLIRON_REMARKS` over a tokio build, then `harness/remarks.py
--callee`. The callees fall into three groups. Each has a different
reason, and none of the reasons is the plain size score.

**`catch_unwind`'s `do_call`: `reject (eh)`, a structural rule.** 88 of
the 96 refusals with a body. Their costs (42 to 644) are far under the
threshold (3,860, the single-caller bonus), so the size model would take
them. The refusal is `eh_block` in `inline.rs`. The callee has EH of its
own (the task's drops), and the site is the `try` intrinsic's invoke,
whose pad catches. The inliner never inlines an EH callee at a catching
invoke. The reason is the unwinder, not the cost. The callee's own cleanup
pads would become this frame's pads. Phase 1 of the unwinder would see
them as cleanup only, so it would not find the catch, and the panic would
abort. LLVM appends the outer landing pad's clauses to every inlined
landing pad. That is the fix here too: inlined invokes take `catch =
true`, and the callee's `resume` becomes a branch to the outer pad. It is
an EH change with its own tests, not a cost-model knob.

The four 1,411-op `poll_future` `do_call`s at `poll_inner` are the
exception: `reject (score)`, 2,651 against 680. The `eh` rule would refuse
them too, because the score is tested first.

**Guard drop glue: `reject (score)`, from caps that compound.** The table
shows the refusals for each guard type. "Lean" is `inline_cost::lean_cost`
(ops), and "cost" adds 20 for each warm call. "t" is the threshold.

| callee | lean | cost | t |
|---|---:|---:|---:|
| `Result<ResetGuard, AccessError>` | 7 | 27 | 12 |
| `Result<RestoreOnPending, AccessError>` | 13 | 33 | 23 |
| `[Waker]` | 13 | 33 | 12 |
| `SetCurrentGuard` | 37 | 137 | 34 |
| `MutexGuard` | 22 | 22 | 34 (`reject (fanin)`) |

A drop glue site's threshold starts at 320 plus the site's fold/mem
savings. A local argument always has savings. Then three steps lower it:

1. `DROPLIM` caps it at 64.
2. `TWOPASS_NOSAVE` subtracts the savings again, although the cap had
   already discarded them.
3. The two-pass rescale multiplies by 170/320.

For `ResetGuard` that is `(64 - 41) * 170 / 320 = 12`.

`PLIRON_INLINE_CAPSAVE=1` (opt-in, committed) subtracts only the savings
still in `t`:

| | before | after |
|---|---:|---:|
| tokio | 1.2418x | 1.2252x (-4.56M) |
| csv | 1.0962x | 1.0996x (+1.81M: `Row::deserialize` +0.74M, `Reader::read_record` +1.07M) |
| held-out regex | | +0.48% (`CompileClass::compile` +227k) |

The rest of the popular crates and of the held-out programs did not
move. It is a trade, so it stays opt-in. The next step is to find what
csv's and regex's newly inlined glue costs. My guess is spills in the
callers they grow, not the call removal.

`MutexGuard` is `fanin`: its six calls are all cold (`warm=0`), but many
functions call it.

**`Context::enter` and TLS: `reject (external)`.** These are
`Context::get_or_init_slow` (93 sites), `defer` (29), `set_current` (25)
and `thread_rng_n`. They have no body in the calling CGU.
`PLIRON_XCRATE_BODY=1` leaves tokio's count identical (341.55M), so they
are not `cross_crate_inlinable` imports either. Where LLVM's -16.4M
`Context::enter` row inlines is still open.

So the cost model is not uniformly too stingy. One group is an EH rule,
one is two caps that compound, and one is bodies that are not there.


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

## Housekeeping (second round)

**NEGNOT, wasm.** The bench module (`bench/wasm`, `-Zbuild-std`) is
99,982 B and byte-identical with `PLIRON_NEGNOT=0` and `=1`, under two
backend keys, and the knob is in `VENDOR_KNOBS`. Default on.

**EXITPOST, placement verdict.** I built httparse at four layouts,
`PLIRON_PLACE_PHASE` 0 (off) and 36, 24, 12, base against `EXITPOST=1`:

| phase | base | EXITPOST | delta |
|---:|---:|---:|---:|
| 0 | 141.50M | 142.44M | +0.94M |
| 36 | 142.94M | 142.96M | +0.02M |
| 24 | 142.94M | 142.96M | +0.02M |
| 12 | 142.88M | 142.90M | +0.02M |

The +0.66% exists only at the unpadded layout: it is a loop head landing
on a 64-byte line. rayon's -1.8% is code, the loop going from 18 to 16
instructions. Held-out exact with it:

- compression -123k (-0.32%)
- blind-sig -58k (-0.19%)
- html -62k (-0.07%)
- json -10k
- the other four within 500

So this is not the hmget case, where all of the change was placement.
The knob stays and is on by default for aarch64 builds
(`pliron_aarch64_knob`). x86-64 keeps it opt-in: serde_json and petgraph
were +0.13% there and were not placement-checked.

## Review these

- `PLIRON_REPART_FNPTR` (default on): held-out regex +22.9k (+0.05%),
  `compile_finish` takes `from_iter_in_place`, once per regex; accepted
  for arrow -0.8%.
- `PLIRON_INLINE_CAPSAVE` stays opt-in: tokio -1.35% against csv +0.35%
  and regex +0.48%.

- `PLIRON_BUMPHOIST_CURSOR` stays opt-in: a repro win and httparse +1.3%.
- `PLIRON_NEGNOT`: aarch64 rayon -2.3%, nothing else moves, x86-64 flat.
  Flipped (second round): the wasm bench module is byte-identical with
  and without it.
- `PLIRON_EXITPOST`: rayon -1.8%, httparse +0.66% in `b`s over a pad.
  Flipped for aarch64 only (second round, below); x86-64 stays opt-in
  (hashbrown +0.76%, serde +0.13%, flate2 -0.27%).
