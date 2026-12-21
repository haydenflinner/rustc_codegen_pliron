# 2026-12-21 — chars_alpha attributed: conditional-branch throughput

Follow-up to `2026-12-21-parse-only-attrib.md`. Native `chars_alpha` ran
**0.89x** LLVM's instructions at **1.10x** its cycles (36.7M against 41.1M
instructions per op, 6.0M against 5.4M cycles). Machine: Apple M3 Max,
macOS, battery, load 20..70.

## Mechanism

`s.chars().filter(|c| c.is_alphabetic()).count()`, where core's
`is_alphabetic` is `match self { 'a'..='z' | 'A'..='Z' => true, c => c >
'\x7f' && unicode::Alphabetic(c) }`.

Ruled out, in order:

- **The loop-carried count add.** We add with
  `add x24, x24, w9, uxtb`, an extended-register form. A microbenchmark
  shows it has 1-cycle latency through the accumulated operand on this
  core (only the shifted-register form, `add x, x, y, lsl #1`, costs 2).
- **Branch misprediction.** With an all-`a` input every branch is
  predictable. We still run 2.0 cycles per character against LLVM's 1.75,
  at an identical instruction count (13 per character on both sides).

What it is: **conditional-branch throughput.** A microbenchmark with k
predictable not-taken `cmp; b.eq` and a taken loop branch runs at
(k+1)/2 cycles per iteration:

| conditional branches | cycles |
|---|---|
| 4 | 2.03 |
| 5 | 2.53 |
| 6 | 3.03 |
| 7 | 3.53 |

The M3 retires two conditional branches a cycle, and an unconditional `b`
does not count against that.

Our letter path had four conditional branches: the end test, the ASCII
`tbnz`, `c >= 'a'` and `c < '{'`. That bounds it at 2.0 cycles, the
measured figure. LLVM folds `'a'..='z' | 'A'..='Z'` to
`(c & ~32) - 65 u< 26`, so its letter path has three (bound 1.5, measured
1.75).

## Why our fold did not fire

`rangefold` (2026-11) has exactly this union, `(x | d) - k_hi u< w`. It
runs late, though. By then `ifconv2` has turned the second interval
(`c >= 65 && c < 91`, whose hit edge feeds the count's join) into a
`select`, and the pair no longer shares a hit edge.

Before `ifconv2` the function still has the clean shape: a four-branch
chain with one hit edge and one miss edge.

## Fix: `PLIRON_RANGEFOLD_EARLY` (default on, `=0` off)

Step `rangefold0` runs `rangefold::run_early` just ahead of `ifconv2`. It
folds a copy and keeps the copy only when a union fired. A cheap
prefilter (at least four compares against constants) skips the copy in
most functions.

The union gate matters. Without it, the early round also rewrote lone
intervals into offset tests. `split_whitespace`'s
`' ' | '\t'..='\r'` then lost its `bittab` bit test, and tokenize took
+15.4% instructions and +34% cycles.

Kernels (`harness/placement.py kernels`, 2 copies):

- **chars_alpha:** -19.2..-19.8% cycles (+5.7% instructions: a space or
  punctuation mark now pays `orr; sub; cmp` before the `c < 170` test).
- **chars_mixed:** -1.4% and +0.1% cycles in two runs (+1.5%
  instructions).
- **Everything else:** within placement. A disassembly diff of the bench
  binaries shows only the `chars_alpha` and `chars_mixed` closures
  changed.

Bench binary against LLVM, cycles per op:

| kernel | LLVM | before | after |
|---|---|---|---|
| chars_alpha | 5.43M | 5.99M (1.10x) | **4.84M (0.89x)** |
| chars_mixed | 40.95M | 41.88M (1.02x) | 41.96M (1.02x) |

Held-out programs, exact callgrind counts, 1 copy:

- blake3, compression, pulldown, regex, json and protobuf: within ±0.001%.
- html: +10.1k (+0.011%). lol_html's tag scanner has its own `a-z | A-Z`
  test; it trades 71.8k fewer conditional branches for 81.8k other
  instructions, the trade that pays on this core.
- blind-sig: +19.9k (+0.064%), spread over `alloc_slot`, ChaCha's
  `generate`, `sub2`, `free`, and `montgomery` (-8.2k). None of these has
  a letter test; this is the program's known allocator/RNG noise pattern.
  Logged as accepted.

## The layout half: `PLIRON_ALIGN_JMPFT=1|2` (opt-in)

The folded test helps only when the count block falls through into the
loop. In the bench binary it does. In a standalone
`#[inline(never)] fn run(s: &str)` it does not: the count block
(`add x22, x22, #1`) sits right before the header, and the header's
16-byte pad sits between them. The count block then ends in `b header`,
which makes **two taken branches a letter**.

| standalone build | cycles a run |
|---|---|
| before the fold | 6.0M |
| early rangefold alone | 7.1..7.6M |
| LLVM | 5.2..5.5M |

LLVM aligns a loop's first block in layout, not its header.

`PLIRON_ALIGN_JMPFT` (vendored `machinst/vcode.rs`) extends the existing
skip, which leaves a head unpadded when its layout predecessor branches
conditionally into it from inside the loop, to a predecessor that only
jumps into the head:

- **`=1`** leaves that loop unaligned. Standalone: 4.86..4.88M cycles.
  Kernels: instructions -0.6..-1.8% (arrayvec, hashmap, varint), but
  cycles mixed (arrayvec +4.2%, hashmap +0.9% in two copies).
- **`=2`** aligns the predecessor instead, the loop's first block.
  Standalone: 4.66..4.92M cycles.

Kernels, 2 copies, with the early rangefold on both sides: neither mode
has a clear cycle win.

- Instructions: -1.7% varint and -2.5% tokenize under both modes; -0.8%
  arrayvec and -0.7% hashmap under `=1` (-0.2% and -0.3% under `=2`).
- Cycles: strwork +3.5% (`=1`) and +3.9% (`=2`); chars_alpha in the bench
  binary +0.7% and +2.4% (its layout already falls through). Most other
  moves are within placement.

Both modes stay opt-in.

**Open:** with the early rangefold on and `ALIGN_JMPFT` off, a function
laid out like the standalone one is slower than before the fold. The
kernels and held-out programs show no such case.

Test: `pliron-clif-opt/tests/align_jmpft.rs`.

## chars_mixed and `PLIRON_UNREACH_PHI_NATIVE` (measured loss)

chars_mixed's remaining 1.02x is the multi-byte decode. Each continuation
byte is read through `cmp; csel xzr; ldrsb`, the
`p == end ? null : p` select that `unwrap_unchecked` leaves, where LLVM
reads the byte directly. x86-64 removes it with
`PLIRON_UNREACH_PHI_X64` and `PLIRON_NULLSEL`. On aarch64,
`PLIRON_UNREACH_PHI_NATIVE=1` does too:

- **Standalone chars_mixed repro:** 41.0M → 38.8..39.7M cycles (LLVM
  40.2..40.5M).
- **Bench kernels:** chars_alpha +38% instructions and +26% cycles,
  chars_ascii +50% and +53%.

The bench result rules it out. Not pursued further today. Why the threaded
edges cost the ASCII loops that much is the open question for chars_mixed
on aarch64.

## wasm strwork

Not re-measured: the wasm kernel module is byte-identical with
`PLIRON_CMPCANCEL_SUB` and `PLIRON_BUNROLL_UB` on (see the parse_only
note), so `strwork`'s wasm code did not change. Its +5.9% residual stands
as attributed in `2026-12-21-wasm-contains-rng-and-strwork.md`.
