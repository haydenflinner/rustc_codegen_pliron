# 2026-12-24: the inliner moves a callee's last body instead of cloning it

Follow-up to `2026-12-24-inliner-round2-attrib.md`, which found that 78% of
the inliner's clone volume on polars_core is a callee's last copy before it
is erased. Yardstick: exact `instructions:u` of one polars_core 0.55.2 compile
on big-vps (x86-64), with `PLIRON_STEPCACHE=0` and a fresh cache dir. Objects
were compared by hash for every change below.

## 1. `PLIRON_INLINE_MOVE` (5dce8b5b, default on in e9d4ebd3)

After each inline, the deadfree sweep in `inline::run` erases the callee when
nothing references it any more. The sweep's tests are:

- not the caller itself, not address-taken, not already dead;
- `Local` linkage, with a body;
- no caller left in `Adj::callers_of`.

`erased_after_inline` evaluates the same tests *before* the inline, against
the call graph as `Adj::inlined` will leave it: this site removed, plus one
site of the caller for each call in the body. A body that calls itself
therefore keeps a caller and is cloned, so recursion needs no special case.
When the test says the callee dies, `move_blocks_into` unlinks its blocks and
appends them to the caller's region in source order, as the clones would have
been. The `IrMapping` and the `pairs` list are the identity over the body.

So every side-table copy that `inline_call_impl` makes from a callee entity
to its clone rewrites the entry in place. The scaled counts, remapped regions,
`inline_hist` nodes, invokes and the `br cont` for returns come out as after
a clone. Entries a clone would not have received are dropped, because after a
clone they would be stale keys on dead callee entities:

- value-keyed: `lt_root`, `escape_copies`, `homes`, `sroa_defer`/`why`,
  `frozen`, `noalias`, `region_nn_op`, `nnargs`;
- op-keyed: `fmtfast_sites`, `ne_null`, `eq_null`, `invariant`,
  `icall_sites`, `dead_unopt_ops`;
- `invokes`, `icp_calls` and `inline_hist` on ops that are not in `calls`;
- `memop_hints` on ops that are not intrinsics.

The sweep then erases the emptied function as before. It counts the moved ops
into `freed_ops`, so `purge_dead` keeps its pace. An assert checks that the
moved callee really was erased.

A move is refused, and the body cloned, in these cases:

- `st.dbg` or `dbg_notes` is present (`-g`). In place, the variable
  declarations and pieces would be added to the originals instead of
  replacing them.
- The body has nested regions.
- The body has a `pliron.eh.rethrow`. Its rewrite erases ops that
  `Adj::inlined` still reads.
- The cached tags no longer list the body's blocks.

`PLIRON_INLINE_MOVE_CHECK=1` also recomputes the callee's tags before every
move and asserts that they equal the cached ones. It never fired.

Byte-identical, `PLIRON_INLINE_MOVE=1` against `=0`:

- regex-syntax native and wasm32;
- regex-automata;
- syn, with and without `-g`;
- polars_core (`e40676971c25c35e`).

`cargo test -p pliron-ir-opt` passes with the knob and its check mode on, and
the gate is green with the knob default on.

| input | moves | off | on |
|---|---|---|---|
| polars_core insn:u | | 1938.67G / 1939.03G | 1900.47G (-2.0%) |
| regex-syntax (macOS, instructions retired) | 2,595 (346k ops) | 56.16G | 55.43G (-1.3%) |
| syn (macOS) | 7,637 of 15,950 inlines (680k of 1,081k ops) | 117.53G | 116.40G (-1.0%) |

The inliner's perf bucket on polars_core went from 285.9G to 249.8G.
`clone_blocks_into_pairs` is now 12.7G inclusive (it was 53.7G), and the move
itself costs 1.5G.

### Why 38G and not the 55-80G bound

On syn, a trace of every erase the sweep makes right after an inline found no
clone-then-erase left: every immediate last-site erase is now a move. The
rest of the "last copy" volume is bodies that die *later*:

- by cascade, when a caller that still held a site of theirs is itself
  erased;
- by the final `free_dead` sweep.

At the site, those callees still have callers, and whether those callers die
depends on decisions not yet made. Moving them would need the inline order
changed, which is not output-identical.

## 2. Cost-model walks

A fresh profile with the move on (fp backend, `instructions:u`, period 2M):
217.3G under `inline::run`.

| frame | inclusive G | self G |
|---|---|---|
| `inline_call_impl` | 72.9 | 11.0 |
| `callee_info` | 27.7 (`param_uses` 11.7, `cond_params` 2.3) | 9.1 |
| `cost_of_ref_cap` | 23.5 | 9.0 |
| `callee_tags` | 16.8 | 14.5 |
| `clean_cost_ref_with` | 16.0 | |
| `ref_setup` | 12.6 | 8.5 |
| `loop_blocks` | 12.5 (7.6 from the site scan, 2.2 `callee_has_loop`, 2.7 `doomed_blocks`) | |
| `lean_cost_le` | 7.5 | |
| `CalleeMemo::get` / `callees` (all from the `self_rec` set at run start) | 6.9 / 6.3 | |
| `Adj::build` | 6.5 | |
| `ref_consts_in` | 5.8 | |

Exact changes made (output-identical, polars_core numbers in §3):

- `callee_tags` / `tag_value`: each side table is tested for emptiness once
  per body, not once per op or value (`ValTabs`). The probes are cache misses
  into large column tables.
- `ref_setup`: the escaped-slot scan walked every op even with `specmem` off.
  Its invoke probes now use `Invokes::may_be_in` per block, as `callee_info`
  already did. `cost_of_ref_cap` gets the same invoke guard.

Looked at and left alone:

- `loop_blocks` per site-scan round. An incremental update would have to
  match Tarjan's SCCs exactly through invoke edges and blocks that do not
  return.
- `direct_callee` probing `st.calls` before the op-type test. Reordering is
  exact only if no non-`CallOp` is ever a key, and 15 insert sites would have
  to be audited.
- Sharing one call walk between `Adj::build` and `CalleeMemo`. `Adj` persists
  across rounds, so the sharing only applies in the round that builds it.

## 3. Numbers

polars_core insn:u on big-vps. The object hash was `e40676971c25c35e` in
every row.

| build | insn:u |
|---|---|
| 067b9499 + move patch, `PLIRON_INLINE_MOVE=0` (twice) | 1938.67G, 1939.03G |
| same, `=1` with `_CHECK=1` | 1917.55G |
| same, `=1` | 1900.47G |
| e9d4ebd3 (move default on), `PLIRON_INLINE_MOVE=0` | 1939.10G |
| e9d4ebd3 | 1900.91G |
| + §2 table and invoke guards (twice) | 1900.28G, 1900.63G |

The run-to-run spread is about ±0.4G. The move is -38.2G (-2.0%). The
cost-model guards are about -0.4G, which is no larger than that spread. They
are exact and cheap, so they are kept, but they are not a measured win. The
cost model's remaining 3.6x against LLVM is per-op work that is actually done
(`ColMap` probes of tables that do have entries, `reaches_alloca`,
`param_uses` DFSs), not wasted walks. Closing it means caching or skipping
the work itself.

