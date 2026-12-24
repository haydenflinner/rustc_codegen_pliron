# 2026-12-24: the inliner's move path and `frozen_args` (`PLIRON_INLINE_MOVEKIND`, `PLIRON_INLINE_FROZENLA`)

The second half of the dispatch after memcpyopt's walks
(`2026-12-24-memcpyopt-walks.md`): `inline_call_impl` 72G and
`ptr_base_memo` 12.9G in the polars_core census (fp backend at b0a962c2,
1924.3G total, `perf record -c 1000000`).

## Where `inline_call_impl` goes

| frame | G |
|---|---|
| `ptr_base_memo` (from `frozen_args`, one call per load of each clone) | 13.12 |
| `clone_blocks_into_pairs` | 12.67 |
| self | 11.33 |
| `ColMap::remove` on ten side tables (the `PLIRON_INLINE_MOVE` path) | about 11.5 |
| `frozen_of` | 2.91 |
| `leaf_arg` | 2.75 inclusive |
| `move_blocks_into`'s `drop_val` closure, self | 1.42 |

`ptr_base_memo`: `store_src` 6.12 (the backward clobber scan of a load
whose pointer was itself loaded; `same_ptr::norm` 1.05 of it), `gep_offset`
1.99, `arg_src` 1.97, self 1.25, memo hash 0.81.

## `PLIRON_INLINE_MOVEKIND`: the move path's side-table removes

A moved body has to leave the State a clone followed by the callee's erasure
would leave, so `move_blocks_into` dropped every moved op from eight
op-keyed tables and every moved value from nine value-keyed tables. That is
a hash probe per table per op or value, and the tables are CGU-wide. But each
table only ever keys one kind of entity, and an entity never changes kind
(a recycled arena slot gets a new version):

- `invokes`, `icp_calls`, `inline_hist`, `memop_hints`, `fmtfast_sites`,
  `icall_sites` key calls (`CallOp`, `CallIntrinsicOp`);
- `ne_null`, `eq_null` key the builder's `icmp`s;
- `dead_unopt_ops` keys `FuncOp`s;
- `lt_root`, `escape_copies`, `homes`, `sroa_defer`, `sroa_why` key allocas;
- `frozen`, `noalias`, `nnargs` key block parameters.

On any other entity the remove finds nothing, so it is skipped. In debug
builds an assertion checks that the skipped table really has no entry
(the gate's debug stanzas ran with the knob on). `invariant` and
`region_nn_op` key several kinds and are still removed for every entity.

## `PLIRON_INLINE_FROZENLA`: the caller's frozen leaves, once

When no region record matches, `frozen_of` falls back to the containing
function's own frozen params, and maps each one to its entry arg with
`leaf_arg`. That walks the entry block's arguments and their leaf counts,
once per clone load. The result is fixed for the whole `frozen_args` call,
so it is now computed once there.

## Measured and dropped: a memo of intermediate chain values

`ptr_base_memo` memoizes only the value a walk starts from. I tried also
memoizing every value a walk passed after its last load step. Those steps
read only the IR, so each such value gets its base and its remaining
offset, plus the largest running offset, so a later hit can prove that no
running sum would overflow. It was exact (objects identical), but polars_core
insn:u did not move: 1873.11G / 1873.26G off, 1873.35G / 1873.11G on. The
clone loads' address chains share no tails worth caching.

## Result

Objects byte-identical: regex-syntax (`1676e8ff25330a9c`), regex-automata
(`4fe8e400d6d16010`) and syn (`c3c559715055fdf2`) on macOS, and
polars_core (`e40676971c25c35e`) on Linux, in every run.

| polars_core insn:u | run 1 | run 2 |
|---|---|---|
| both off | 1875.15G* | 1874.97G |
| `MOVEKIND=1` | 1862.23G | 1861.84G |
| `MOVEKIND=1 FROZENLA=1` | 1860.38G | 1860.71G |

\* That first baseline ran next to a cargo build, which perturbs insn:u
(worker threads spin). The second baseline ran on a quiet host, and the two
agree.

`MOVEKIND` is -13.0G (-0.70%) and `FROZENLA` another -1.5G (-0.08%). syn
moves -0.24G (-0.15%) with both. Both knobs were gated on together.

## What is left in `inline_call_impl`

This is a profile with both knobs on (line tables, frame pointers, polars_core
1896.0G). `inline_call_impl` is 59.9G inclusive, down from 73.2G.

| frame | G |
|---|---|
| `ptr_base_memo` (`frozen_args`) | 13.07 |
| `clone_blocks_into_pairs` (`clone_op_shell_buf` self 3.57: allocating the ops) | 12.88 |
| self | 9.79 |
| `drop_val` closure (mostly `region_nn_op`, which keys any value kind) | 2.38 |
| `IrMapping::map_value` (the move path's identity map included) | 2.15 |
| `IrMapping::lookup_block` | 1.75 |
| `ColSet<Op>::remove` (`invariant`) | 1.27 |

By source line, the self time is the inlined `move_blocks_into` (4.62G)
and the inlined `frozen_args` (2.66G).

`invariant` is not gated by kind: `set_invariant_load` keys whatever op
defines the value our `load` returned, which need not be a `LoadOp`.

`ptr_base_memo`'s memo lasts for one clone. A memo that outlives a clone
would have to be keyed by the callee: a chain that stays inside the callee
body walks the same way in every clone of it. Proving that is not easy. The
clone's entry block has preds the callee's entry lacks, and nested clone
entries carry `region_frozen` records. That is the next candidate if this
territory is revisited.
