# dse: persistent `Demands` states; jumpthread incremental scoped out (2026-12-21)

This follows [`2026-12-21-regex-automata-cmp-round2.md`](2026-12-21-regex-automata-cmp-round2.md).
That round found dse superlinear: on regex-automata's 48 functions of at
least 2,000 instructions ("big"), dse cost 2.5x per instruction what it
cost on the 197 functions of 500 to 2,000 ("mid"). This round replaces
the dense per-block state with a persistent map. The change is `428431d2`,
and output is byte-identical.

## What the cost was

I instrumented the fixpoint on big (a scratch build, not committed):

| per pop | mean |
|---|---:|
| merge of the successor states (clone, union, intersect, `ncov` sum) | 448 ns |
| clone of the state for the transfer | 237 ns |
| the transfer itself | 82 ns |
| widening union with the old `inn` | 207 ns |
| `out == d` check | 86 ns |

| what changes | |
|---|---:|
| keys a transfer changes | 2.15 of ~33 |
| keys a merge changes against its first successor | 6.2 of ~32 |
| merges whose result equals the first successor's state | 51% |
| pops per block | 2.7 |
| pops that change `inn` | 92% |

Almost all of the cost was O(state) copies and joins, done to change a few
keys. States hold about 33 keys on big and 5 on mid, which is the 2.5x.
The worklist order cannot change: widening and the `MAX_LOCS` overflow make
the fixpoint order-sensitive. So the fix is a structure whose copy is free
and whose join costs what differs.

## The structure

`pliron-clif-opt/src/pmap.rs` is a treap of `Rc` nodes. A key's priority is
`splitmix64` of its code, and `Root::V(v)` / `Root::S(s)` code as
`2v` / `2s+1`. Because `splitmix64` is a bijection, no two keys tie, so a
key set has exactly one tree shape. That gives the operations below:

- Copy is one `Rc` clone.
- Insert and remove copy one root-to-key path.
- `union`, `intersect` and `==` take the subtree two operands share as is
  (pointer equality). When the roots carry the same key, the split is free,
  so their cost follows the difference.
- `==` is structural, which by canonicity is set equality.
- Nodes carry the subtree's key count and value weight (range-list
  length), so `ncov` after an intersection is read off the root instead of
  summed.

No new dependency: neither `im` nor `rpds` is in the tree.

`Demands.locs`, `cov` and `roots` use it. Every rule is unchanged:

- the `nlocs`/`ncov` accounting;
- the `MAX_LOCS` overflow points;
- the short-circuit in `written`, where a full `cov` does not create an
  entry;
- `union`'s gate on a non-empty `o.locs`.

Map iteration order changed from hash order to key order. Nothing reads it
except an `any()` and the trace dumps. `written` writes an entry back only
when it changed, so an untouched entry stays shared.

## Results

`clif-check bench`, retired instructions for the whole CLIF pipeline
(repeatable to about 0.1% here):

| set | before | after | |
|---|---:|---:|---:|
| big, three pairs | 27.47G | 26.76G | -2.6% |
| all 1,699 regex-automata functions, two pairs | 55.52G | 54.76G | -1.4% |
| mid, two pairs | 16.83G | 16.80G | -0.1..-0.35% |

Per step on big, 4 interleaved rounds:

| step | before | after |
|---|---:|---:|
| dse | 54.1 ms | 34.2 ms |
| dse2 | 31.3 | 23.0 |
| dse3 | 29.7 | 21.8 |
| unroll2 (runs dse) | 80.3 | 66.7 |

The big/mid per-instruction ratio of the dse steps is now about 1.6x.

The live regex-automata compile (`PLIRON_TIMING_CPU=1`, thread CPU summed
over CGUs, medians of 3 alternating runs at load about 40):

| step | before | after |
|---|---:|---:|
| dse | 118 ms | 87 ms |
| dse2 | 73 | 60 |
| dse3 | 71 | 53 |
| unroll2 | 129 | 112 |

The four together go from about 396 to 312 ms of CPU, about 1.4% of the
CLIF pipeline's CPU. Every crate's large functions pay this term, so the
same change applies suite-wide.

What remains in dse on big (samply, share of `dse::run`):

- `Demands::union` 31%, now diff-proportional.
- `transfer` 21%.
- `dse_inputs` 18%: the alias inputs, a separate analysis.
- `Uses::new` + `slotprov` 10%.

## Verification

- ctime-v3, 14 crates: 92 objects, 0 differ (rlib `.o` members byte for
  byte, dylibs by `otool -t`).
- Corpus: `clif-check codegen --vcode` over all 1,699 regex-automata
  functions, before and after: the files are byte-identical.
- `--check` with `PLIRON_VERIFY=full`: 1,455 ok, 244 inconclusive, 0 bad,
  as before.
- `pmap::tests::matches_btreemap_and_is_canonical`: random inserts,
  removes, unions, intersections and retains against a `BTreeMap`. It
  checks heap and search order, and that equal contents built in different
  orders give equal trees.
- `harness/gate.py --skip debuginfo` at `428431d2`: passed, 159 jobs.

## Secondary: incremental jumpthread, scoped and stopped

`PLIRON_TRACE=pliron::jumpthread=info` over all 1,699 functions covers
1,519 `run_rnn_cd` calls, 502 ms traced:

| part | time |
|---|---:|
| first fixpoint iteration | 143 ms |
| later iterations | 269 ms |
| later iterations with at most 2 round edits (the final iteration that confirms convergence included) | 185 ms (37%) |

Those 185 ms split as round 75, ifconv+bypass 37, trivp 26, domcond 24
and deadp 23. Iterations per call: 1 (513 calls), 2 (243), 3 (483),
4–7 (205), 8 (75).

An exact incremental version needs, per edit, the set of blocks whose
answer could change. For `round` that set is not local:

- A candidate merge's threading decision reads `facts_at(pblock)`, which
  follows dominating conditions through the dominator tree.
- It reads the function-wide `NonNull` fixpoint (`nn_params`, evicted per
  retarget but re-proven globally).
- It reads ranges and known bits.

An edge retarget changes the dominator tree and can change those facts at
blocks far from the edit. `domcond` has the same dependency, and `ifconv`
would need its own diamond-level dirty tracking.

Proving a dirty-set rescan equal to the full rescan would mean tracking
dominator-subtree changes, `NonNull` proof changes and value-fact changes
together. Following the task's instruction, I stopped there. The cheap,
exact skips (`round_quiet`, `deadp_stale`, `bypass_stale`, the `trivp_inc`
dirty set, `ic_dirty`) are already in place. Capping the iterations would
change codegen.

## MTHELP_FN / INFLIGHT quiet-host A/B

Not run: the load average stayed between 28 and 60 the whole time, never
below 8.
