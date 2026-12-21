# 2026-12-21 — native `parse_only` attributed and fixed; chars_alpha notes

Task: native runtime-kernel regressions from
`2026-12-21-morning-runtime-verification.md`: `parse_only` 1.121x LLVM
(the largest native gap; wasm 1.010x), `chars_alpha` 1.127x,
`chars_mixed` 1.047x, wasm `strwork` +5.9..9.9%.

Machine: macOS aarch64 on battery with Low Power Mode on, load 20..70 (other
agents). Cycle counts move several percent between runs here; instruction
counts are the primary number. Kernel counts are per op from
`/usr/bin/time -l` on the bench binary (`(I(2N) - I(N)) / N`); held-out
programs use exact callgrind counts (`harness/placement.py heldout`, 1
copy).

## parse_only: what the gap was

The kernel parses `["1234", "567", "89", "12345678", "42"][i % 5]` as
`u32`. core's `u32::from_str_radix` takes an unchecked digit loop
`while let [c, rest @ ..] = digits` when `digits.len() <= 8` (no overflow
is possible).

Per 100M iterations:

| build | instructions | cycles |
|---|---|---|
| LLVM | 5340M | ~950M |
| pliron (default before the fix) | 5841M (1.094x) | ~1070M (1.128x) |

Two mechanisms:

1. **The exit test costs a `sub` per digit.** `cparm` (`ifconv2::cparm` →
   `clifpeep::webmerge`) merges the loop's lockstep `len` and `ptr` params
   into one, so the end test becomes `(p + 1 - p0) != len0`. That is one
   extra `sub` per digit, about 3.8 instructions per iteration on these
   words.
2. **LLVM fully unrolls the digit loop using its upper bound.**
   `-unroll-max-upperbound` (default 8) turns the `len <= 8` guard into a
   trip bound and LLVM emits eight straight-line copies. Evidence: LLVM
   built with `-C llvm-args=-unroll-max-upperbound=0` runs its own repro
   at 5578M instructions and ~1160M cycles (from 5357M and ~960M), which
   is slower than us. Our `unroll`/`bunroll` needed a constant trip count
   (a constant start and a constant bound) and never took it.

Smaller leftovers, not addressed: a duplicated `cmp w, #0x2b` / `csel` in
the sign handling, `mov w, #10` rematerialized per word, and a
`mov w6, wzr` plus a first `madd` that LLVM folds.

## Fix (default on since this change; each has an `=0` off switch)

- `PLIRON_CMPCANCEL_SUB` (`cmpcancel::sub_inv`): inside a loop,
  `(p - a) == b` (or `(a - p) == b`) with `a` and `b` loop-invariant and the
  subtraction used only by the test becomes `p == a + b` (`p == a - b`).
  The invariant is built at the end of the header's immediate dominator.
  One cfg/domtree/loop analysis per call; the work is linear in the
  instructions.
- `PLIRON_BUNROLL_UB` (`bunroll::fact_iters`): when a loop has no constant
  trip count, look for a header param stepped by -1 on every back edge
  whose exit test (in a block that dominates every latch, one side in
  the loop and one side out) is `x >= lo` after normalization
  (`uge c`, `ugt c`, `ne 0`, with the complement when the loop side is
  the else side). `x` is the param plus a constant offset `off >= 0` (a
  negative offset could wrap). Every entry edge must carry an unsigned
  upper bound `U` on the param's entry value (`jumpthread::facts_at` plus
  the entry `brif` itself). Then the loop runs at most
  `U + off - lo + 1` times; up to 12 visits are unrolled. The clone of
  the test in the last copy becomes a jump to the exit, so the original
  loop (the tail) is left unreachable for the later cleanups to drop.

Tests: `pliron-clif-opt/tests/parse_digits.rs`, 7 tests:

- the end-pointer rewrite and its reversed form;
- an isub with another use stays;
- a bound that changes inside the loop stays;
- the fact-bounded unroll, with a domtree check that the original header
  is unreachable;
- no fact, no unroll;
- the 12-visit cap;
- a negative offset is refused.

Each test runs the interpreter differential oracle (`diffcheck`, at least
128 of 256 trials compared).

## Results

`parse_only`, bench binary, per 100M iterations:

| knobs | instructions | vs LLVM | cycles vs LLVM |
|---|---|---|---|
| none (old default) | 5841M | 1.094x | ~1.13x |
| `CMPCANCEL_SUB` | 5461M | 1.023x | ~1.06x |
| both | **4940M** | **0.925x** | **~0.885x** (840..852M cycles) |

`__text` of the kernel binary: 644,272 → 644,592 B (+320 B).

All kernels (`harness/placement.py kernels`, 1 copy, both knobs, a build
from before the tail removal):

- `parse_only` -15.07% instructions, -21.85% cycles.
- `strwork` -4.54% instructions. With the final code it is 197.39M →
  191.07M per op, -3.2% (LLVM 193.71M).
- Every other kernel is within ±0.1% instructions.
- `fib` +4.7% and `varint` +2.7% cycles moved with unchanged
  instructions. A disassembly diff shows only `parse_only`'s closure and
  `strwork`'s `Bencher::iter` changed, so those moves are placement.

Held-out programs, exact callgrind counts, 1 copy, measured before the
tail removal: every program within ±0.01% for each knob alone and for
both. macOS `__text` with `BUNROLL_UB`:

- regex +1,408 B (regex_syntax's `parse_hex`/`parse_decimal`/`parse_octal`,
  which are `from_str_radix` loops);
- compression +64 B;
- the rest identical.

The tail removal makes each unrolled loop smaller than in that
measurement.

## wasm

The wasm kernel module is byte-identical with both knobs (110,701 B, same
md5). bunroll does apply on wasm. In the `pow.rs` repro, `fact bound
iters=9` and `plan iters=9`; the bench build has four such plans. But on
wasm the default pipeline's `punroll` takes the same loop, and the later
steps make the two paths' final CLIF differ only in alias lines and
constant order.

One trap from the investigation: a trace that showed bunroll seeing only
one loop was my own `PLIRON_OPT_FNS='~pow3run'` filter. The filter kept
`from_str_radix` out of the selected function, so the digit loop was not
inlined into it.

wasm `parse_only` (1.010x) and wasm `strwork` are not changed by this
work.

## chars_alpha / chars_mixed (not fixed)

`chars_alpha` native: we run **36.68M** instructions per op against
LLVM's 41.10M (0.89x), but 5.96M cycles against 5.43M (1.10x). The gap
is IPC (placement or the front end), not work. A next step is
`harness/placement.py kernels chars_alpha --copies 8`, to see whether
the cycle gap stays inside the phase spread before reading anything into
the code. `chars_mixed` (1.047x) was not looked at.

## Open

- Whether `BUNROLL_UB` should also take loops that count up toward a
  fact-bounded limit (`i < n`, `n <= K`). Only the count-down form is
  implemented; from_str_radix's slice pattern needs no more.
- quick.py did not run: it refuses with less than 15 GB free, and the
  disk had 10 GB, almost all of it in other worktrees' build directories.
  The gate ran on the flipped tree instead.
