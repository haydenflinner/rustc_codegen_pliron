# 2026-12-22: wasm edge copies, dead values, and the size chapter's close

This follows `2026-12-22-wasm-waste.md`, which left "phi/edge-copy
traffic" as the last large waste genus. It covers three things:

1. what the copies are;
2. what landed: `PLIRON_WDCE` and `PLIRON_WIVREBASE`, both waffle;
3. the final accounting of the wasm size gap, split into waste and
   tradeoff.

Starting point: wasm bench 102,102 B (LLVM 98,561 B), `tests/wasm/real.sh`
165,162 B (LLVM 141,321 B).

| step | bench B | real.sh B | timing |
|---|---:|---:|---|
| default (`2fd00481`) | 102,102 | 165,162 | |
| `PLIRON_WDCE=1` | 101,461 (-641) | 163,556 (-1,606) | |
| + `PLIRON_WIVREBASE=1` | **101,422 (-680)** | **163,459 (-1,703)** | bench geomean 0.893 -> 0.894 (all kernels inside their ranges); real.sh 4 interleaved rounds 1.174 -> 1.179, sha256 alone 3.28 vs 3.30 ms over six runs, 0 mismatches |

That is `1.029x` LLVM's size on bench (was `1.036x`) and `1.157x` on real.sh
(was `1.169x`). `gate.py --full` passed with both knobs on (162 jobs), and again at
the new defaults. Both are default on since this note (waffle reads them
as on unless `=0`); the default module is byte-identical to the measured
variant.

## 1. What the copies are

### `set; set` chains are parallel copies

The 899 back-to-back `local.set`s (LLVM 0) are not a separate waste.
Waffle emits an edge's transfer as a parallel copy: it pushes every
argument, then pops them into the parameters in reverse
(`local.get 14; local.get 9; local.set 14; local.set 1`). A sequential copy
(`get 14; set 1; get 9; set 14`) is the same size. LLVM never needs the
pushed form, because its copies are already sequential. So the bytes are in
the moves, not in the chain shape. Identity elements inside a parallel copy
(`get 13 ... set 13`, after coalescing gave both sides one local) are 7 in
the whole module.

### Moves by edge kind

A stack simulation over the module classifies every `local.set` whose
value is a plain `local.get` of another local. Counts for real.sh at the
start of this round, ours vs LLVM:

| move ahead of | ours | LLVM |
|---|---:|---:|
| `br` to a block (a forward join) | 297 | 96 |
| `br`/`br_if` to a loop (back edge) | 246 | 51 |
| falling into a `loop` (loop entry) | 217 | 76 |
| falling into an `end` | 155 | 51 |
| `br` to a block that ends in `unreachable` (shared panic block) | 128 | 6 |
| total | 1,069 | 331 |

These counts are almost unchanged with `PLIRON_JUMPTHREAD=0` (1,055) or
`PLIRON_PUNROLL=0`. So they are not a code-duplication tradeoff.

### Why `PLIRON_WCOAL_VAL` leaves them

Waffle's coalescer reports its refusals through `PLIRON_WASM_COALSTATS`.
On a real.sh build (every function compiled, std included), it saw 13,902
edge transfers in different locals and merged 11,858. Of the 2,044 left:

- 2,010 are `direct`: the argument's and the parameter's own live ranges
  overlap;
- 34 have no candidate;
- 0 are third-value conflicts.

This is not the earlier case, where 11,586 of 11,748 conflicts came only
through packed locals. The value-level coalescer already takes all of
those.

A temporary classifier (removed again) printed the shape of each
`direct` refusal, and small function bodies with it:

- **Forward edges, argument live past the branch (about 1,100).** The
  argument is read again after the join, while the parameter takes other
  values on other edges. One example is `v31 = v1 + v3`: it initializes a
  loop counter and is passed to an indirect call after the loop. In
  another, the entry parameter `v1` flows into a join that also receives
  `v19` and `v22`, and `v1` is read later. Every register assignment needs
  a copy here.
- **Back edges (about 700).** The induction-variable overlap: `a = p + K`
  goes around the back edge while `p` is still read below the step.
  `block7(v8)`: `v59 = v8 - 1; ...; v72 = v8 - 5; br_if (v0 != v72)
  block7(v59)`. LLVM's loop strength reduction writes such reads in
  terms of the stepped value.
- **Into shared panic blocks.** Bounds-check exits copy their operands
  into the parameters of one panic block (`local.get 9; i32.const -4;
  local.set 7; local.set 10; br 3`). LLVM calls the panic at each site.
  Per site, sharing costs about what the separate call does (two sets and
  a `br`, against `global.get; call; unreachable`), so this is not a
  byte win.

## 2. What landed

### `PLIRON_WDCE`: dead pure values

Looking for the copies turned up a different waste first. 140 locals were
written and overwritten with no read in between; LLVM has 0. Example:
`local.get 5; i32.const 40; i32.add; local.set 8; local.get 5;
i32.load offset=44; local.set 8`.

The emitter's `waddr` folds `p + k` into a load's offset and leaves the
add in place. Waffle had no dead code elimination at all. Its backend
emits every instruction of a block, so an unused pure value got a local
and a `local.set`.

`waffle::passes::dce` removes pure operators with no uses before trees
and locals are computed:

- one use count over instructions and terminators (aliases and
  `PickOutput` count against the operator they name);
- a worklist that removes each unused pure operator and decrements its
  operands' counts.

This removes the 140 overwritten writes, and more dead values whose
local was simply never read again. real.sh: -1,606 B, `local.set` of
computed values 2,831 -> 2,618.

The first version called `ValueDef::visit_uses` on every instruction. That
panics on a `ValueDef::None` entry, which other waffle code tolerates. A
`PLIRON_JUMPTHREAD=0` real.sh build stubbed proc_macro's `span_parent`,
and `PLIRON_WASM_STUB_FATAL` made that fatal. The pass now reads operands
of operators only.

Test: `vendor/waffle/tests/wcoal_edge.rs` `dce_random_cfgs`. Results
are equal on 800 random CFGs, and the total goes 325,642 -> 310,640 B.
11 bodies come out a few bytes larger, from the allocator's packing, so
the test asserts the total.

### `PLIRON_WIVREBASE`: reads of a loop parameter below its step

This is the exact, zero-cost part of the back-edge class. For a back edge
passing `a = p + K` into `p`, every use of `p` that `a`'s definition
dominates is rewritten, when all of those uses are one of:

| use | rewritten to |
|---|---|
| `p + C`, `C + p` | `a + (C - K)` |
| `p - C` | `a + (-C - K)` |
| `p == C` | `a == C + K` |
| `p != C` | `a != C + K` |

Any other use refuses the pair: a terminator passing `p`, an ordered
compare, an address (the offset add does not wrap, so `p + o` is not
`a + (o - K)` when `a` wrapped), or `x - p`.

On real.sh only 260 step-shaped pairs exist in all compiled code, and
most are refused:

- 68 because an edge passes `p`;
- 62 because of `x - p`;
- 31 because of `p < end`.

Rebasing those would cost an op, so it would trade bytes for bytes.
Result: real.sh -97 B, bench -39 B, back-edge moves 246 -> 239.

Test: `iv_rebase_random_cfgs`. The random-CFG generator has an `iv` mode
in which every read of a fuel parameter is rebaseable, above and below
the step and, with `cross`, from other blocks. Each body is compiled
with and without the pass, under `WBACKBRIF`+`WCOAL_VAL` and with all
coalescing off. Two planted bugs fail it:

- a wrong constant (`C + K`);
- a reversed dominance test (the second version of the test; in the
  first, the generator's reads above the step were never rebaseable, so
  the planted bug only changed size).

### Not done, and why

- **Stronger coalescing (a).** No refused pair is a false conflict: the
  2,010 are real overlaps, and value-number interference would not merge
  them, because the values differ on other paths. One exception: an
  argument that equals the parameter on *every* edge is a redundant
  parameter, which `basic_opt` already removes.
- **Copy propagation (b).** For the overlapping pairs this is the same
  question. Rewriting the reads (LSR-style) beyond the zero-cost forms
  adds an op for each op it saves.
- **Emission-time elision of `set; set` chains (c).** No bytes: a
  parallel copy and a sequential one are the same size.

What would remove the forward-join and loop-entry copies is fewer or
different phis upstream, not a better assignment.

## 3. The wasm size chapter: final accounting

real.sh at the new defaults: pliron 163,459 B, 60,656 code ops; LLVM
141,321 B, 48,732 ops. The genus composites were rebuilt on this tree,
with the same method as `2026-12-22-wasm-op-genus.md`:

| build | bytes | ops | excess ops |
|---|---:|---:|---:|
| default | 163,459 | 60,656 | +11,924 |
| duplicators off (`PUNROLL, JUMPTHREAD, UNSWITCH, PEEL, UNROLL =0`) | 156,526 | 56,831 | +8,099 |
| + `INLINE_WASM_LEAF=0` | 153,070 | 53,868 | +5,136 |

| genus | ops | bytes | kind | what |
|---|---:|---:|---|---|
| A. code copies | 3,825 | 6,933 | **tradeoff** | jump threading and unrolling; bench geomean 0.895 -> 0.999 without jump threading (op-genus note §4) |
| B. inliner beyond LLVM | 2,963 | 3,456 | **tradeoff** | `INLINE_WASM_LEAF`, mostly `Big32x40::mul_pow2` (strwork) |
| C. residual locals: edge moves | ~1,060 | | structural, not waste | 530 more moves than LLVM, all real overlaps (§1): forward joins 245 vs 96, back edges 210 vs 51, loop entry 202 vs 76, panic joins 54 vs 6 |
| C. residual locals: other | ~2,370 | | structural | values live across control: sets read later (`3+ defs` locals +2,072 ops) |
| D. residual control | 1,487 | | structural | `br` before `end` is join layout, not dead jumps (`2026-12-22-wasm-waste.md`); reordering the joins saves 21 B (`2026-12-22-wasm-join-layout.md`): the excess is the number of joins, not their order |
| E. residual memory | 468 | | | shadow-stack frames and slot traffic |
| F. residual ext/wrap | 212 | | | narrow-type masks |
| const, compute | -395 | | parity | ours fewer |
| call | +13 | | | |

The residual is 5,136 ops (153,070 B, 1.083x LLVM) where it was 6,769.

The waste this arc removed, all default on with timing unchanged:

| knob | real.sh B |
|---|---:|
| `PUNROLL_FNMAX_WASM` | -2,629 |
| `WASM_DIV32` | -795 |
| `WASM_IFARM` | -425 |
| `WTREE_EFFECT` | -343 |
| `WDCE` | -1,606 |
| `WIVREBASE` | -97 |

From 169,352 B to 163,459 B (1.198x -> 1.157x); bench 104,543 -> 101,422 B
(1.061x -> 1.029x).

What is left without trading speed is small:

- 7 identity copies (LLVM 3);
- 12 locals set and never read, and 4 overwritten before a read: values
  with effects whose result nobody uses.

Everything above them is either a measured speed tradeoff (A, B, D) or
real dataflow that LLVM's IR shapes differently (C).
