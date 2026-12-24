# 2026-12-24: the inliner's second round reuses the first round's cost model

Follows `2026-12-24-inline-move.md`. That note's verdict on the cost model
was "needs caching rather than walk removal". This note measures how much
caching could give before building it, then builds the exact form.

## Milestone

polars_core compile, insn:u on big-vps: 2259G at the start of the census
(`2026-12-23-pass-census.md`), 1901G after `PLIRON_INLINE_MOVE`. That is
-15.8% in two days. The ratio against stock rustc went from about 2.26x to
about 1.95x, so it is now under 2x. With this note it is 1877.5G (-16.9%
since the census start), 1.95x against stock's 964.9G.

## 1. What repeats: `PLIRON_INLINE_QSTATS=1`

`pliron-ir-opt/src/qstats.rs` is a new observability knob. It does not change
output. For each of the four memoized queries it logs one line per inliner
run (`pliron::stats`, `qstats <cgu> <run>: ...`):

- `callee_info`;
- `callee_tags`;
- `ref_setup`;
- `cost_of_ref_cap`, the walk under every `spec_cost`/`lean_cost`/`specref`.

Each line gives calls, ops walked, and how many of them repeat an earlier
query of the same CGU. A repeat has the same kind, the same function, the
same key (the arguments' known constants, `refs`, cap, flags) and the same
body fingerprint (block, op, operand and successor ids).

There are four default inliner runs per CGU:

- `inline-always`;
- `inline`: the full run;
- `inline2`: a "touched" run over the callers the full run changed, the
  late cross-CGU copies, and the callers of the callees the full run
  inlined;
- `devirt-inline`: a "sites" run.

Every memo was local to one `run`.

syn (macOS, release backend), share of walked ops that repeat:

| run | `callee_info` | `callee_tags` | `ref_setup` | `cost_of_ref_cap` |
|---|---|---|---|---|
| always | 0% (260k ops) | 0% | - | - |
| full | 0.1% (1,376k) | 0.0% (734k) | 0.0% (542k) | 7.7% (774k) |
| touched | 89.2% (780k) | 60.2% (15k) | 99.4% (361k) | 98.1% (493k) |
| sites | 0.1% | 1.7% | 0.7% | 0.6% |
| all runs | 26.2% | 1.2% | 39.5% | 42.6% |

regex-syntax, touched run: `callee_info` 86.8%, `ref_setup` 97%,
`cost_of_ref_cap` 96.4%.

So the touched round asks almost only questions the full round already
answered, about bodies that did not change in between. CPU time
(`PLIRON_TIMING_CPU=1`): syn `inline` 765 ms and `inline2` 229 ms;
regex-syntax 259 ms and 65 ms. The bound for a cache is therefore most of the
second round, about a quarter of the inliner. The full round's 7.7% repeats
in `cost_of_ref_cap` come from `lean_over` retries at a larger cap and
similar sources. They were left alone.

## 2. `PLIRON_INLINE_CARRY` (default off; flipped in the next commit)

At the end of a full run, the run moves its memos into `st.inline_carry`.
These are:

- `infos`, `tagcache`, `refsetups`;
- `spec_cache`, `specref_cache`, `specref_lean_cache`;
- `lean_memo`, `lean_over`;
- `twopass_memo`, `twopass_spec_cache`.

Every `run` takes the carry at its start. Only a touched run uses it, and only
when its parameters hash the same (mode, limits, the knobs the values depend
on). Any other run discards it. The touched run must follow its full run
directly, with no IR pass in between. That holds at both call sites: the
default pair in `cgupool.rs` and the PGO pair.

### Why the carry is exact

The memos read only these inputs:

- the callee's own body;
- its per-op and per-value side tables;
- its own `lean_discount` entry;
- `cold` of the functions it calls, which inlining never changes.

So an entry stays exact as long as its function's body does. During a run,
a body changes only through `inline_call` (every site goes through it and
records the caller in `delta.callers`), `clean_fn`/`simplify_fn` (only on
those callers), and the move or erasure of dead callees.

Each memo already had its own in-run invalidation rule. The carry follows
that rule:

| memo | in-run rule | carried for | taken by the touched run for |
|---|---|---|---|
| `tagcache`, `refsetups` | dropped at every caller's fixpoint end | every live function | all |
| twopass/lean/specref | dropped at the fixpoint end of a caller that took code (`TWOPASS_INVAL`, default on) | every live function | all |
| `infos` | overwritten by `add_info!` at each fixpoint end (bottom-up), *before* `clean_fn` | unchanged functions, and callers whose `clean_fn` erased nothing | all (bottom-up) |
| `spec_cache` | never | unchanged functions | functions it will not process |

"Live" means still bodied and not freed; moved callees are neither.

Two more points keep the carry identical to a run without it:

- `carried_info` gives `caller_shape_checked` (`PLIRON_INLINE_SHAPE`'s sticky
  `comb_shape`) the value it would have had without the carry. A carried
  entry counts as present only after a query of this run has read it.
- Under the knob, a caller that took nothing keeps the `infos` entry made
  from its unchanged body instead of recomputing it.

Result:

- In syn's touched run, the repeats fell to 0 ops for `callee_info`,
  2k for `cost_of_ref_cap` and 0.6k for `ref_setup` (the rest are
  `lean_over` retries).
- Objects are identical with the knob off and on: regex-syntax
  `fb241c29ec435d79`, syn `1ae90fb3f3081517`, syn `-g` `4b51ba370bf88485`,
  regex-automata `221ebd134739d70e`, regex-syntax wasm32 (rlib hash
  `c82fc7a317c1b3c0` both ways).
- `harness/gate.py` with the knob on: green.
- syn's whole compile on macOS: 115.6G -> 114.2G instructions (-1.2%; two
  pairs agree).

## 3. Numbers

polars_core insn:u, big-vps, 051801ee + this patch. The object hash was
`e40676971c25c35e` in every row, the same as before the patch.

| build | insn:u |
|---|---|
| `PLIRON_INLINE_CARRY=0` (twice) | 1895.82G, 1895.94G |
| `PLIRON_INLINE_CARRY=1` (twice) | 1877.61G, 1877.42G |

The carry is -18.4G (-0.97%). The first round's own repeats and
`inline-always` (which computes `callee_info` with other limits, so it cannot
share) remain. Against stock rustc's 964.9G this is 1.95x.

## 4. The ceiling: cascade death

`2026-12-24-inline-move.md` §1 explains why the move took 38G and not the
55-80G bound. The rest of the "last copy" volume is in callees that die
later, in two ways:

- by cascade, when a caller that held their last site is erased in turn;
- in the final `free_dead` sweep.

At the time of the inline, they still have callers, so the body is cloned
and later freed. A byte-identical inliner cannot know at that point that the
callers will die.

That clone-and-free volume is the theoretical ceiling for any future inliner
restructure that may change output, such as:

- predicting cascade death;
- inlining in an order that makes the last site come first;
- deciding all sites of a callee together.

Such a change should be measured against that ceiling: about 17-42G on
polars_core (the 55-80G bound less the 38G the move took). It should not be
measured against the inliner's whole bucket.

## 5. What's next

A census re-check of polars_core with this in. See §3 and the dispatch
report.
