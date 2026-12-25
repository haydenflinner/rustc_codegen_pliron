# Why regalloc2 is vendored

Vendored from crates.io regalloc2 0.15.4 (upstream commit
`1d49a549294b242255e3fac949d410b1612f72a2`; sync rework 2026-12-04). The
original patch series was extracted from 0.15.2 and replayed patch-by-patch
onto 0.15.4. Keep/drop decisions from that rebase: local frequency, region,
use-cluster, post-opt and greedy/MCTS work is retained; the experimental
`PLIRON_RA2_COLDSPLIT` fork is deliberately dropped in favour of upstream's
native cold splitting (including the 0.15.4 quadratic-use-list fix); the
opt-in LOOPDEPTH dominance test now builds its domtree lazily so the default
allocator keeps upstream's cheaper CFG construction. Upstream's
`Function::is_block_cold` defaults to the legacy `block_is_cold` hook for
compatibility with the vendored Cranelift implementation. Changes, each
marked `PLIRON:`: the spill-priority change below (default on), and the
runtime knobs `PLIRON_RA2_XBLOCK` and `PLIRON_RA2_MERGEDEPTH` (default off;
sections further down). The spill priority: in `src/ion/process.rs` it divides the spill weight by
`4 * isqrt(len)` instead of `len`, so long-lived values with many uses (e.g.
`self` across a large inlined lexer function) keep a register. Build with
`RA2_LINEAR=1` in the environment to get upstream behavior back.

Measured (codegen-improvements.md): rustc_lexer `Cursor::advance_token` stack
references 292 -> 91; stage2 regex-syntax instructions -0.2% / -0.3%.

TODO: once proven out, submit upstream (bytecodealliance/regalloc2) and drop
this copy plus the `[patch.crates-io]` entry in the root Cargo.toml.

## `PLIRON_RA2_XBLOCK=1` (runtime, default off): redundant moves across a call's return

`src/ion/moves.rs`: the redundant-move eliminator clears its state at
every block boundary. Under the flag it keeps the state when the next
block's only predecessor is the block right before it (Cranelift's
`try_call` return blocks); the instructions in between still clear what
they define or clobber. That elides a reload's store back into its own
spill slot after the call, and other moves whose source and destination
already hold the same value. `src/lib.rs` links `std` under the default
`std` feature for the env read. regex-syntax: `__text` -2,272 B,
spill stores -115 (docs/history/2026-10-27-spills2.md). Checked with
`PLIRON_RA_CHECK=1` (the regalloc2 checker).

## `PLIRON_RA2_MERGEDEPTH=1|2|3` (runtime, default off): loop-depth merge order

`src/ion/merge.rs`: blockparam merging normally walks the edges in order.
Under the flag it merges the edges of the deepest loops first (by
`approx_loop_depth`; ties: `1` keeps edge order, `2` shortest live range
first, `3` longest first), so a loop-carried value
shares the parameter's register and the remaining move lands on the
preheader edge instead of the back edge.

## `Output::edit_vregs` (always on): the vreg each edit's destination holds

`src/ion/data_structures.rs` (`Edits::add_for`, `take_vregs`, paired sort),
`src/ion/moves.rs`, `src/ion/mod.rs`, `src/lib.rs`: the parallel-move
resolver already knows `to_vreg` for each resolved move; it is now kept
in `Output::edit_vregs` alongside `edits` (empty from the fast
allocator). Cranelift uses it to rematerialize constant and address
reloads (cranelift-codegen PLIRON_PATCH 76).

## Five workstreams (2026-11-18): stats, USESPLIT, greedy

- `Output::stats`: `splits_minimal`, `splits_use_cluster`, `splits_region`
  (`data_structures.rs`); `PLIRON_RA_STATS=1` / explain prints
  `ra2stats:` from Cranelift `compile.rs`.
- `PLIRON_RA2_USESPLIT` (default on since 2026-11-18, `=0` off): before
  `MAX_SPLITS` → minimal, cut at the largest use-free gap
  (`try_use_cluster_split` in `process.rs`; `_GAP` default 128;
  single-block unless `_MULTIBLOCK=1`). Spillset `use_cluster_done`
  prevents loops. blake3 −154k, blind-sig −41k non-nop.
- `Algorithm::Greedy` + `PLIRON_RA_ALGO=greedy` (`src/greedy/`): all-spill
  homes + reload/spill/edge edits (checker-clean, 20k rafuzz seeds).
  `PLIRON_RA_GREEDY_COLOR=1`: per-block linear scan promoting single-block
  non-param vregs (branch args OK; params stay spilled; clobber /
  foreign-FixedReg aware). Checker-clean on 10k rafuzz seeds; unmeasured
  on held-out. `tools/rafuzz` mixes greedy and `GREEDY_COLOR=1`.
- `Algorithm::Mcts` + `PLIRON_RA_ALGO=mcts` (`src/mcts_ra.rs`,
  `greedy::run_mcts`): Gumbel-root / prior-shaped PUCT over homes for
  single-block non-param vregs. Prior prefers already-used pregs (lower
  footprint), deprioritizes new pregs and spill; FixedReg pin boost +
  clobber/foreign-fixed forbid lists from greedy. Branching capped to
  top-M free pregs + spill (`PLIRON_RA_MCTS_TOPM`, default 8). Reward =
  `-(preg_count + 8*spills)`. Sims: `PLIRON_RA_MCTS_SIMS` (256);
  `PLIRON_RA_MCTS_GUMBEL=0` disables root Gumbel. `tools/raproof
  --algo mcts` reports `preg_pressure`. Default-off. Log:
  `docs/history/2026-11-18-ra-mcts.md`.
- `src/prove.rs` + `tools/raproof`: interference-graph certificates —
  max-clique lower bound and (≤48 verts/class) chromatic upper bound —
  compared to the heuristic's distinct-preg footprint; `check_bound`
  re-verifies every cert; `try_fewer` / `--prove-fewer` searches for a
  colouring with K < heuristic footprint (trade-compute dial:
  `--budget`). See `docs/regalloc.md` "Proof engine" and
  `docs/history/2026-11-18-ra-raproof.md`.
- `PLIRON_RA_PROOFCOLOR=1` (opt-in, needs `GREEDY_COLOR=1`): greedy
  applies a checked chromatic colouring when the class has ≤
  `MAX_EXACT` verts — rematches single-block non-param homes if their
  footprint exceeds `upper_k`, and steers emit temps toward the
  colouring's K pregs (`greedy/mod.rs` `proof_recolor`). Fitness
  `match/(match+above_opt+1)` on the fixed 40-seed window: greedy
  COLOR 0.20 → COLOR+PROOFCOLOR 0.30; rafuzz 2k seeds green. Remaining
  `above_opt` rows are edit temps that need a preg while all K proof
  homes are live (abstraction gap). See
  `docs/history/2026-11-18-ra-raproof-learn.md`.

## `Function::is_remat` (`PLIRON_RA2_REMATW`, default 7 since 2026-11-18)

`src/lib.rs` (trait hook, default `false`; `rematw_mode`), `src/ion/process.rs`
`recompute_bundle_properties`: a bundle whose every range's vreg is
rematerializable takes a reduced spill weight instead of the long-range
sqrt normalization, as LLVM halves the weight of rematerializable
intervals. Default mode `7`: `/2` only when the bundle has at least
`PLIRON_RA2_REMATW_MINUSSES` uses (default 8). `=0` off. Other modes:
`1` always `/2`; `2` no-call; `3` call-cross; `4` `/4`; `5` `prio>64`;
`6` `uses≤MAXUSES`. Cranelift fills `remat_vregs` whenever the knob is
not `0`. Held-out (copies=2): pulldown −0.21%, protobuf +0.017%, html
+0.006%; see `docs/history/2026-11-18-ra-night.md`.

## `Function::no_param_merge` (Cranelift shrink-wrapping, opt-in)

`src/lib.rs` hook (default `false`), `src/ion/merge.rs`: blockparams of
the named block are not merged with their inputs, so the live-range
split Cranelift's `shrink_split` makes at the save block survives.

## `set_explain` / `explain!` (runtime, debug): why a value was spilled

`src/lib.rs` (thread-local flag, `explain!` macro), `src/ion/process.rs`
(`explain_bundle`, events in `process_bundle`, `split_and_requeue_bundle`,
`split_into_minimal_bundles`): with the flag set, every bundle processed,
register granted, eviction, split decision (with the cheapest conflict
set and its weights), requirement conflict, split point and minimal-bundle
fallback prints a `ra2x:` line naming the bundle's vregs, its code range,
use count, spill weight and loop depth. Cranelift re-exports
`set_explain`; pliron sets it from `PLIRON_RA_EXPLAIN=<symbol substring>`
and also dumps that function's pre-regalloc VCode, so a vreg in the log
can be matched to its instructions.

## `PLIRON_RA2_LOOPDEPTH=1` (runtime, opt-in): dominance-checked back edges

`src/cfg.rs`: `approx_loop_depth` counted every edge to an earlier block
as a loop back edge. Cranelift lays cold blocks out last, and cold paths
that rejoin hot code look like back edges: regex's `next_state` reached
"depth" 16, use weights (`1000 * 4^depth`) hit the bundle weight cap
(12 bundles at exactly 26843545), and ties decided which hot value kept a
register. Under the flag only an edge to a block that dominates its
source counts (max depth 6, no capped bundles). The back edges are also
recorded (`CFGInfo::back_edges`).

## `PLIRON_RA2_LOOPSPLIT=1` (runtime, opt-in): split at the hottest use's cycle

`src/ion/process.rs` `process_bundle`: when a bundle must split, find the
innermost cycle around its hottest use (the shortest recorded back edge
`u -> h` with `h <= use block <= u`) and split at that cycle's entry
(bundle starts before it) or exit (bundle starts inside and runs past
it), without trimming the loop piece to its uses. regalloc2 otherwise
splits at the conflict point, re-splits the remainder at its own start,
peels one use at a time and falls back to per-use reloads: pulldown's
byte-scan loop reloaded its LUT pointer (and with the depth fix alone,
its length) from the stack every byte, because they are live across the
special-byte handler's calls. With both flags the loop is
`ldrb; ldrb; cbnz; add; cmp; b.lo` with everything in caller-saved
registers, LLVM's shape. Loops sharing a header (the scan loop and the
handler both jump back to it) have one depth; the shortest back edge
still separates them.

## `PLIRON_RA2_FREQSPLIT=1` (runtime, opt-in): split at the cheapest block boundary

`process_bundle`: after the depth hoist, the split point moves to the
cheapest block boundary between the bundle's start and the conflict.
A split's move runs at the frequency of the point it lands on: inside a
block, that block's `hot_bonus`; at a block entry, the forward edges
into it (a loop header's back edge joins the second piece to itself and
carries no move), each estimated at `min(pred, block)`. Ties keep the
later point, so straight-line code splits at the conflict as before and
a loop entry wins only when its preheader edge is colder than the
conflict's block. With the frequency weights this is LLVM's region split
in spirit. Measured (11-03): tuning set 0.999, rust-compression 1.010
(100 of its functions change, mostly `FindLongestMatch` variants, a
few spills traded for register moves); held-out 0.999 [0.995, 1.003]
of base with the harness's intervals. Opt-in: the
depth hoist already lands on loop entries, and the cases where a
colder boundary exists further back did not pay.

## `PLIRON_RA2_FREQ=0..5` (runtime; unset = 5 on x64-sized register files, 3 elsewhere, `=0` off): block-frequency spill weights

`Function::block_hotness(block) -> Option<f32>` (default `None`) lets the
frontend hand in each block's execution frequency relative to the entry
block. `CFGInfo::hot_bonus` holds the per-block hot bonus of the spill
weight: `1000 * 4^depth` as before, or under the flag derived from the
frequency. `spill_weight_from_hot` replaces the depth-based
`spill_weight_from_constraint` at the three call sites (use weights in
`liveranges.rs`, the two move costs in `process.rs`); the loop-depth
hoist of a split point still uses `approx_loop_depth`. Cranelift fills it
from `placement::frequencies` (`VCode::compute_block_freq`, patch 99).

Modes 1 and 2 scale the raw frequency (`1000 * freq`, `1000 * freq^0.4`)
floored at 1/64 and keep the additive def/constraint bonuses. That fails
where the hot code sits behind a cold edge: regex's `Fsm::next_state` is
a fast-path return and a cold slow path with the loops, every block is
below the entry, the floor flattened them all, and the constant bonuses
decided (bundle weights of 45..271 against millions before; the state
index went to the stack). Modes 3 and 4 normalize by the function's
hottest block, map `freq / max` (mode 4: its square root) onto
`[1, 1000 * 4^6]`, and multiply the bonuses in (`x1..x5`) instead of
adding them, so a cold region keeps its internal structure. Measured
(11-03): tuning set 0.996 (mode 3), 0.986 with `LOOPSPLIT`+`LOOPDEPTH`;
held-out 1.126 -> 1.123 either way (pulldown, compression, html-rewriter
-2%; regex, json, protobuf +1%). Opt-in.

Why modes 3/4 lose on regex (11-03, `RA2STAT` per function, base vs
mode 3): stores 6518 -> 7974, reloads 16953 -> 14601, but the two hot
DFA functions got more reloads (`cached_state` 4 -> 9, `next_state`
19 -> 29) while their loops stayed instruction-for-instruction the same.
Placement rates a loop body at ~32x its surroundings (back edge 124
against 4); regalloc2's depth scale says 4x. Those loops walk a DFA
state's short instruction list, so the straight-line code around them
runs about as often as the loop, and 32x made the allocator spill the
state pointer out of the fast path (twelve reloads in `next_state`
where base kept it in a callee-saved register). The trip-count guess
is the untrustworthy half of the static model; the cold marks and
unlikely hints are facts.

Mode 5 ("demote only") keeps the depth scale and the additive bonuses
and lets the frequency only lower a block: `by_depth * fr / max_at_depth`
(the hottest block at the same loop depth), floored at 1/64. A loop
never rises above 4x its surroundings; a cold arm inside a loop or a
cold function tail still drops below its peers. regex: reloads 16953 ->
14867 at stores 6518 -> 6785, `cached_state` identical to base,
`next_state` 19 -> 21 reloads, 225 functions changed (418 under mode
3). Tuning set (same run, K=6 layouts x 3 rounds): mode 5 0.9928
(regex 0.982, pulldown 0.992, blake3 0.993, json 0.996, blind 1.000)
against mode 3 0.9943 (pulldown 0.982, json 1.006). Held-out on AC
power with the harness's new bootstrap intervals and A/A floor (10
rounds x 3 layouts x 2 pads): mode 5 / base 0.995 [0.990, 0.999], mode 3
0.992 [0.987, 0.998], A/A 1.000 [0.992, 1.005]; no single program is
outside its own A/A interval. Head to head from the same samples, mode
3 / mode 5 is 0.997 [0.994, 1.002] (regex 0.988, html-rewriter 0.985,
blind-sig 1.011), and against the A/A side mode 3 is a significant win
(0.993 [0.989, 0.999]) while mode 5 is not (0.996 [0.990, 1.002]). The
per-function reload counts in regex's `next_state` did not predict the
runtime: regex runs 1.2% faster under mode 3. **Mode 3 is the default**
(`=0` restores the depth-only weights); mode 5 stays as the
"facts only" variant. Compile time: no visible cost (regex's benchmark
crate 3.2 s either way). Against mode 3 as the base (same harness, 10
rounds): mode 3 + `LOOPSPLIT`/`LOOPDEPTH` 0.998 [0.994, 1.003], mode 4
1.003 [0.997, 1.007], mode 5 1.004 [0.999, 1.009], A/A 0.996 [0.985,
1.000]; nothing beats mode 3 outside the floor, the split knobs stay
opt-in.

2026-12-11 x64 update: the default is now register-file-size dependent.
Ion counts the allocatable integer-class registers in its `MachineEnv`;
at most 16 (x64 SysV: 15 with rbp/r15 free) selects demote-only mode 5,
while larger files keep mode 3. This avoids repeating the aarch64-tuned
tradeoff on a register file with half as many GPRs. Explicit
`PLIRON_RA2_FREQ` values still override the default. Linux x86-64
spillbench (syn/toml/regex/miniz/sha2/tiny-skia/hashbrown, static
objdump census) against mode 3: `%rsp` references 118,882 -> 114,832
(-4,050, -3.4%), `.text` 2,752,979 -> 2,720,051 bytes (-32,928,
-1.2%), `compress_inner` 253 -> 244 `%rsp` references and frame
`sub $0x148` -> `sub $0x138`; PikeVM symbols 2,865 -> 1,980. The one
watched counterexample, toml_edit, moves 4,169 -> 4,222 (+53).
Interleaved wall/CPU-time medians on the shared x64 VPS were neutral
to slightly favorable: compress 0.971-0.986x, regex 0.985-0.990x,
toml 0.980-0.991x, syn 0.994-1.014x (the sign flipped between rounds on
the heavily loaded machine). The large static/code-size reduction is the
reason for the x64 default rather than a claimed runtime win.

## `PLIRON_RA2_NOPINMERGE` (runtime, default on, `=0` off): don't spread a fixed pin through merges

`Requirement::merge` promotes `Register + FixedReg(p)` to
`FixedReg(p)`, so a single fixed-use operand (a try_call-ret vreg, an
arg copy) pins whatever it merges with — and blockparam coalescing
merges whole chains. The merged bundle then requires `p` for its full
extent and splits+fills at every `p`-clobber it crosses
(`BrotliCreateHqZopfliBackwardReferences`: a try_call result pinned to
x0 dragged its 11-vreg param chain through every call in the walk
loop). `pin_spread_hurts` (`ion/merge.rs`) refuses the merge only when
the merged requirement is `FixedReg`/`FixedStack` *and* the
unconstrained side's ranges overlap a fixed reservation on that preg —
pinning would provably force a split where the edge move is cheaper.
Measured on that function: 2258 -> 2205 insns, `[sp]` accesses
527 -> 454, ~2.8 -> ~2.6 ms.

## `PLIRON_RA2_SLOTPAIR` (runtime, default on, `=0` off): pair-aware spillslot repacking

`allocate_spillslot` assigns word indices in allocation order, which has
no relation to emission order — two fills emitted consecutively almost
never land on adjacent slots, so AArch64 `ldp`/`stp` fusion of
spill/reload edits could not fire (LLVM emits ~100 pairs in
`BrotliCreateHqZopfliBackwardReferences`; we emitted none).
`slot_pair_layout` (`ion/spill.rs`, called at the end of `ion::run`)
collects weighted pairing edges between slot words — same-direction
`Edit::Move` pairs at the same emission gap, weighted by the block's
`hot_bonus`, requiring equal size and class — links each slot to its
two heaviest partners into chains (union-find, no cycles), then repacks
`[0, num_spillslots)`: chains first at the *highest* aligned bases
(the top of the spillslot area sits just below fp+clobber, inside
simm7 reach fp-relative even when deep from sp), leftovers bottom-up.
Every `Allocation::stack` in `output.edits`, `output.allocs`,
`output.debug_locations`, `ctx.spillslots`, and
`ctx.extra_spillslots_by_class` is rewritten consistently; the
permutation is a pure relabeling so semantics are unchanged. Bails
(leaving the original layout) on `multi_spillslot_named_by_last_slot`
or any stack allocation whose extent is unknown. Pairs with the
emit-side `PLIRON_EDITPAIR` peek in `vcode.rs` and the fp-relative
`pair_amode` fallback in aarch64 `emit.rs` (`PLIRON_PATCH.md` there).

## `PLIRON_RA2_POSTOPT=<bits>` (runtime, default 15 since 2026-11-17, `=0` off): spill-traffic cleanup after allocation

`src/ion/postopt.rs`, called from `ion::run` before the slot-pair
repack; knobs in `src/lib.rs` (`postopt_bits`, `postopt_stats`). Two
whole-function dataflows over the finished `Output` (edits + operand
allocations); operands, slots and registers are never changed, only
edits deleted or a load turned into a register copy:

- forward "register `r` mirrors slot `s`", intersection over all
  predecessors, optimistic around loops (8 sweeps, then one pessimistic
  sweep): bit 1 drops a reload into a register that already mirrors the
  slot, bit 2 turns a reload into a copy from another register that
  mirrors it, bit 4 drops a spill store whose slot is already clean;
- backward slot liveness: bit 8 drops stores to slots no path reads
  before the next write (can leave `debug_locations` naming a stale
  slot).

The stock eliminator (`redundant_moves.rs`) forgets its state at block
boundaries (`PLIRON_RA2_XBLOCK` extends it to single-predecessor
fallthrough only). After relax's post-allocation spill windows,
`redundant_saves` and `dead_spill_stores`. `PLIRON_RA2_POSTOPT_STATS=1`
prints one `ra2post:` line per changed function. Checked with
`PLIRON_RA_CHECK=1` on the eight held-out programs (identical output);
static effect at `=15`: stack stores -1..3%, instructions -0.1..0.3%.

## `PLIRON_RA2_SRCVREG` (runtime, default on since 2026-11-17, `=0` off): block-parameter moves carry the argument's vreg

`src/ion/moves.rs` (`block_param_src_vreg`, the block-param move
insertion), `src/lib.rs` (`srcvreg_on`): the `edit_vregs` entry of a
block-parameter move names the branch argument's vreg instead of the
parameter's. After the move both hold the same value; Cranelift only
uses the entry to decide rematerialization, and the argument is the one
that can be a constant. A constant passed to a spilled parameter was a
load of the constant's own spill slot plus a store (through the scratch
register, both legs keep the label); it becomes `mov #k` + store, and a
slot read only that way loses its stores (`PLIRON_REMAT_STORE`).
pulldown's `scalar_iterate_special_bytes` initialised a dozen spilled
loop states that way on every call. Static, release held-out binaries:
stack loads -4.3% (pulldown-cmark), -3.5% (regex), -3.6%
(rust-compression); stores -0.7..-1.3%. Checked with `PLIRON_RA_CHECK=1`.

## `PLIRON_RA2_REHOME` (runtime, default `2`; `0` off, `1` loop latches only): a value's register in a block that only joins

`src/ion/rehome.rs` (new), called from `Env::run` (`src/ion/mod.rs`)
after `allocate_spillslots` and before the move insertion;
`src/lib.rs` (`rehome_mode`).

A bundle that must split is cut at program points, and each piece is a
contiguous stretch of the lowered block order. A block that several
paths jump to comes after all of them in that order, so it falls into
the piece that covers the code just ahead of it, usually the one that
crosses a call and sits in a callee-saved register. When the block's
successor is back in the first piece (a loop latch jumping to its
header), the value is moved into the block's register on every path in
and moved back on the way out. pulldown-cmark's `scanners::unescape`
with one latch (`PLIRON_LOOPROT_MERGE=1`) ran `mov x19, x2; mov x22, x3;
cmp; b.hs; mov x2, x19; mov x3, x22; b` on every trip; the explain log
showed the header in `[6..51)` with `x2`, the latch at instruction 545
inside `[84..714)` with `x19`.

The pass takes each block with two or more predecessors together with
its jump-only successor blocks (the split critical edges) as a region.
For every value live through the region (its live-ins and its block
parameters) it prices the moves on the edges into and out of the region
with the block frequencies (`CFGInfo::hot_bonus`), once for the
allocation the value has there and once for each register it has on the
far side of one of those edges. If another register costs at most 15/16
of the current one and is free over the region's blocks (the per-register
allocation maps, which also hold clobbers and fixed uses), the value's
live range is cut at the region's block boundaries and the middle range
gets a bundle of its own with that register. The edge moves then come
from the normal insertion in `moves.rs`. Left alone: values whose live
ranges overlap (a spilled value with per-use register pieces), bundles
with a register limit, and values with a use in the region that is not a
plain `Reg`/`Any` use.

`tests/parity/latch.rs`: the latch above becomes `cmp; b.lo` (the moves
go to the arms that call). Exact executed instructions, off -> `2`
(2026-11-13): regex 51.58M -> 51.38M, rust-protobuf 65.69M -> 65.41M,
rust-html-rewriter -0.13M, rust-compression -0.06M, pulldown-cmark
-0.04M, rust-json and blind-sig unchanged, blake3-scalar +0.02M (eight
alignment `nop`s moved in front of a loop entered 3027 times; the moves
are the same). Mode `1` (regions with an edge to an earlier block only)
gives about half of it. Compile time: regex-syntax 80.62G -> 80.65G
retired instructions. Checked with `PLIRON_RA_CHECK=1` on the eight
held-out programs.

## Fuzzing support (`pliron-fuzz` feature, checker label check)

`Cargo.toml`, `src/lib.rs`: feature `pliron-fuzz` builds the `fuzzing`
module without `arbtest` (the upstream smoke tests stay behind
`fuzzing`); `tools/rafuzz` (driven by `harness/rafuzz.py`) uses it.
`src/fuzzing/func.rs`: `Options::pliron_hints` answers the hooks Cranelift
implements (`block_hotness`, `block_is_cold`, `is_remat`,
`no_param_merge`, `multi_spillslot_named_by_last_slot`) with arbitrary
values, so `PLIRON_RA2_FREQ`, `_COLDSPLIT`, the remat weight and the
unmerged-parameter path run under the fuzzer; `Options::alloc_regs` with
`machine_env_sized` allocates with fewer registers (more splitting and
spilling).

`src/checker.rs`: when `Output::edit_vregs` has one entry per edit, a
labelled move must move a value its label names (`EditVRegMismatch`).
Cranelift rematerializes a labelled reload from the label (patch 76
there), so a wrong label is a miscompile the dataflow check cannot see.
Labels naming a block parameter are skipped: a block-param move ahead of
a branch carries the successor's parameter, and Cranelift's reload PRE
moves such a reload two edges ahead of it; only instruction results are
rematerializable. `PLIRON_RA_CHECK_LABELS=0` turns the check off. It runs
wherever the checker runs (`PLIRON_RA_CHECK=1`, `PLIRON_RELOADPRE_CHECK=1`,
the fuzzer).
## `PLIRON_RA2_REGION=1|2` (runtime, default 1 since 2026-11-18): min-cut region splitting

`src/ion/regionsplit.rs` (new), the hook in `process_bundle`
(`src/ion/process.rs`, ahead of the conflict-point split),
`LiveBundle::region_blocks` and `SpillSet::region_count`
(`src/ion/data_structures.rs`), knobs in `src/lib.rs` (`region_on`,
`region_mode`, `region_k`, `region_use_cap`, `region_max_blocks`,
`region_ratio`, `region_max`); the generic range-cutting primitive is
`split_range_at`.

LLVM's `RAGreedy::tryRegionSplit` with `SpillPlacement`, solved exactly.
When a bundle must split, every block it is live in is a node labelled R
(in one physical register) or S (on the stack). For a candidate register,
blocks where the register is not free over the bundle's part of the block
must be S. An S block costs `hot_bonus x min(register uses, CAP)` (CAP =
`PLIRON_RA2_REGION_CAP`, default 2 since 2026-11-18 (was 1): a block-local
piece reloads once per
stretch); an edge the bundle is live across costs `min(hot(pred),
hot(succ))` when its ends differ. The cheapest labelling is a minimum s-t
cut (symmetric pairwise costs: submodular), found by Dinic's max-flow with
a budget linear in the graph. The `K` registers with the largest possible
gain (sum of S costs of their free blocks; `PLIRON_RA2_REGION_K`, default
8) are cut; the cheapest wins if it costs less than `RATIO` (1.0) x all
blocks S. The ranges are cut at block boundaries only: the R blocks become
one bundle with holes, assigned the register at once; mode 1 gives each S
block with register uses a block-local piece from its first to its last
use (requeued: it may still take a register or split locally), mode 2
requeues an S component of several blocks (S blocks joined by live edges)
whole; the rest goes to the spill bundle. Moves come from the ordinary
edge/range insertion in `moves.rs`, so the checker sees ordinary splits.

The register part keeps its parent's block count and is region-split
again (after an eviction) only while it has fewer blocks (LLVM's
`RS_Split2` guard); at most `PLIRON_RA2_REGION_MAX` (4) region splits per
spillset; bundles in more than `PLIRON_RA2_REGION_MAXB` (2048) blocks are
left to the ordinary split. Explain lines: `region ...` (each cut) and
`region split -> preg` (`PLIRON_RA_EXPLAIN`; `clif-check vcode` honours it
too). Unit tests for the max-flow in the module; stanza `regionsplit`
(stock output, modes 0/1/2 under `PLIRON_RA_CHECK=1`).

Exact executed instructions (2026-11-17, aarch64-linux-musl, callgrind),
default -> `PLIRON_RA2_REGION=1` with the first parameters (CAP 2, K 4;
built with `PLIRON_RA_CHECK=1`):
rust-compression 44,095,655 -> 42,728,743 (-3.10%: Zopfli -772k,
`BrotliEstimateBitCostsForLiterals` -298k, `compress_inner` -125k),
rust-html-rewriter 101,452,418 -> 100,774,931 (-0.67%), pulldown-cmark
51,914,147 -> 51,544,931 (-0.71%), regex 50,528,248 -> 50,067,237
(-0.91%), rust-protobuf 65,262,081 -> 64,938,104 (-0.50%), rust-json
51,478,425 -> 51,372,540 (-0.21%), blake3-scalar 49,040,376 -> 49,046,430
(+6k), blind-sig 34,687,507 -> 34,724,239 (+37k; this program is not
deterministic: two default builds differ by 10k). Mode 2: compression
+112k against mode 1, the others within +-20k (blake3 -9k, below the
default). With `PLIRON_XCGU_SIZE=100 PLIRON_XCGU_LASTCALL=20` (the copy
limit that inlines `HistogramSelfAddHistogram`): compression 44,196,946
-> 42,740,891; `BrotliHistogramCombine<HistogramLiteral>` 1,914,946 ->
1,777,062, so the copy change costs +12k with the region split instead of
+101k. Compile time: html-rewriter corpus `clif-check codegen` 17.4-17.9 s
user either way.

Parameters (exact counts against CAP 2 / K 4, four programs): CAP 1
pulldown -95k, others within +-16k; CAP 3 identical; K 8 pulldown -43k;
CAP 1 + K 8 + `SPILLHOIST`: pulldown -170k, protobuf -26k, regex +21k,
compression -18k, html -6k (now the defaults). `RATIO` 0.8 (skip cuts that
save under 20% of all-stack) gives blake3 back its 6k but costs
compression +452k: stays 1.0.

**Default on since 2026-11-18** (`PLIRON_RA2_REGION` default `1`,
`PLIRON_RA2_SPILLHOIST` on unless `=0`; CAP 1, K 8). Exact counts of the
flip (previous default -> both):

| program | previous | region + hoist | change |
|---|---|---|---|
| rust-compression | 44,095,655 | 42,710,634 | -3.14% |
| rust-html-rewriter | 101,452,418 | 100,768,438 | -0.67% |
| pulldown-cmark | 51,914,147 | 51,375,285 | -1.04% |
| regex | 50,528,248 | 50,088,239 | -0.87% |
| rust-json | 51,478,425 | 51,373,365 | -0.20% |
| rust-protobuf | 65,262,081 | 64,912,380 | -0.54% |
| blind-sig | 34,687,507 | 34,691,980 | +0.01% (noise: +-35k between identical builds, random keys) |
| blake3-scalar | 49,040,376 | 49,046,430 | +0.012% |

blake3's +6,054 is `compress_chunks_parallel`, two reloads at the outer
loop's exit edge per call (3,032 calls): two values the cut puts on the
stack inside the loop and back in a register after it, where the previous
default kept one in `x23` throughout. `PLIRON_RA2_REGION_TIE=1` (opt-in;
`region_tie` in `src/lib.rs`, the sort in `regionsplit.rs`) breaks
ties of equal gain toward the register free in more blocks, so a
callee-saved register free across the loop would be cut instead of the
caller-saved ones probed first. Stays opt-in (not remeasured on blake3).
Checker: `clif-check codegen` with
`PLIRON_RA_CHECK=1` over smoke (0 failures after the spillhoist fix
below), std every 4th (same pre-existing compile error as without),
modes 1 and 2.

**2026-11-18 spillhoist fixes (two).** (1) With `PLIRON_RA2_SRCVREG`
(default on), block-parameter edge moves are labelled with the branch
argument. Spillhoist treated those `reg → param-home` stores as spill
stores of the argument and deleted them, so smoke's `neonpair` `main`
failed the checker (`IncorrectValuesInAllocation` at Inst 128: `p1i`
held `v569` instead of `v332`). Fix: mark block-parameter edits
(`InsertedMove::blockparam` / `Edits::blockparam`) and skip them in
spillhoist. Stanza `neonpair` builds with `PLIRON_RA_CHECK=1`. (2) A
definition allocated to a "stack preg" (the fuzzer's memory placeholder)
must not become the `from` of a hoisted store: that is a stack-to-stack
move. Spillhoist now uses the same `is_reg` test as `moves.rs` (preg and
not `pregs[i].is_stack`). `rafuzz` seeds 1000000..1000500: 19
`StackToStackMove` failures under hoist alone -> 0.

## `PLIRON_RA2_SPILLHOIST` (runtime, default on since 2026-11-18): one spill store at the definition

`src/ion/spillhoist.rs` (new), called from `ion::run` before `postopt`;
`src/lib.rs` (`spillhoist_on`). regalloc2 stores a value to its slot at
every register-to-stack boundary: every split point, every edge from a
register region into a stack region (the region split stores on each
entry into a call-heavy loop, inside an outer loop on every trip). The
values are SSA, so per vreg the stores to its slot (register-to-stack
edits whose `edit_vregs` entry names it, excluding block-parameter edge
transfers) are summed by block frequency and, when 1.5 x the defining
block's frequency is below that (the margin: split-point stores often
pair into `stp`, a lone store at the definition does not), replaced by
one store at `After(def)`, ahead of the other edits there. Sound because
the definition dominates every point the vreg is live at, a slot is
shared only between spillsets with disjoint extents (an extent covers
every path the vreg is live along) and the vregs of one spillset never
overlap. Block parameters and definitions on a block's last instruction
are left alone. Static, region split on: html-rewriter corpus weighted
stack accesses -1.6%, compression -0.9%; in
`BrotliCreateHqZopfliBackwardReferences` 5 stores replace 39. Exact counts
alone (allocator without region + hoist): compression -29k, pulldown
-12k, the others within +-3k (blind-sig noise). With the region split:
compression -15k, pulldown -24k. `PLIRON_RA_CHECK=1` clean (same runs as
above, after the SRCVREG fix).

## `PLIRON_RA2_MOVESTATS=1` (reporting only): the allocator's moves by cause

`src/lib.rs` (`movestats_on`, `MV_NAMES`, `MOVESTATS`,
`movestats_snapshot`, `movestats_take_local`), `src/ion/moves.rs`
(`InsertedMove::kind` set at every insertion site, `tally_move` after
redundant-move elimination), `src/ion/merge.rs` (why each blockparam merge
failed, `Ctx::bp_merge_kind`). Every emitted move is counted by kind:
split moves inside a block (plain, or at a fixed-register use / def),
same-vreg moves across a block edge, blockparam moves (merged before
splitting; merge refused for overlapping ranges, with `bp-ovl-br` when
the input is defined in a branching block; refused for requirements or
the pin rule; other), multi-fixed fixups, reused inputs; reg-reg and with
a stack side apart, plain and weighted by block frequency relative to the
entry (capped at 512). `clif-check codegen` prints the totals and puts
the weighted vector in each function's `mv`. Under `PLIRON_RA_EXPLAIN`
merge attempts print `bpmerge` / `merge overlap` lines.

The `bp-overlap` failures are further sub-classified
(`src/ion/merge.rs`, after the failed `merge_bundles` call): a
two-pointer scan over the two bundles' ranges tells whether the input
conflicts only with the param's own ranges or with third-party vregs
already merged into the to-bundle, and where the input is defined —
`bp-ovl-3rd` (third-party only; `bp-ovl-mix` both), `bp-ovl-eb`
(defined in a multi-successor predecessor of an edge stub),
`bp-ovl-in` (defined in the edge block itself), `bp-ovl-br` /
`bp-ovl-ss` (defined in the branching / single predecessor of a stub),
plain `bp-overlap` (defined upstream of those). std corpus
(2026-11-23, weighted reg-reg): `bp-ovl-3rd` 44.9k, `bp-overlap`
17.2k, `bp-ovl-mix` 15.6k, `bp-ovl-eb` 13.0k — the third-party
conflicts are merge-order artifacts a later merge cannot see, not
fixable by `MERGEDEPTH` order (measured: 4/5 flat, 6 trades reg-reg
for stack movs net worse).

html corpus (2026-11-17), reg-reg count / weighted: split 12.6k / 14k,
split-fixed 16.3k / 25k, xblock 17.5k / 20.5k, bp-merged 7.4k / 15.6k,
bp-overlap 4.2k / 49.6k (42.5k of it one function,
`encoding_rs::mem::check_str_for_latin1_and_bidi`), bp-ovl-br 4.4k / 7.1k,
bp-req 0.7k / 2.2k.

## `PLIRON_RA2_MERGEDEPTH=4|5|6`: merge order by frequency / range length

`src/ion/merge.rs`: 4 orders blockparam edges by `hot_bonus` (powers of
two, hottest first) then shortest input range, 5 by `hot_bonus` only, 6
by shortest input range only. Static html corpus loop-weighted
instructions: base 6.970M, `=2` 6.882M, `=4` 6.910M, `=6` 6.887M. Exact
counts are mixed (pulldown-cmark +2.30% / -0.17% / +1.37% for 2/4/6,
regex +1.87% for 4, rust-compression -0.22% / +0.11% / -0.58%): the
greedy merge order is not a lever, none is a flip candidate.

## `PLIRON_RA2_COPYHINT=1|2` (opt-in): copy hints

`src/ion/hints.rs` (new; `copy_hint`, `build_copy_hint_index`),
`src/ion/process.rs` (`process_bundle` takes the hint), `src/lib.rs`
(`copyhint_mode`). A bundle about to be allocated weighs the registers of
its move neighbours already allocated (abutting ranges of its vregs,
blockparam edges in both directions) by block frequency and tries the
heaviest first, as LLVM's greedy allocator orders candidates by copy
hints. `1`: only for a bundle without a spillset hint; `2`: in place of
it. Static html corpus, `=2`: loop-weighted moves 716k -> 675k,
instructions 6.970M -> 6.919M; `=1` almost nothing.
  2026-11-19: exact interference, reserve-and-retry temps, ion delegation over
  `PLIRON_RA_MCTS_FALLBACK`, `PLIRON_RA_TIME`: `docs/history/2026-11-19-ra-mcts-whole-function.md`.

## `PLIRON_RA2_POTTS` (2026-11-19; default `1` since 2026-11-20, `0` off): relabel registers block by block to remove edge moves

`src/ion/potts.rs`, called from `Env::run` after `rehome_joins`. Per value,
an α-expansion over the blocks it lives through (Potts energy: edge
frequency where the two ends of an edge disagree), each step a minimum
cut (`regionsplit::Flow`, now `pub(crate)` with `to_cap`); a relabelled
block's piece gets its own bundle, as in `rehome.rs` (whose
`rehome_lr_at` / `rehome_split` are now `pub(super)`). `=1` takes only
Pareto steps (no edge of the value gains a move); `=2` trusts the block
frequencies. `PLIRON_RA2_POTTS_MAXLIVE` (live-in budget per function),
`PLIRON_RA2_POTTS_LIMIT=N` (first N relabelled values, for bisecting).
Unit test `expansion_matches_brute_force`.

`PLIRON_RA2_POTTS_COPY=1` (2026-11-20): `potts_copies` makes register
copies identities. New `Function::pliron_move(inst) -> Option<(src, dst)>`
(default `None`; Cranelift answers it from `MachInst::is_move`, the fuzz
`Func` for every one-use one-def plain instruction under `Hints::copies`).
For a copy whose two sides differ, one side that is a single plain live
range defined by an instruction (no block parameter, no branch argument)
takes the other side's register when free over the range; kept only when
no copy of that range stops being an identity. `pliron_potts_counts()`
reports how many values / copy ranges were relabelled (rafuzz prints it).
`PLIRON_RA_EXPLAIN` prints why a copy is left (`potts copy vN: refuse rK`,
the numbered checks of `potts_copy_try`; `skipped (overlap|no range)`).

## `PLIRON_RA2_MAXSPLITS=<n>` (default 4 since 2026-11-20, upstream 2)

`src/lib.rs` (`max_splits`), `src/ion/process.rs`: upstream's
`MAX_SPLITS_PER_SPILLSET` (2) as a knob. Past it, a bundle that still
conflicts goes to minimal bundles (a reload at every use). aho-corasick's
`leftmost_find_at_no_state` takes its end bound in `x3`; two loop splits
used the budget, the third (a call at the entry clobbers `x3`) fell back to
minimal bundles, and whether the hot latch reloaded the bound depended on
which register a temporary took. At 4 the loop keeps the bound and the
automaton pointer in registers (loop-weighted stack accesses 181 -> 133).
rafuzz: 400k seeds at 4 and 8, no failure.

## `PLIRON_RA2_RELOADCOPY` (default on since 2026-11-23, `=0` off)

`src/ion/postopt.rs` (`reload_into_copy`), `src/lib.rs`
(`reloadcopy_on`): after the other post-allocation cleanups, an edit that
fills `r` just before a register copy `mov d, r` (`Function::pliron_move`)
fills `d` instead, and the copy reads `d`, when nothing reads `r` before it
is written again in the block, no later edit at that point touches `r` or
`d`, neither copy operand is pinned and neither register is a fixed stack
slot (`PRegData::is_stack`; the first version broke two rafuzz seeds,
82467 and 93016, on such a slot). Cranelift drops the resulting `mov d, d`.
A spilled call argument was reloaded into a scratch register and copied
into the argument register (`ldr x11, [sp, #k]; mov x1, x11`):
rust-compression 776 such pairs -> 156 (LLVM 142); std corpus -801
instructions, -2.2% frequency-weighted copies; checker clean.

## `PLIRON_RA2_EVICT` (2026-11-25, default on, `=0` off): evict merge-order squatters from a blockparam bundle

`src/ion/merge.rs` (`bp_merge_evict`), `src/ion/requirement.rs`
(`compute_requirement_skip`), `src/ion/data_structures.rs`
(`LiveBundle::set_cached_flags`), `src/lib.rs` (`evict_on`,
`evict_ratio`, `evict_cap`, `EVICTSTATS`). A blockparam merge can be
refused only because the input's ranges overlap *other* vregs that
earlier merges pulled into the param's bundle (the `bp-ovl-3rd`
census kind — the dominant refusal, ~45k weighted on the std corpus).
Since those vregs are mutually non-overlapping, they can go back out
together: move every conflicting vreg's ranges into one fresh bundle
with a fresh spillset, then retry the merge. This undoes a merge-order
artifact instead of reordering attempts (MERGEDEPTH measured dead).

An eviction is refused when the conflicts include the param itself, a
blockparam (param-in merges would cascade), or a reuse-tied vreg, and
when the incoming edge is not `PLIRON_RA2_EVICT_RATIO` (default 2)
times hotter than the arg edges whose moves the eviction restores
(`arg_cost[v]` sums each conflicting vreg's `blockparam_outs` edge
frequencies; it over-counts by including edges whose merges failed, so
the test is conservative). `PLIRON_RA2_EVICT_CAP` (default 4) bounds
the conflict set. The merged `Requirement` is pre-checked with the
conflicts skipped so a requirement refusal doesn't strand evictions;
both bundles' cached fixed/def/stack flags and spillset extents are
recomputed (merge_bundles skips its overlap scan on flagged bundles).
`EVICTSTATS` = [merges recovered, vregs evicted, retries still failed],
printed by clif-check under the knob; the `ra2x: bp-evict:` explain
line names them.

`PLIRON_RA2_EVICT_SPAN` (default 4, `=0` off) vetoes one eviction case
the edge-cost test cannot see: a squatter whose to-bundle ranges cover
a block more than EVICT_SPAN times hotter than the merge edge is never
evicted. The ratio test compares the edge's weight against the moves
eviction restores, but an evicted vreg must also hold a register alone
through every block its ranges cover — when one of those blocks is a
hot loop and the fresh singleton bundle goes minimal, the spill and
per-use reloads land inside it. `bp_merge_evict` computes each
candidate's hottest covered block weight (`hot_bonus` max over
`insn_block` of its to-bundle ranges — those are the ranges the
eviction moves) and refuses when it exceeds `EVICT_SPAN * incoming`;
refusals count as `hotspan` in `EVICTWHY`.
`PLIRON_RA2_EVICTDBG=1` (reporting only) prints each candidate's
arg-edge cost, the edge weight, and its span/use heat maxima. The
ratio was tuned on the held-out set: 4 beats both 2 and 8 on
rust-compression and pulldown-cmark.

Measured (EVICT on with SPAN=4 vs SPAN=0, exact instructions):
rust-compression recovers the whole eviction regression — 41,092,802
vs `PLIRON_RA2_EVICT=0`'s 41,093,028 on callgrind (the hot-loop
evictions in `BrotliCreateHqZopfliBackwardReferences` all refused) —
and beats or matches SPAN=0 on pulldown-cmark, blind-sig,
rust-html-rewriter and rust-protobuf, so the veto is a net win, not a
trade. Std
corpus: 365 evictions vs 402 without it (-9%), weighted codegen score
a hair better. The `evictspan` test.sh stanza pins core's
`Big64x20::mul_pow2` (five evictions under `SPAN=0`, none under the
default) via clif-check's evict table.

Held-out exact-instruction deltas of EVICT itself (non-nop):
pulldown-cmark -0.21%, rust-protobuf -0.10%, blind-sig -0.07%,
rust-html-rewriter -0.05%, blake3/regex flat, rust-json +0.003%
(noise); rust-compression was +0.10% until EVICT_SPAN (above).
rafuzz: 35k seeds mixed combos, clean.

## `PLIRON_RA2_MINCLUS` (2026-11-26, opt-in `=1`, `PLIRON_RA2_MINCLUS_SPAN` default 192): cluster nearby uses into one minimal-bundle reload range

`src/ion/process.rs` (`split_into_minimal_bundles`, `minclus_flush`,
`push_minimal_bundle`), `src/ion/data_structures.rs`
(`LiveBundle::minclus`, `Stats::splits_minclus`, shown as `minclus=`
in `ra2stats:`), `src/lib.rs` (`minclus_mode`, `minclus_span`).

Motivation: on blake3's `compress_in_place` we spill *less* than LLVM
but reload ~1.43x more — the minimal-bundle fallback cuts one tiny
bundle per use (a reload per use) where LLVM keeps a value in a
register across several nearby uses of the same vreg. With the knob
on, consecutive plain `Reg`-constrained uses of one vreg in one block
within `MINCLUS_SPAN` instructions of the cluster's first use form ONE
bundle spanning first use to last use; a single reload serves the
cluster when a register stays free across it (LLVM's wider
spill-reload ranges). Defs, `Any`-constrained and non-`Reg` uses break
the cluster and keep the per-use minimal bundle. A cluster bundle gets
its ordinary computed spill weight and stays non-minimal; if no
register is free over its span it splits at the first conflict and the
piece lands back in `split_into_minimal_bundles`, where its `minclus`
flag makes the uses plain minimal bundles — the same result as if
clustering had never run, so the retry terminates.

Why opt-in and why it cannot help `compress_in_place`: every candidate
cluster span there is already squatted by long state bundles whose
weight a cluster can never evict, so all 8 clusters split straight back
to per-use minimal (the produced binary is identical). A variant that
gave cluster bundles the minimal-bundle always-evict grade evicted the
squatters — and measured strictly worse on the function (88 ldr/23 str
vs 72/16 baseline): the evicted bundles' reloads just land elsewhere.
Register pressure there is real (~19 long live state vregs vs ~29
allocatable regs), so the gap is not reachable by this mechanism.

Measured: blake3-scalar exact instructions unchanged (all clusters
failed as designed); pulldown-cmark 46,398,014 -> 46,378,507 (-19.5k,
-0.04%); rust-html-rewriter 92,924,616 -> 92,918,460 (-6.2k, -0.007%);
std corpus (4,979 fns) -745 weighted stack accesses, -448 weighted
instructions, one addr2line regression (+306 weighted movs — a cluster
register picked up copies).

Fix (2026-11-27, rafuzz seeds 23300 and 11344, `assertion failed:
res.is_none()` in `try_to_allocate_bundle_to_reg`): the spill coverage
a minimal split adds to the spill bundle covers the whole split range
— including the span of every cluster just created, since the cluster
bundle is a live range of the same vreg inside it. Unlike a per-use
minimal bundle, a cluster bundle is *non-minimal* and re-enters the
splitting machinery when no register is free; its pieces then migrate
into the same spill bundle a second time (the re-split's own
whole-range coverage, a trimmed end) and overlapped the coverage
already there — two overlapping ranges in one bundle, which the
allocation btree forbids. The coverage is now cut around the cluster
spans (one spill range per piece instead of one for the whole range):
the span is owned by the cluster bundle alone, and every piece of it
that later lands in the spill bundle fills only its own part of the
hole, so the pieces stay disjoint. The invariant this restores is
upstream's: ranges migrate into a spill bundle only as freshly carved,
disjoint pieces. One move is new when a cluster keeps its register:
the slot no longer carries the value across the span, so the boundary
at the cluster's end inserts a store back into it (the reload at its
first use is unchanged) — needed because spill-slot sharing
(`PLIRON_RA2_SLOTLIVE`) may give the slot to another value across the
hole. Because `any`-constrained uses migrate into the coverage's use
list (and a use must attach to the one piece covering it), an entry
that has one is no longer clustered at all; such uses break clusters
anyway, so this only widens the break distance.

## x64 bottom-up hot spill-slot layout + `PLIRON_RA2_SLOTLIVE` default (2026-12-11)

`src/lib.rs` (`Function::spillslots_prefer_low`, `slotlive_on`),
`src/ion/spill.rs` (`bottom_up_hot_layout`, `slot_hot_layout`),
`src/ion/spillhoist.rs`: the slot-pairing repack now has a target-dependent
low-end form. Cranelift answers the hook from the x64 `spills_first` frame
policy; when it is set, every spill slot is weighted by the sum of
`CFGInfo::hot_bonus` over the spill/reload edits and real instruction
operands that reference it, then all slots are packed bottom-up from word 0
(hottest first, power-of-two size/alignment preserved). This replaces the
AArch64-oriented high-end chain placement only on targets that opt in;
AArch64 keeps `first_fit_top` for `ldp`/`stp`. The permutation is validated
against every stack reference (including multi-word and extra spill slots)
before it is applied and is rewritten consistently in edits, operand
allocations, debug locations and the internal spill-slot table.

`PLIRON_RA2_SLOTLIVE` is now default-on (`=0` restores extent-only slot
sharing). Its spillhoist interaction is guarded explicitly: when live-range
sharing is active, a hoist candidate is rejected unless the exact occupant
intervals of its slot contain no other spillset overlapping
`After(def)..end-of-vreg` (multi-spillset or fragmented candidates are
conservatively rejected, and the per-candidate interval scan is capped).
This is stronger than the old disjoint-extent reasoning, which no longer
proves that a hoisted store cannot clobber another value sharing the slot.
`PLIRON_RA_CHECK=1 harness/rafuzz.py quick --jobs 2` with
`PLIRON_RA2_SLOTLIVE=1`: pass (1500 seeds x 4 combinations plus regression
seeds; the fresh worktree had no saved CLIF corpus).

Measured on the x64 miniz_oxide+regex-automata spill bench (one CGU,
release; baseline -> low-hot layout -> low-hot+SLOTLIVE): miniz `.text`
95,546 -> 93,225 -> 93,289 B, rsp memory operands 4,801 -> 4,801 -> 4,812,
disp32 operands 3,445 -> 2,724 -> 2,706; regex-automata `.text` 942,841 ->
920,076 -> 915,721 B, rsp memory operands 45,195 -> 45,195 -> 45,354,
disp32 operands 28,519 -> 21,333 -> 19,710. `compress_inner` distinct rsp
homes 42 -> 42 -> 39 and disp32 169 -> 96 -> 94; PikeVM `search_imp`
distinct homes 91 -> 91 -> 58 and disp32 2,051 -> 1,103 -> 1,065;
BoundedBacktracker `search_imp` 41 -> 41 -> 35 and 679 -> 290 -> 249.
Combined `.text` saving is 29,377 B (about 3 B per disp32 memory operand
converted to disp8); the deterministic runtime checksum matches.

The frame-order threshold was measured as well: keeping the old
`stackslots_size > 128` side condition (rather than spills-first for every
nonzero explicit-slot frame) leaves the hot PikeVM/BoundedBacktracker
placements unchanged but still costs +1,369 disp32 operands and +4,503 B
`.text` across the pair, with no runtime benefit, so the `> 0` form is
intentional. Runtime is placement-bound on the compress+PikeVM checksum
binary. In interleaved CPU-time runs the phase-0 medians move 0.1439 ->
0.1520 s (baseline -> final), but `PLIRON_PLACE_PHASE` copies of the
baseline themselves span 0.1439..0.1599 s and of the final 0.1457..0.1619
s; same-phase deltas are +5.6/+1.3/+1.0/-8.0% at phases 0/36/24/12.
Checksums are identical. One fresh-build wall-clock sample on the loaded
big-vps builds the package in 22.5 s baseline, 23.2 s low-hot and 24.2 s
low-hot+SLOTLIVE (LLVM 17.6 s). The x64 knob ablations did not win
cleanly: `SPILLHOIST=0`, `XBLOCK=1`, `REGION_TIE=1`, `MAXSPLITS=8` and
`REGION_K=4` all increased total disp32 or produced only sub-0.1% mixed
text movement, so their defaults are unchanged.

## `PLIRON_RA2_HOLEVICT` (2026-12-14, default on, `=0` off): a small loop takes a register from values that only pass through it

`ion/holevict.rs`, called from `process_bundle` when a `Register` bundle
is about to be split, ahead of `try_region_split`. Eviction compares use
densities, so a value used all over a big function outweighs the handful
of values of a small inner loop it is merely live across. The loop's
values then lose every register, are split down to per-use reloads, and
the loop carries its state through the stack. The region splitter does
not help: it places the losing bundle and no register is free in any
block of the loop. miniz_oxide's match-length loop in `compress_inner`
(`for _ in 0..self.loop_len` comparing 8 bytes a trip) kept its cursor,
counter, both loaded words, the offset and the limit on `[rsp]` with one
scratch register: 81.5M cycles in that region against LLVM's 52.5M.

When the bundle lies inside the innermost cycle around one of its uses
and that cycle is at most `PLIRON_RA2_HOLEVICT_MAX` (32) instructions,
each register is probed once more. A register qualifies when everything
in the way is a bundle that starts before the cycle, has no use in it, is
not minimal, fixed, limited or stack-constrained, and whose spillset has
split budget left and fewer than `PLIRON_RA2_HOLEVICT_PER` (2) holes. The
loop bundle's use weight must be at least `PLIRON_RA2_HOLEVICT_RATIO` (2)
times the cost of the moves on the cycle's entry and exit edges, per
bundle cut; the register with the fewest bundles in the way wins. Each
such bundle is taken off the register and split at the cycle's entry
(`split_and_requeue_bundle` with trimming, so the stretch up to its next
use past the cycle goes to the spill bundle), and the loop bundle takes
the register. The cut is counted in the new `SpillSet::hole_count`, not
in `splits`: a through value must not fall back to per-use minimal
bundles for having made room. A cut bundle's pieces do not overlap the
cycle, so they cannot take the register back.

`PLIRON_RA_EXPLAIN` prints `holevict` and `cut` lines.

Measured on the 8-workload appbench (x86-64). Linux, `perf stat`, user
mode, against LLVM: `flate2_deflate` instructions 1.0360x -> 1.0258x;
cycles 1.0647x -> 1.0506x (min of 6), 1.0814x -> 1.0653x (min of 15),
1.0761x -> 1.0614x (min of 8). Two functions change in the whole binary:
`compress_inner` (five `holevict` events; the loop keeps one `cmpl
0x88(%rsp), %edi`, with four stores ahead of it and four reloads behind;
-12 static instructions) and aho-corasick's `fill_failure_transitions`
(+14, build-time code), so every other workload's instruction count is
unchanged. Windows, wall time, median of 9 on a machine busy with another
gate: `flate2_deflate` 1.076x -> 1.067x of LLVM; per-crate instruction
totals are equal except `aho_corasick` (+18).

Parameters tried on Linux (functions changed; flate2 instructions against
LLVM): `MAX=64` 6, `MAX=128` 9, `RATIO=1` 5, `MAX=128 RATIO=1 PER=4` 17;
none better than the defaults (1.0258x; the ratio-1 ones 1.0268x).

Checked: rafuzz seeds 2000000..2060000 with no failure for each of
`HOLEVICT=1`; `RATIO=0.01 MAX=100000 PER=8`; `RATIO=0.25` with
`PLIRON_RA2_LOOPSPLIT=0`; `RATIO=0.01 MAX=100000` with
`PLIRON_RA2_REGION=0 PLIRON_RA2_MAXSPLITS=2`. The appbench builds clean
under `PLIRON_RA_CHECK=1 PLIRON_RELOADPRE_CHECK=1`, at the defaults and at
`RATIO=0.01 MAX=100000 PER=8`. Regression:
`hole_eviction_keeps_compare_loop_state_in_registers` in
`pliron-clif-opt/tests/carbon_x64_parity.rs` (six stack accesses in the
loop header with `=0`, none with the default). `harness/rafuzz.py` has
the four knobs.

## `PLIRON_RA2_FIXDETACH` (2026-12-14, default `4` since 2026-12-19, `=0` off): cut the uses pinned to one register out of a bundle that cannot have it

`ion/fixdetach.rs`. One fixed-register use makes the requirement of the
whole bundle that register, and a bundle holds every value merged over
block parameters. miniz_oxide's `decompress_fast` keeps its bit count in
one such bundle (720 instructions, 31 uses, three of them the count of a
`shl %cl`). After a heavier bundle takes `rcx` in the innermost loop only
`rcx` is probed, the region split does not take fixed bundles, and the
point split hoists its cut to the first deeper loop between the bundle's
start and the conflict: the splits go at instructions 20, 45, 65, 80 and
98 for a conflict at 181, each peeling one loop level off the front, and
the rest (23 uses) becomes per-use reloads: `cmpl $0x1e, (%rsp)` and `sub
%ecx, (%rsp)`-style traffic on the loop-carried bit count.

With the knob such a bundle is cut just before its first fixed use when a
use precedes it, or just after it when the fixed use comes first; the
piece ahead of a fixed use takes any register, and the fixed use ends up
in a one-instruction bundle (a register move). Modes: `=1` whenever a
fixed bundle is about to be split, `=2` only when the first fixed operand
is a use (not an argument at entry or a call's result), `=3` only when the
split budget is used up, in place of the fall back to per-use bundles.
`PLIRON_RA2_FIXDETACH_MAX` (8) bounds the cuts per spillset; they are not
charged to the split budget. `decompress_fast` replayed with `=1`: stack
references 182 -> 145, no per-use fallback left.

Linux appbench against LLVM, over the default (perf stat, user mode):

| | `=1` | `=2` | `=3` |
|---|---|---|---|
| functions that change | 2404 | 677 | 376 |
| instructions syn_parse 1.0703x | 1.0698x | 1.0706x | 1.0704x |
| serde_json 0.9953x | 0.9906x | 0.9970x | 0.9978x |
| toml_roundtrip 1.1153x | 1.1090x | 1.1141x | 1.1148x |
| regex_search 1.0377x | 1.0363x | 1.0382x | 1.0377x |
| flate2_deflate 1.0258x | 1.0327x | 1.0265x | 1.0270x |
| tiny_skia_2d 0.8992x | 0.8964x | 0.8993x | 0.8992x |

Cycles, three runs of 15 (min), default -> `=3`: flate2_deflate 1.0728x
-> 1.0497x, 1.0715x -> 1.0485x, 1.0717x -> 1.0579x, but serde_json
0.9932x -> 0.9987x, 0.9905x -> 1.0000x, 0.9895x -> 0.9948x and
regex_search 1.0041x -> 1.0093x, 1.0042x -> 1.0103x, 1.0044x -> 1.0121x
(its instruction count does not move). `=1` (two runs): serde_json 0.9932x
-> 0.9764x, 0.9905x -> 0.9753x, regex_search 1.0041x -> 0.9951x, 1.0042x
-> 0.9953x, flate2_deflate 1.0728x -> 1.0691x, 1.0715x -> 1.0723x, but
syn_parse 1.0549x -> 1.0636x and sha256 0.9727x -> 0.9915x in the one
run that timed all eight, and `compress_inner` executes about 1.7% more
instructions (argument bundles are cut at entry; the cause was not
found). A variant of `=3` that trims the pieces to their uses lost
flate2's gain (1.0717x -> 1.0736x) and was dropped. Each mode trades one
workload for another, so none is a default.

Checked: rafuzz seeds 3000000..3040000 with no failure for `=1`, `=2`,
`=3`, `=1` with `PLIRON_RA2_FIXDETACH_MAX=100`, `=3` with
`PLIRON_RA2_MAXSPLITS=1`, and `=1` with `PLIRON_RA2_REGION=0
PLIRON_RA2_HOLEVICT=0`; `decompress_fast` replays clean under
`PLIRON_RA_CHECK=1`; 8/8 appbench checksums for each mode.
`harness/rafuzz.py` has both knobs.

Follow-up (2026-12-19, `=4|5|6` fixed-def-only modes): splitting `=1`
into `=2` (use-only) vs `=4` (def-only: entry args + call results),
`=5` (entry-inst defs only), and `=6` (non-entry defs only) showed that
the move-count gain came from fixed *definitions*, while the use-only
half (`=2`) caused regressions on both `regex-automata` (`+364` insns,
`+294 mov_reg`) and `miniz_oxide::compress_inner` (`1270 -> 1284`).
`regex-automata` (aarch64): `=0` `182,444` (`mov 16,976`), `=1` `-1,855`
(`mov -1,613`), `=2` `+364` (`mov +294`), `=4` `-2,347` (`mov -1,945`,
`-11.5%`, `ld -73`), `=5` `-1,892` (`mov -1,711`), `=6` `-424` (`mov
-258`). `miniz_oxide::compress_inner` (aarch64): `=0` `1270` (`m76`),
`=4` `1270` (`m70`), `=5` `1270` (`m70`), `=6` `1270` (`m76`).
All 6 native `ctime-v2` crates shrink monotonically under `=4` with
`PLIRON_RA_CHECK=1` clean: aarch64 `-25,804 B` (`-0.93%`: kernels
`-216`, regex-syntax `-2,660`, syn `-10,172`, aho-corasick `-1,820`,
regex-automata `-9,528`, gimli `-1,408`); x86-64 `-11,216 B` (`-0.36%`:
kernels `-275`, regex-syntax `-551`, syn `-5,400`, aho-corasick `-296`,
regex-automata `-4,409`, gimli `-285`). wasm builds (`kernels-wasm`,
`regex-wasm`) are byte-identical. `appbench` x86-64 (5 interleaved PMU
rounds vs LLVM, 8/8 checksums match): `.text` `3,254,039 -> 3,242,999 B`
(`-11,040 B`), geomean instructions `1.0070x -> 1.0055x` (`-0.15%`,
6/8 improved, 1 tied, `flate2_deflate` `+0.34%`), geomean cycles
`0.9882x -> 0.9800x` (`-0.83%`: `regex_search -3.73%`, `hashbrown_100k
-2.05%`, `flate2_deflate -1.55%`). aarch64 `placement.py kernels
--copies 8 --stat min`: 19/19 clean (`sortw -0.077%` and `strwork
-0.169%` real insn wins, `chars_mixed +0.004%`, rest placement).
`rafuzz` seeds 3100000..3140000 (10k each for `=4`, `=5`, `=6`, and
`=4 MAX=100`): 0 failures, 0 unallocatable. Regression test:
`pliron-clif-opt/tests/fixdetach_def.rs`.

## `PLIRON_RA2_LOOPTRIM=1|2` (2026-12-14, opt-in, measured, not for default): a split piece is not trimmed out of a loop it is live around

`ion/process.rs` (`looptrim_end`, `looptrim_start`, `bundle_covers`).
`split_and_requeue_bundle` trims the first piece of a split back to its
last use and the second forward to its first use, and what is cut off
goes to the spill bundle. "After the last use" is a statement about the
block order, not about control flow: a block behind that use that jumps
back to a block of the piece carries the value on that edge, from the
stack into the register, every trip. miniz_oxide's `compress_inner` on
Windows: the hole eviction cut the `next` table pointer (`v2098`,
`[453..588)`) at the compare loop's entry (instruction 544) and the piece
ahead ended at 517, its last use in the hash-chain walk. The walk's last
two probes are laid out behind that use and jump back; two distance
temporaries took the register there, and the pointer was stored and
reloaded twice around the third probe on every trip.

With the knob the first piece reaches the end of the last block that
jumps back into it (the second piece starts at the first block it jumps
back to), found over the bundle's ranges as a whole: every range ahead of
that point stays, ranges without a use included, and a range that
straddles it is cut there. At most `LOOPTRIM_BLOCKS` (256) blocks of the
trimmed region are looked at. `=1` every trimmed split; `=2` only the
cuts a hole eviction makes (`Ctx::looptrim_cut`).

Linux appbench against LLVM, instructions (min of 7), default -> `=1` /
`=2`: syn_parse 1.0671x -> 1.0647x / 1.0671x, serde_json 0.9953x ->
0.9945x / 0.9953x, toml_roundtrip 1.1153x -> 1.1150x / 1.1153x,
regex_search 1.0377x -> 1.0490x / 1.0377x, flate2_deflate 1.0258x ->
1.0248x / 1.0258x, tiny_skia_2d 0.8992x -> 0.8950x / 0.8992x. `=1` costs
regex_search 1.1% (`PikeVM::search_imp`, `determinize::next`: the kept
pieces are evicted again by what needed the register and end up split in
worse places); `=2` changes two functions (`compress_inner` -2
instructions, aho-corasick's `fill_failure_transitions` -8) and no count.
Windows (i7-12700K, wall time against LLVM): flate2_deflate 1.0703x ->
1.0545x with `=2` in one run of 25 trials, but 1.084x -> 1.090x, 1.081x
-> 1.054x, 1.073x -> 1.061x, 1.056x -> 1.059x in four tables of 11, and
over `PLIRON_EH_FREQ=1` 1.067x -> 1.062x, 1.059x -> 1.066x, 1.062x ->
1.054x, 1.064x -> 1.061x: at most 1%, inside what the tables resolve.

Why it is not a default: the gain needs a free register for the longer
piece. In the regression test's shape (`through_values_around_compare_loop`
with a division behind the inner loop's last store) ten through values
lose both back-edge reloads, but with twelve no register is free, the
kept pieces are evicted by the division's `rax`/`rdx` and split again,
and the inner loop goes from 2 stack loads to 4.

Test: `looptrim_keeps_a_cut_value_in_its_register_to_the_back_edge`
(`pliron-clif-opt/tests/carbon_x64_parity.rs`). Checked: rafuzz seeds
4000000..4040000 with no failure for `=1`, `=2`, `=1` with
`PLIRON_RA2_MAXSPLITS=2`, `=1` with `PLIRON_RA2_REGION=0`, `=1` with
`PLIRON_RA2_FIXDETACH=1`, and `=2` with `PLIRON_RA2_HOLEVICT_MAX=200
PLIRON_RA2_HOLEVICT_RATIO=1`; the default build's appbench binary is
byte-identical with and without the code.

## `PLIRON_RA2_POTTS_STACK=1` (2026-12-15, opt-in, measured, not yet for default): a use-free piece may take the value's own spill slot

`ion/potts.rs` (`potts_slot`, one more label in the α-expansion loop,
`potts_assign` taking `None`). `PLIRON_RA2_POTTS` relabels a value's
place block by block to remove edge moves, but its labels were registers
only: a piece that could not hold a register kept paying the move on the
edge into it. ion gives a split piece one place over its whole stretch
of the linear block order, so a piece cut for a use behind a loop holds
its register through every block of the loop that lies in that stretch,
while the loop's blocks ahead of the cut are in the spilled piece: the
value is reloaded on the boundary between the two on every trip and
never read. winnow's `take_till1` (toml_roundtrip's byte loop) reloaded
its struct-return pointer from the stack twice a byte.

With the knob the value's own spill slot joins the candidate labels —
only for a value whose spillset is required and already has a slot, and
only when some end of its energy already sits in that slot. A block
piece may take the slot when it holds no use and no definition (a use
inside would need a reload the energy does not price). The slot is
reserved over every live range of the spillset (`spill.rs`: the set's
extent, or with `PLIRON_RA2_SLOTLIVE` the union of its ranges), so the
label needs no freeness test; a piece that switches is cut out and moved
to a bundle with no allocation of its own, which resolves to the slot in
`get_alloc_for_range` exactly as ion's spill bundles do, and the stores
and reloads on its borders come from the ordinary edge-move insertion.
Pareto mode still refuses any step that gives an agreeing edge a move.

Linux appbench, exact instructions against LLVM (min of 7, two tables):
toml_roundtrip 1.1025x -> 1.0979x in both tables, flate2_deflate 1.0048x
-> 1.0038x, syn_parse/serde_json/regex_search/sha256/tiny_skia_2d equal,
hashbrown_100k 1.0011x -> 1.0068x in one table and 0.9991x -> 1.0147x in
the other (its count moves with the address-seeded hashing, see the
history note). 8/8 results equal to LLVM's in both tables. Static: 136
functions differ, all in toml_edit/winnow/regex_syntax/syn/aho_corasick
code, `.text` -600 instructions, no function more than a few
instructions worse. Cycles did not resolve: toml_roundtrip read 1.0508x
-> 1.1077x in one table and 1.0474x -> 1.0189x in the other on the same
host.

Why opt-in for now: the verified gain is one workload's ~0.5% and
cycles on the i7-7700 did not reproduce it inside noise. The label
stays behind `=1` until a longer table (and a Windows reading) says the
freed registers do not come back as pressure elsewhere.

Checked: rafuzz seeds 5000000..5040000 with `=1`, 5100000..5120000 with
`=1`, and 5200000..5220000 with `=1 PLIRON_RA2_POTTS=2`, no failure; the
stack counter reports 15002 and 43430 piece assignments in the last two
runs; the default build's appbench binary is byte-identical with and
without the code. `harness/rafuzz.py` has the knob.

## `PLIRON_RA2_STORESINK=1` (runtime, default off): branch spill-store sinking

`src/ion/postopt.rs` (`sink_stores`), `src/lib.rs` (`storesink_on`): sinks a
spill store `r -> s` at `Before(branch)` into the head of its unique live
single-predecessor successor when every other successor is dead for `s` (zero
code-size growth: one store moves to one edge block). Unit test:
`storesink_moves_branch_spill_into_unique_live_succ`. On `appbench-ext`
(macOS ARM64, `PLIRON_RA_CHECK=1`), sank 10 stores across 8 functions
(`rustfft::factor_transpose::{2,3}` past `cbz`, `lz4_flex::decompress_safe`
×3 past `b.hi`/`b.lo`), `changed fns non-nop: 0, net +0`, all checksums OK.
Kept default-off (20r interleaved A/B neutral within noise; see
`docs/history/2026-12-20-dijkstra-storesink-edgehoist.md`).

## 2026-12-21 compile-cost cuts (`regionsplit.rs`, `postopt.rs`)

- `src/ion/regionsplit.rs` (`Flow`): reuse `q` and `path` `Vec<u32>` buffers across `bfs`/`max_flow` calls (and `self.level.fill(-1)`), avoiding a fresh `Vec` allocation per Dinic BFS.
- `src/ion/postopt.rs` (`run_inner`): drop the redundant final `for b in 0..nb { meet_into(...) }` sweep when the forward dataflow converged (the final `!changed` sweep already computed every `ins[b]` against the final unchanged `outs`).
- `src/ion/regionsplit.rs` (`try_region_split`, `Flow::max_flow_bounded`): reuse one `Flow` across candidate registers via `reset`, prune candidates whose `forced` lower bound cannot beat `best.min(total_s * ratio)` before building the graph, abort Dinic early once `!(flow as f32 / 4.0 + forced < limit)`, and reuse `free` as `in_r`.
- `src/ion/regionsplit.rs` (`Flow`, `try_region_split`): pack arc `(to, next, cap)` into a single 16-byte `#[repr(C)] struct Arc`, fill `head`/`level`/`it` in place on `reset` when length matches, hoist `node_cap`/`edge_caps` outside the candidate loop, and drop the redundant post-`max_flow_bounded` `bfs(s)` call (strictly `ops`- and byte-identical).

## `PLIRON_RA2_MOVEHINT` (default `2` since 2026-12-22, `=0` off, `=1`): program-move hints

`src/ion/hints.rs` (`move_hint`, `fixed_reg_of`), `src/ion/process.rs`
(`process_bundle` takes the hint), `src/lib.rs` (`movehint_mode`). A bundle
about to be allocated prefers the register a program move
(`Function::pliron_move`) hands its value to or takes it from: the other
side's register if it has one, else that side's single fixed-register
constraint. Cranelift copies a multi-use call argument into a fresh vreg
(`arg_detach`) whose use is fixed to the argument register; the source took
the first free register in scan order and kept a `mov x0, x1` in front of
the call (regex-automata: 1,320 such x0-x7 shuffles left after
`POTTS_COPY`, LLVM 274 shuffles in all). `1`: only for a bundle without a
spillset hint; `2`: also in place of one. Held-out exact non-nop, `=2`:
pulldown -0.573%, compression -0.322%, blind-sig -0.220%, protobuf
-0.120%, html -0.045%, blake3 -0.032%, regex -0.020%, json -0.002%;
`=1` costs compression +0.016%. `__text` on four genus crates -4.7 KB
(`=2`). rafuzz: 100k seeds at each value, no failure
(`docs/history/2026-12-22-memcpy-frontier.md`, item 2).

## `PLIRON_RA2_EDGESINK` (default on since 2026-12-22, `=0` off; x86-64 not measured): one copy of a join's identical edge-move groups

`src/ion/postopt.rs` (`edge_sink`), `src/lib.rs` (`edgesink_on`). After
the other post-allocation cleanups: when every predecessor of a block ends
in an operand-free, clobber-free jump to it, and the edits ahead of each
jump (`after(prev)` through `before(jump)`) are the same moves in the same
order, the block takes the group once at its start, ahead of its own
edits there, and the predecessors lose theirs. Each path still runs one
copy; the code is smaller (`if c { x = f() } else { x = g() }`: each arm
`mov x21, x0; b join`, LLVM one `mov` after the join). `edit_vregs` is
rebuilt in step. Labels must be equal on stack moves (they decide
rematerialization and dead spill stores). Register moves whose labels
differ (each arm passes its own value) sink unlabelled, and each
predecessor keeps a labelled self-move (`r -> r`, emitted as nothing)
so label-counting users (`PLIRON_CSETBR`'s dead-cset test) still see the
use. Linear in edits plus blocks. Size on four genus crates -3,036 B
(regex-automata -1,932, num-bigint -800); held-out exact non-nop within
-0.054%..+0.007%. Test `pliron-clif-opt/tests/aarch64_edgesink.rs`
(under `PLIRON_RA_CHECK=1`); `docs/history/2026-12-22-siz-ra-moves.md`.

`postopt` dataflow columns (2026-12-23, unconditional, output-identical;
`ion/postopt.rs` `run_inner`, `transfer`): the mirror state holds only the
pregs some edit names, in preg-index order, not all `PReg::NUM_INDEX`
(256). Only an edit makes a preg mirror a slot, so a def or clobber of
another preg changed nothing, and the forwarding search's first match is
the same in the same order. `ins`/`outs` were 4 KiB per block each, every
function: ripgrep's `rg` crate 2.0G fewer instructions (-0.9%) and fewer
page faults (`docs/history/2026-12-23-table-reuse.md`).

## `PLIRON_RA2_REGION_WALK`, `PLIRON_RA2_POTTS_OIDX` (2026-12-24, default on, `=0` off each; compile time only, output-identical)

- `REGION_WALK` (`ion/regionsplit.rs`, `try_region_split`): the
  candidate scan tested each block piece of the bundle against each
  preg's allocation map with a fresh `btree.range(key..).next()`, one
  O(log n) seek per piece per preg (6.1G of 22.4G under
  `try_region_split` on polars_core). The pieces come in block order,
  so a preg keeps one range iterator and steps it forward while the
  current entry ends at or before the piece starts. After 8 steps it
  seeks again, so a long gap costs no more than the old probe. The
  first entry with `to > key.from` is the same either way.
- `POTTS_OIDX` (`ion/potts.rs`, `potts_relabel` / `potts_build`): the
  start of each vreg's entries in the sorted `blockparam_outs` comes
  from an index built in one sweep per `potts_relabel` call, not from a
  `partition_point` per value per build (0.78G on polars_core).

Both together: polars_core insn:u -0.29% (1831.4G -> 1826.1G), syn
-0.36%, objects byte-identical (polars_core, syn, regex-syntax,
regex-automata). `docs/history/2026-12-24-regalloc-attrib.md`.
