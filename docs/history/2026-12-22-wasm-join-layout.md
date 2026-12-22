# 2026-12-22: wasm join layout (`br` before `end`), measured and dropped

The genus table of `2026-12-22-wasm-edge-copies.md` left real.sh's
control excess (1,487 ops) as "join layout": 974 `br; end` pairs, none of
them to the fallthrough (LLVM's module has 560). This note tries one
placement variant on stackify and drops it: outcome (c), no change.

## How a `br` before `end` arises

Waffle's stackify ("Beyond Relooper") gives each merge child of a
dominator-tree node a `block`, outermost first by descending RPO. The
node's own code comes first, then the merges' code from the innermost out,
then whatever follows the node. Every piece ends in an explicit transfer
(`br`, `return`, `unreachable`, a `br_table`'s wrappers), and
`thread_branches` (`PLIRON_WTHREAD`) drops a `br` that lands where the
code falls anyway. So a `br` survives before an `end` exactly when the
piece's target is not the piece emitted next. The only freedom is the
order of the merge children (any order where a merge that reaches a
sibling sits inside it) and the order of a `br_table`'s edge wrappers.

## The variant: `PLIRON_WJOINPLACE` (not committed)

Stackify threads a "follow" block through `DomSubtree`/`NodeWithin`/
`DoBranch` (the block control reaches by falling off the code being
emitted). Then:

- `=1`: the outermost merge slot goes to a merge that is one block ending
  in `br follow` (such a block reaches no sibling, so any slot is valid),
  and the `br_table` wrapper whose target is the follow goes outermost.
- `=2`: also a chain rule: a one-block merge ending in `br s`, `s` a
  sibling further out, moves to just inside `s` when no sibling between
  them reaches it (an O(1) dominance test over dominator-tree preorder
  intervals) and no one-block merge right inside it already falls into it.

Census of merge children in sibling sets during the real.sh build (std
included), by the merge block's terminator:

| class | count |
|---|---:|
| `brif` (a subtree, tail not known locally) | 5,921 |
| `return` | 2,928 |
| `br` to a block that is neither a sibling nor the follow | 1,721 |
| `br` to the sibling emitted next (falls already) | 1,067 |
| `unreachable` | 1,022 |
| `br` to a sibling further out | 690 |
| `br` to the follow, already outermost | 579 |
| `br` to the follow, not outermost (`=1`'s target) | 87 |
| `br_table` | 79 |

| build | bench B | real.sh B |
|---|---:|---:|
| default | 101,422 | 163,459 |
| `WJOINPLACE=1` | 101,422 | 163,438 |
| `WJOINPLACE=2` | 101,442 | 163,452 |

`=1` is byte-identical on the bench module (so its timing is identical by
construction) and -21 B on real.sh (0.013%). The chain rule is a wash or
worse: a sibling further out is contested. Moving a piece next to its
target breaks the adjacency of the piece that fell into its old slot or
into the target. Several pieces want to fall into the same join and only
one can, which is LLVM's limit too. Dropped (outcome c); the diff is not
kept.

What the excess over LLVM is, then, is not the order of pieces but their
number: more joins (forwarding edge blocks, the `br_table` wrappers, the
if-chains of decoded UTF-8 widths that LLVM turns into selects) each cost
one `br` that no order can save. Reducing them is CFG work upstream of
stackify (tail-duplicating tiny joins, more selects), which trades with
speed as genus A does. The wasm size chapter closes here: bench 101,422 B
(1.029x), real.sh 163,459 B (1.157x).
