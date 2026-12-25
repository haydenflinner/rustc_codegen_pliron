# 2026-12-25: the inliner's cascade-death ceiling is empty; `frozen_args` skips walks that cannot record

Follow-up to `2026-12-24-inline-carry.md` §4 and the endgame accounting
(`2026-12-24-endgame-accounting.md`). Both listed a "cascade-death ceiling"
of 17-42G on polars_core: callee bodies cloned at a site and then erased
later, by cascade or by the final sweep, which `PLIRON_INLINE_MOVE` could
not turn into moves.

## 1. The ceiling, measured: about zero

How it was measured:
- A local event log (instrumentation only, not committed) recorded:
  - every inline, as a clone or a move, with its op count and the callee's
    remaining callers;
  - every erase anywhere in the IR pipeline: the deadfree loop (the callee
    itself, or a cascade), `free_dead`, `home_copies` (xcgu copies going
    back to their home), `xcrate_erased`, and `dead_fns` marking;
  - every mutation of a body as a caller;
  - the functions still alive when the IR passes end.
- For each callee, the clone that could have been a move is its last
  clone, and only if the callee dies afterwards.

| input | ops moved | ops cloned | last clone, callee dies later | last clone, callee lives |
|---|---|---|---|---|
| polars_core | 24.37M | 7.09M | **1,110 (19 fns)** | 653k |
| syn | 680k | 401k | 9.8k (147 fns) | 51k |
| regex-syntax | 336k | 148k | 2.4k (11 fns) | 19k |

- Every case that remains is an xcgu copy erased by `home_copies` after
  `inline2` or partinline. That is, the callee still had callers, and the
  touched inliner run or partinline read its body again before it went
  home.
- No last-cloned callee died in the deadfree loop's cascade, in
  `free_dead`, or by `dead_fns` marking. No callee was unaccounted for.
- The rest of the 7.09M cloned ops are earlier copies of callees that are
  inlined at several sites. Those copies are needed.

So the "17-42G" was the slack between a bound (78% of clone volume was a
last copy before an erase, priced at the clone path's cost) and what the
move realized. It was never a measured volume.

On the options the coordinator listed:
- **(a), a second move pass after the cascade sweep.** Nothing to
  recover. It also could not save anything as posed: once a body is known
  dead, its clone has already been paid for.
- **(b), death prediction.** It would chase the same 0.004%.

Neither was built.

## 2. `PLIRON_INLINE_FROZENSKIP` (option (c): what each inline pays per op)

`inline_call_impl` costs 61.0G on polars_core in the endgame profile.
Its largest child is not the clone. It is `frozen_args`'s per-load walk:

| frame | G |
|---|---|
| `ptr_base_memo` (from `frozen_args`, one walk per load of each clone or move) | 13.44 |
| `clone_blocks_into_pairs` | 13.02 |
| self | 9.48 |

**What the walk does.** After each inline, `frozen_args` tags the loads
of the new clone that read inside a frozen pointee (`frozen_loads`, which
licm reads). For every load it follows the pointer back to its base
through GEPs, block args and store-to-load forwarding, then asks
`frozen_of` whether a record covers that base.

**Almost every walk finds nothing.** On syn, 132,330 walks gave 3,234 tags
(2.4%).

**Why a walk can be skipped exactly.** `frozen_of` answers from one of
two places:
- a `region_frozen` / `region_frozen_op` record whose region
  `anc_or_self` finds on the clone entry's region chain;
- a frozen param of the containing function (`caller_frz`).

The knob keeps the set of every region id any record names
(`State::frozen_regions`). Every writer of the two tables adds to it:
- `frozen_args`' two pushes;
- the clone's copy with remapped regions;
- `irunroll`'s copy.

The set is never shrunk. The walk is skipped when all of these hold:
- no region on `entry`'s chain is in the set (checked over the same 64
  steps `anc_or_self` takes);
- the containing function has no frozen params;
- this call made no record (`callee_frozen`).

Then every `frozen_of` returns `None`, and the walk records nothing.

`PLIRON_INLINE_FROZENSKIP_CHECK=1` walks anyway and asserts that no tag
was made. A first variant marked whole functions that hold records. It
was exact too, but skipped only 6% (regex-syntax) and 30% (syn) of walks,
because once a function receives a frozen inline it stays marked.

| input | walks skipped | instructions | objects |
|---|---|---|---|
| polars_core (big-vps insn:u, `STEPCACHE=0`) | | 1730.10G / 1730.25G -> 1721.86G / 1721.74G (-8.4G, -0.48%) | `e40676971c25c35e` in all four |
| syn (macOS, fast build) | 73% | 168.79G -> 166.40G (-1.42%) | identical |
| regex-syntax (macOS, fast build) | 58% | 76.32G -> 76.08G (-0.32%) | identical |

Objects were also identical with the knob on, and the check mode held, on
regex-automata, syn `-g` and regex-syntax wasm32 (whole rlib). The check
mode also held under `cargo test -p pliron-ir-opt`.

## 3. What is left of the clone path

`clone_blocks_into_pairs` (13.0G) is the copy itself. It runs on the 23%
of inlined ops that are clones every one of which is needed. Self time
(9.5G) is the side-table copy per tagged entity. Neither has a ceiling
like the ones above. The remaining `ptr_base_memo` walks are the ones
whose clone sits under a frozen region, where a tag is possible.
