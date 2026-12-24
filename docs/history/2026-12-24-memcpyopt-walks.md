# 2026-12-24: memcpyopt's per-candidate walks (`PLIRON_MEMCPYOPT_WALKMEMO`)

The refreshed polars_core census named memcpyopt's two per-candidate walks
the largest exact-item target: `try_forward_sret` 32.3G and `srcfwd_one`
21.6G of 1924.3G (`perf record -c 1000000`, Linux x86-64, fp backend at
b0a962c2).

## What they cost

`try_forward_sret` (32.3G inclusive):

| frame | G |
|---|---|
| `base_touches_in` (`base_walk` 8.42: the `dst` use cone, built per candidate) | 9.5 |
| `dst_reader_scan` (4.46 self) | 7.33 |
| `Dom::new` (lazy, once per function) | 2.15 |
| `inc_of` | 1.87 |
| writers-dominate `.all` | 1.65 |
| `tmp_flow` | 1.41 |
| `pathwin_ok_for` | 1.07 |

`srcfwd_one` (21.6G inclusive):

| frame | G |
|---|---|
| `reached_after` (5.28 the precise per-writer walks, 4.05 the `hit` walk) | 10.48 |
| `may_write_nonlocal`, a whole-function scan per captured candidate | 3.5 |
| `op_dominates .all` (`Dom::new` 2.29) | 2.63 |
| `src_touches` | 1.55 |

## What is per function, not per candidate

Every mutation in both functions happens on their success path, right
before they return `true`. Between two successes the IR is unchanged, so:

- `base_walk(dbase, size)` of a destination is the same for every candidate
  copying into that destination: memoized per `(dbase, size)`.
- the list of ops `may_write_nonlocal` accepts is a property of the
  function: built once.
- `reached_after` is monotone reachability: a walk from several writers
  returns the union of the single-writer walks, and scans a subset-union of
  their ops. The precise `PLIRON_SRCFWD_RANGES` path called it once per
  writer in `hit` (up to 32); writers with the same range now share one
  walk. If the shared walk runs out of budget, the per-writer walks run
  as before, so a budget bail is the same bail.

The memo is cleared whenever either function returns `true`, and at the
start of each `run_srcfwd` round.

## Result

Objects byte-identical: regex-syntax, regex-automata and syn (macOS) and
polars_core (Linux, hash `e40676971c25c35e` in all four runs).

| polars_core insn:u | run 1 | run 2 |
|---|---|---|
| `WALKMEMO=0` | 1872.97G | 1873.34G |
| `WALKMEMO=1` | 1868.51G | 1869.06G |

That is -4.4G (-0.23%). syn moves -0.01G: memcpyopt barely runs there. The
gate passed with the knob on.

The walks were 54G, and most of that is still candidate-specific:
`dst_reader_scan` follows the candidate's own temp and reads, and the `hit`
walk starts from the candidate's copies. What is left would need a
block-level summary of the nonlocal writers, shared across candidates.
