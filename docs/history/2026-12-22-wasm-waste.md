# 2026-12-22: wasm byte waste — i32 divisions, empty `if` arms, effectful tree sinks

This is the follow-up to `2026-12-22-wasm-op-genus.md`. It works on the parts of
the size gap that cost no speed:

1. single-use values in locals;
2. `if`/`else` emission waste and `br` before `end`;
3. the egraph's unconditional i32 magic division on wasm.

The copies (jump threading, punroll) and the inliner's `WASM_LEAF` waiver
were left alone: they buy measured speed.

Starting point: wasm bench 103,048 B (LLVM 98,561 B), `tests/wasm/real.sh`
166,723 B (LLVM 141,321 B).

| step | bench B | real.sh B | timing |
|---|---:|---:|---|
| default (`ec647307`) | 103,048 | 166,723 | |
| `PLIRON_WASM_DIV32=1` | 102,707 (-341) | 165,928 (-795) | within noise |
| `PLIRON_WASM_IFARM=1` | 102,721 (-327) | 166,298 (-425) | within noise |
| both | 102,381 (-667) | 165,505 (-1,218) | bench geomean 0.905 -> 0.893 (one run), real.sh 6-round medians 1.177 -> 1.175 |
| both + `PLIRON_WTREE_EFFECT=1` | **102,102 (-946)** | **165,162 (-1,561)** | bench 0.894 -> 0.893, real.sh 4 interleaved rounds 1.176 -> 1.171, 0 mismatches |

All three are default on since this note (`DEFAULT_ON`; the waffle
knob reads itself as on unless `=0`). The default module is
byte-identical to the measured variant, and `=0` on all three gives back
103,048 B. With all three on, bench is `1.036x` LLVM's size (was `1.046x`) and real.sh
is `1.169x` (was `1.180x`). `harness/gate.py --full` passed with the
knobs on: 162 jobs for DIV32+IFARM, and again with WTREE_EFFECT added.

## 1. i32 division by a constant (`PLIRON_WASM_DIV32`)

The egraph's six `apply_div_const_magic_u32`/`_s32` rules
(`arithmetic.isle`) fired on every target. `divconst` expanded the same
divisions before the egraph ran. This is the same genus as
`PLIRON_WASM_DIV64` (2026-12-21). The i32 expansion is smaller than the
i64 one: about ten ops (`i64.extend_i32_u; i64.const M; i64.mul; i64.const
32; i64.shr_u; i32.wrap_i64` plus the shift and the remainder's multiply
and subtract), not 30+. `i32.div_u` is one op. V8's TurboFan also reduces
a division by a constant to the multiply itself, so the kept division
costs no speed.

Under the knob, on wasm only:

- The pipeline sets a per-thread flag (`cranelift_codegen::pliron_set_div32_keep`).
  While it is set, the six egraph rules do not fire.
- `divconst` keeps 32-bit and narrower divisions and remainders by
  constants that are not powers of two.
- `divconst` still narrows a bounded i64 division. It emits
  `uextend(udiv.i32(ireduce x, d))` instead of the expansion.

The first bench build was **+63 B** in `k_iterw`. The cause was
`divchk`, which rewrites `x % 3 != 0` as a multiply-inverse test. That
left the `srem` dead. A kept `srem` counts as trapping, so nothing
deleted it, and punroll copied it eight times. Two fixes:

- `divconst` deletes a kept division whose result is unused (one scan for
  used values, only when the flag is set).
- `jumpthread::removable` accepts `sdiv`/`srem` by a constant that is not
  0 or -1. It already accepted unsigned ones. The default module is
  byte-identical with this change.

Shapes on real.sh: magic-division `ext;const;i64.mul` 33 -> 0,
`i64 >>32; wrap` 51 -> 23, `i32.wrap_i64` 296 -> 258,
`i64.extend_i32_u` 180 -> 144. Division ops are 43 -> 91; LLVM has 57.

Bench timing alone: every kernel within noise. `parse_only` went from
+2.9% to -2.8% against LLVM, inside its bimodal range. Tests are in
`pliron-clif-opt/tests/wasm_div32.rs`:

- `divconst` keeps them on wasm (a differential check against the
  interpreter);
- narrows a bounded i64 one;
- the egraph keeps them when asked;
- a dead kept division is deleted.

The first three fail with the gates removed.

## 2. Control-flow emission waste (`PLIRON_WASM_IFARM`)

The shapes are made when waffle emits the stackify tree:

- `i32.const 0; i32.ne` ahead of an `if`, from CLIF's `icmp ne x, 0` on a
  value that is already a boolean;
- `if ... else end` with an empty else;
- `if (empty) else X end`.

They survive wpeep, which already canonicalizes `const 0; eq` to `eqz`.
So the generalizing fix is in wpeep, next to that rule. A new round
(`wpeep_elide::ifarm_round`) does the following:

- deletes `i32.const 0; i32.ne` and `eqz; eqz` directly ahead of a
  consumer that only tests for non-zero (`if`, `br_if`, `select`);
- deletes the `else` of a void `if` whose else arm is empty;
- when the then arm is empty, deletes the `else` and inverts the
  condition. An `eqz` producer is dropped. An integer compare is
  inverted (`invert_icmp`: i32/i64 compares only, since float compares
  are not negatable under NaN). Any other producer keeps the shape.

The round respects anchors. It is followed by the well-formedness check;
a failed check reverts the round (panics under `PLIRON_WASM_AUDIT=panic`).
real.sh: `const 0; ne/eq` 139 -> 60. Unit tests are in `pliron-wasm/src/lib.rs`
(`ifarm_*`); each also checks that the shape is present with the round off.

**`br` before `end` is not waste.** None of real.sh's 974 `br; end` pairs
target the fallthrough: `PLIRON_WTHREAD` already removed those. The rest
jump over code:

| shape | ours | LLVM |
|---|---:|---:|
| `br` to a block's end from inside a block | 455 | 229 |
| `br 1` to the next enclosing block | 281 | 266 |
| out of an `if`/`else` | 73 | |
| block -> loop | 70 | |
| loop -> block | 63 | |

The excess comes from layout and join structure (which arm falls
through, how many blocks a join needs), not from a missing peephole. A
fix would be a block-placement change in stackify, with speed exposure.
It was not attempted in this round.

## 3. Single-use values in locals (`PLIRON_WTREE_EFFECT`)

The genus table's "backend locals" share (+3,994 ops) is mostly not
single-use values. Adjacent `local.set x; local.get x` pairs are 0 in
ours and 1 in LLVM's: treeify already sinks single-use pure values and
loads (`PLIRON_WTREELOAD`), and wpeep turns `set; get` into `tee`.
`local.set` sites on real.sh by the local's shape (ours vs LLVM):

- **multi-def** locals, next op another `local.set`: **899 vs 0**. These
  are parallel copies: waffle pushes every edge argument, then sets the
  parameters in reverse.
- multi-def, next op `local.get`: 1,689 vs 1,029.
- multi-def, next op control: 1,659 vs 1,109.
- single-def single-get locals: about 140 vs 66, almost all with their
  use more than ten ops away.

So the excess is phi/edge-copy traffic and the freelist packing of many
values into one local. That is localify's and the coalescer's ground
(`PLIRON_WCOAL_VAL`), not emission hygiene. A sequentialized parallel
copy is the same size as a pushed one, so the 899 cost bytes only where
coalescing could remove the move entirely.

What emission still left was impure single-use values. treeify only lets
pure ops and loads sit in a consumer's tree, so a call whose result the
next op used took a `local.set` and a `local.get`. Under
`PLIRON_WTREE_EFFECT=1`, any single-result op may be owned. The
validation already checked loads: a load may move past pure ops and
other loads. It now checks every impure value, which may move past pure
ops only. One more case was needed. The root of `return (call h) - d` is
the `isub`, which is rematerialized at its one use (the `return`).
Validation treated every remat as "emitted at each use" and dropped the
call from the tree. A remat used once as an argument of the block's own
`return` or `br` runs once, at the end of the block, so that is now its
position. `br_if`/`br_table` arguments stay excluded.

Result: -279 B on bench and -343 B on real.sh on top of the two knobs
above; timing within noise. Test: `vendor/waffle/tests/tree_effect.rs`.
It runs a call, then a load, then a call that writes memory, so the
load must not move; it checks reference results with the knob on and
off, and fails without the end-of-block rule (130 >= 130 B). The waffle
suite (random-CFG differential tests included) passes with the knob on
and off.
