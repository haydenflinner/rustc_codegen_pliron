# eqbug: the select folds the mid-pipeline egraph hid (2026-12-21)

`eqbug` (native, aarch64) was 1.158x to 1.201x LLVM on the last parity
cards. The coordinator's guess was a size/speed knob from the SIZ work. It
is not one: the cause is the mid-pipeline egraph's default flip of
2026-11-0x (`31d01f58`), which hid a fold that had been measured and made
the default for this kernel.

## Standalone first

`bench/benches/eqbug.rs` as `main.rs` calling `run()` 3000 times,
`-O -Ccodegen-units=1`, stock rustc against the release dylib:

| | ms/run | instructions | cycles |
|---|---|---|---|
| LLVM | 0.0797 | 7.366G | 0.871G |
| pliron | 0.0970 | 6.917G | 1.054G |

So we already retire **fewer** instructions than LLVM (46.1 against 49.1 a
trip), but LLVM runs at 8.4 IPC and we run at 6.6. The kernel is
ALU-port bound, and LLVM issues 11 of its 49 as loads/stores, which run on
otherwise idle ports (its `black_box` is a stack round trip).

## Where the extra ALU work and the long chain came from

The loop's accumulator chain was `add, add, add, add #4, csel`: five
dependent ops a trip, against LLVM's two adds. fu8's `if x+250 == 7 { a += 4
}` ends in a merge block `acc + p`. `jumpthread` copies that block into both
predecessors, and its nested `ifconv` builds `select c, acc + (a + 4), acc +
a`. The `SELCHAIN` step (default since `5ae7b885`, written for exactly this)
folds that to `acc + select c, a + 4, a` (LLVM's `foldSelectOpOp`). But it
runs late, after `mergechain`. Since `31d01f58` the mid-pipeline egraph runs
first, reassociates `acc + (a + 4)` to `(acc + a) + 4` and shares `acc + a`.
The select is then `select c, s + 4, s` with `s` used twice, and nothing
matches. The same egraph turns the `select c, 1, 0` arms of `sel_eqchain`'s
nested selects into `uextend (icmp ..)`, so that fold stops matching too:
each `if x+3==k {a+=1} if x-5!=k {a+=2}` paid `cset; add` where LLVM has one
`cinc`.

`bench/history.tsv` agrees: 1.069 on 2026-11-04 (`c3680c5`), 1.194 on
2026-11-07 (`862ce3a`). `PLIRON_EGRAPH=0` on today's build gives 6.315G
instructions and 0.0886 ms, the same as the two knobs below.

## The fix, two knobs in `clifpeep` (default on)

- **`PLIRON_SELCHAIN_EARLY=1`**: the `select c, (x + a), (x + b)` → `x +
  select c, a, b` fold runs in the early `clifpeep` sweep, between
  jumpthread and the first egraph.
- **`PLIRON_SELEQ_EXT=1`**: `sel_eqchain` also decides an arm that is the
  compare itself as a value (`uextend (icmp ..)` or the bare `icmp`): where
  `x - 5 == k`, `zext(x + 3 == k)` is 0. `selchain` also turns a single-use
  `uextend(b) + K` into `select b, K+1, K`, which aarch64 already lowers to
  one `csinc`.

Standalone (ms/run, three interleaved rounds; instructions; cycles):

| | ms/run | instructions | cycles |
|---|---|---|---|
| default | 0.0964-0.0993 | 6.916G | 1.056G |
| `SELCHAIN_EARLY` | 0.0946-0.0958 | 6.915G | 1.033G |
| `SELEQ_EXT` | 0.0909-0.0913 | 6.315G | 0.994G |
| both | 0.0883-0.0885 | 6.315G | 0.964G |
| both + `REASSOC` | 0.0880-0.0885 | 6.315G | 0.963G |
| LLVM | 0.0794-0.0805 | 7.365G | 0.867G |

`bench/run.sh eqbug` (benchstat, n=6): **+17.46% -> +11.39%** against LLVM.
`harness/placement.py kernels all --copies 2`: eqbug -8.70% instructions,
-6.82% cycles. Every other kernel is within 0.06% instructions except
strwork, -1.46% with a copy spread of -0.03..-2.90%. Only eqbug's code
changes: of 1,481 functions in the kernels binary, `main::{closure#3}` is
the only one whose length changes (196 -> 192); 14 others differ only in
addresses. The cycle verdicts on unchanged code (varint_postcard +2.6%,
chars_mixed +1.0% for both; sortw +2.0% for `SELEQ_EXT` alone) are
placement.

wasm32 (`harness/v8/variant.sh`, node `bench/wasm/run.mjs`, one run,
against LLVM): eqbug **+18.3% -> +3.5%**, module 110,563 -> 110,532 B,
geomean 0.898 -> 0.889; the other kernels within their run-to-run noise
(chars_mixed and fib swing several percent between runs either way).

Corpora (`clif-check codegen --vcode`, knob against default):

| corpus | `SELEQ_EXT` | `SELCHAIN_EARLY` |
|---|---|---|
| std (4,979 fns) | 5 differ, 358 -> 349 instructions, none worse | 1 differs, `has_physical_root` 64 -> 71 |
| regex (2,341) | 0 | 2 differ, 4,158 -> 4,158 |
| rcomp (1,223) | 0 | 1 differs, 1,812 -> 1,795 |
| regex-automata (1,699) | identical | identical |

`clif-check report --check` on std with both on: 4,336 ok, 643
inconclusive, the same as with both off; `PLIRON_VERIFY=full` clean.

Accepted as a loss: `std::path::has_physical_root` +7 static instructions
under `SELCHAIN_EARLY`. The early fold splits a `csel` of two
constant-offset sums the egraph had shaped (`p + len + 9` / `p + 8`), and a
constant ends up in a register. That code runs once per path, not in a
loop. eqbug's accumulator is the case the fold is for, and it is exactly
the code `SELCHAIN` produced before the egraph flip.

## What is left: 1.11x

The loop is now 42 ALU ops a trip, LLVM's 38 plus 11 loads/stores. The
difference is five `uxtb`/`uxth` that clean the narrow `black_box` results
(vendored aarch64 `black_box` rule 1, deliberately: a clean barrier result
lets a compare fuse the other side's extension). Two of them are avoidable
in principle: x8's only clean use is `cmp w, #17|#13`, which could compare
a register constant with the fused `uxtb`, and x16's only clean use is
already `cmp w, w5(0xfea2), uxth` with the extension on the wrong side.
That would be a use-sensitive change to the barrier's lowering for a shape
only a benchmark has (narrow `black_box` values), so it is not done. Moving
the barrier through memory, as LLVM and our wasm path do, was measured
slower on 2026-10-27 (`2026-10-27-slow-kernels.md`); the loop has changed
since, but it would still be a divergence made for the benchmark.

Tests: `pliron-clif-opt/tests/selchain_early.rs` (both rules, each test
fails with its knob off, differentially checked).
