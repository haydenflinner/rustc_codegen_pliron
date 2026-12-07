# 2026-12-07 — runtime evidence for the compile-memory flip candidates

Question: can `PLIRON_IRCOMPACT=1`, `PLIRON_CONSTINTER=1`, or both
become defaults without losing generated-code speed? (The memory side is
in [`2026-12-06-compile-memory.md`](2026-12-06-compile-memory.md).) No
default was changed by this run.

| candidate | native kernels | wasm kernels | runtime verdict |
|---|---|---|---|
| `PLIRON_IRCOMPACT=1` | code identical to base (0 of 1,513 functions differ) | module byte-identical to base | **no loss, by construction** |
| `PLIRON_CONSTINTER=1` | no loss; `hmget` -2.85% and `matmul` -0.31% instructions | **`matmul` +12% time, real**; the other 15 within noise | **blocked on wasm `matmul`** |
| both | same code as `CONSTINTER` alone | module byte-identical to `CONSTINTER` | same as `CONSTINTER` |

`IRCOMPACT` has its runtime evidence on the kernels. `CONSTINTER` does
not: on wasm it gives back part of an existing win (`matmul` 0.46x ->
0.52x LLVM), so it stays opt-in until that is fixed or it is flipped for
native only. Not measured here: the held-out programs and the dsa wasm
program (see "Not measured").

## Setup

- Backend: release dylib rebuilt at `96edb97d` (the dylib on disk
  predated the last `src/xcgu.rs` commit), 2026-12-07 01:01 EST.
- Machine: 14 cpus. Load average 3-4 during the native run (01:01 to
  01:13), 4-5 during the first wasm run, rising to 8-20 during the second
  and third (another job started around 01:40). The native verdicts are on
  retired instructions, which do not move with load; the wasm rows that
  matter were repeated and agree across the three runs.

```
cargo build --release
python3 harness/placement.py kernels all --copies 8 \
  --cand IRCOMPACT:PLIRON_IRCOMPACT=1 \
  --cand CONSTINTER:PLIRON_CONSTINTER=1 \
  --cand BOTH:PLIRON_IRCOMPACT=1,PLIRON_CONSTINTER=1
```

The documented invocation matched the script; nothing was corrected.
Defaults: `--tries 3`, per-op counters from `(X(2N) - X(N)) / N` under
`/usr/bin/time -l`, copy i built with `PLIRON_PLACE_PHASE` and relinked
under function order i. 32 binaries, 12 minutes.

## Native kernels

Median over the 8 copies against the base median, in percent.
`p` = placement (the candidate's median is inside the base's range over
copies, or the base's inside the candidate's); **win**/**LOSS** = each
side's median outside the other's range.

Instructions per op:

| kernel | base range | IRCOMPACT | CONSTINTER | BOTH |
|---|---|---:|---:|---:|
| arrayvec | -0.05..+0.09 | +0.027 p | +0.010 p | +0.030 p |
| chars_alpha | -0.01..+0.01 | +0.002 p | -0.000 p | -0.000 p |
| chars_ascii | -0.00..+0.00 | -0.003 p | -0.001 p | -0.005 p |
| chars_mixed | -0.01..+0.01 | -0.005 p | +0.000 p | -0.004 p |
| contains_rng | -0.01..+0.01 | -0.003 p | +0.002 p | -0.007 p |
| eqbug | -0.01..+0.01 | +0.003 p | +0.002 p | +0.005 p |
| fib | -3.49..+0.01 | -0.017 p | -0.024 p | -0.022 p |
| hashmap | -0.04..+0.04 | +0.009 p | +0.004 p | +0.003 p |
| hmget | -0.05..+0.05 | -0.021 p | -2.847 **win** | -2.848 **win** |
| iterw | -0.01..+0.04 | -0.001 p | +0.000 p | -0.003 p |
| matmul | -0.01..+0.02 | +0.002 p | -0.316 **win** | -0.310 **win** |
| nbody | -0.23..+0.01 | +0.002 p | +0.002 p | -0.005 p |
| parse_only | -0.01..+0.00 | +0.002 p | +0.000 p | -0.001 p |
| sieve | -0.04..+0.02 | -0.002 p | +0.008 p | -0.007 p |
| sortw | -0.02..+0.01 | +0.008 p | +0.006 p | -0.012 p |
| strwork | -2.13..+2.13 | -0.711 p | +2.128 p | -0.706 p |
| tokenize | -0.01..+0.01 | +0.005 p | -0.001 p | -0.000 p |
| varint | -1.12..+0.09 | +0.004 p | -0.023 p | -0.029 p |
| varint_postcard | -0.03..+0.06 | +0.026 p | +0.010 p | +0.017 p |

Cycles per op:

| kernel | base range | IRCOMPACT | CONSTINTER | BOTH |
|---|---|---:|---:|---:|
| arrayvec | -0.61..+1.30 | +0.43 p | +0.18 p | +0.36 p |
| chars_alpha | -3.45..+3.29 | +2.51 p | -0.19 p | +1.72 p |
| chars_ascii | -0.39..+0.48 | -0.01 p | +0.18 p | +0.31 p |
| chars_mixed | -1.39..+1.25 | +0.01 p | +0.22 p | -0.27 p |
| contains_rng | -0.10..+0.34 | -0.00 p | +0.18 p | +0.28 p |
| eqbug | -0.24..+0.21 | +0.06 p | -0.01 p | +0.14 p |
| fib | -5.53..+6.78 | +0.92 p | +5.42 p | +5.41 p |
| hashmap | -0.39..+0.27 | -0.16 p | +0.09 p | -0.00 p |
| hmget | -0.99..+0.95 | -0.12 p | -1.11 p | -1.03 **win** |
| iterw | -0.25..+0.49 | +0.13 p | -0.11 p | +0.49 p |
| matmul | -0.08..+0.32 | +0.12 p | +0.02 p | +0.11 p |
| nbody | -0.26..+0.36 | +0.14 p | +0.07 p | +0.00 p |
| parse_only | -0.44..+1.23 | -0.15 p | -0.07 p | +0.02 p |
| sieve | -0.69..+0.37 | -0.53 p | -0.53 p | -0.08 p |
| sortw | -0.44..+0.89 | +0.48 p | +0.42 p | +0.22 p |
| strwork | -1.66..+1.96 | -0.69 p | -1.23 p | -0.43 p |
| tokenize | -1.83..+1.23 | +0.11 p | +0.48 p | -0.71 p |
| varint | -2.91..+2.27 | +0.18 p | +0.03 p | +0.21 p |
| varint_postcard | -0.60..+1.38 | +0.66 p | +0.70 p | +0.35 p |

No kernel loses outside placement on either counter for any candidate.

### Which code changed

The placement verdict says "not outside noise"; a per-function diff of
the linked binaries says whether there was anything to measure. Each
copy-0 binary was disassembled (`llvm-objdump -d`) and compared per
symbol, with branch targets reduced to `symbol+offset` and `adrp` pages,
`add`/load page offsets and stub addresses masked (they follow layout).
A data reference that moved to another constant of the same shape would
not show.

- **IRCOMPACT vs base: 0 of 1,513 functions differ**, 159,012
  instructions both. Its rows above are a measure of the method's noise
  (up to +0.03% instructions outside `strwork`, +2.5% cycles on
  `chars_alpha`).
- **BOTH vs CONSTINTER: 0 of 1,513 differ.** `IRCOMPACT` adds nothing on
  top of `CONSTINTER`.
- **CONSTINTER vs base: 9 functions differ**, 159,012 -> 159,227
  instructions (+0.14%):

| function | instructions | kernel | result |
|---|---|---|---|
| `hmget::run` | 194 -> 194 | hmget | -2.85% instructions, -1.0% cycles |
| `matmul::matmul` | 273 -> 275 | matmul | -0.31% instructions, cycles flat |
| `arrayvec::push_iter` | 209 -> 208 | arrayvec | flat (+0.010%, below `IRCOMPACT`'s +0.027%) |
| `main` closures 1, 2, 3 | 247 -> 320, 314, 320 | chars_alpha, chars_ascii, chars_mixed | flat; the char-decode loop body is emitted twice |
| `main` closure 11 | 284 -> 284 | nbody | flat |
| `sieve::u128work` | 56 -> 56 | sieve | flat (two constants swap registers) |
| `<String as Debug>::fmt` | 4 -> 5 | none (cold) | n/a |

The other ten kernels run code that is the same instruction for
instruction, so their rows are placement by construction. The three
`chars_*` closures grow by 73 instructions each with no change in
executed instructions: a size cost on this crate (syn's text shrank
672 B on 12-06, so the size direction is not uniform).

### Two rows that needed a second look

**strwork instructions (`CONSTINTER` +2.13%, `p`).** The base range is
itself +-2.13%, in four discrete steps. The count is bimodal per
process, on one binary: `base-p0` at `-benchtime 9x` retired 1,819.0M
or 1,845.1M instructions across 8 runs. `--tries 3` does not reliably
reach the low mode on both the N and the 2N run, so the per-op estimate
mixes modes. Rerun with 12 tries per binary and the two modes separated:

| side | low mode / op, median over copies | high mode / op | runs in low mode |
|---|---:|---:|---:|
| base | 200,323k | 203,205k | 63 / 192 |
| IRCOMPACT | +0.003% | -0.000% | 47 / 192 |
| CONSTINTER | +0.001% | -0.001% | 65 / 192 |
| BOTH | -0.002% | -0.008% | 68 / 192 |

Each mode is the same to 0.01% on all four sides. No effect, and
`strwork::run` is not among the nine changed functions.

**fib cycles (`CONSTINTER` and `BOTH` +5.4% median, `p`).** `fib::fib`
and `fib::run` are instruction-identical on all four sides. fib's cycles
are bimodal by placement on the base alone (four copies near -5%, four
near +6%), so a median over eight moves by 5 points when one copy changes
mode. Copy 3 (phase 12, order 3) is the one that moved: +12.7% and +11.7%
against the base's -4.7%. In that copy the changed function sizes ahead
of it put `fib::fib` at page offset `0xfcc` (base `0x90c`), so its body
straddles a 4 KiB page boundary. Placement, not code.

## Wasm kernels

```
PLIRON_BACKEND=$PWD/target/release/librustc_codegen_pliron.dylib \
  harness/v8/variant.sh mf-base
... variant.sh mf-ircompact  PLIRON_IRCOMPACT=1
... variant.sh mf-constinter PLIRON_CONSTINTER=1
... variant.sh mf-both       PLIRON_IRCOMPACT=1 PLIRON_CONSTINTER=1
```

| module | bytes | sha256 |
|---|---:|---|
| `mf-base.wasm` | 153,223 | `476361db…` |
| `mf-ircompact.wasm` | 153,223 | `476361db…` (identical) |
| `mf-constinter.wasm` | 154,528 | `2b4caa4d…` |
| `mf-both.wasm` | 154,528 | `2b4caa4d…` (identical to constinter) |

So there is one comparison to time. `CONSTINTER` adds 1,305 B (+0.85%;
code section +1,289 B) and changes 10 of 144 functions: `matmul::matmul`
(609 -> 621 wasm instructions), hashbrown's `fallible_with_capacity` and
`reserve_rehash`, `core::fmt::write`, `Arguments::fmt`,
`pad_formatted_parts`, grisu's `format_shortest_opt`, and dragon's
`format_exact`, `mul_pow10` and `format_shortest` (5,736 -> 6,610).

```
L=target/wasm-bench-llvm/wasm32-unknown-unknown/release/wasmbench.wasm
node bench/wasm/run.mjs $L mf-base.wasm mf-constinter.wasm --perturb=8   # run 1
node bench/wasm/run.mjs $L mf-constinter.wasm mf-base.wasm --perturb=8   # run 2, columns swapped
node bench/wasm/run.mjs $L mf-base.wasm mf-ircompact.wasm --perturb=8    # run 3, identical bytes
```

Change against LLVM, median over the 8 perturbed copies with the
min..max range (node v26.12.1):

| kernel | base (run 1) | CONSTINTER (run 1) | CONSTINTER (run 2) | base (run 2) | verdict |
|---|---|---|---|---|---|
| chars_alpha | -12.4% [-13.9..-11.6] | -12.8% [-14.1..-12.0] | -12.0% [-12.7..-11.8] | -12.0% [-12.4..-11.0] | noise |
| chars_ascii | -24.7% [-24.9..-24.5] | -24.7% [-24.8..-24.5] | -24.8% [-25.0..-24.5] | -24.6% [-24.8..-24.6] | noise |
| chars_mixed | +2.5% [0.0..6.8] | +2.6% [0.2..6.2] | +2.5% [0.0..7.2] | +2.4% [0.1..7.1] | noise |
| contains_rng | -1.0% [-1.5..-0.5] | -1.2% [-1.5..-0.6] | -0.9% [-2.1..-0.4] | -1.2% [-1.9..-0.6] | noise |
| eqbug | -1.4% [-1.9..-0.8] | -1.1% [-2.1..0.2] | -1.7% [-2.5..-0.5] | -1.6% [-2.8..-0.5] | noise |
| fib | -7.0% [-8.0..97.9] | -7.1% [-7.8..95.0] | -7.0% [-7.9..94.8] | -7.1% [-7.6..96.3] | noise |
| hashmap | -1.9% [-2.5..-1.5] | -1.8% [-2.6..-1.6] | -1.9% [-2.5..-1.5] | -1.8% [-2.6..-1.6] | noise |
| hmget | -4.6% [-4.7..-4.5] | -4.7% [-5.2..-4.4] | -4.7% [-5.7..-4.6] | -4.7% [-4.9..-4.3] | noise |
| iterw | -22.5% [-22.8..-22.0] | -22.4% [-22.7..-22.2] | -22.7% [-22.8..-22.2] | -22.6% [-22.7..-22.4] | noise |
| **matmul** | -53.4% [-53.9..-53.1] | **-48.1%** [-48.2..-47.9] | **-48.2%** [-48.4..-48.1] | -53.8% [-54.0..-53.5] | **REAL loss** |
| nbody | +1.1% [0.7..1.3] | +1.2% [0.6..1.6] | +1.2% [0.9..1.5] | +1.6% [1.3..1.7] | noise |
| parse_only | -5.0% [-11.1..-4.8] | -5.3% [-11.2..-4.3] | -4.7% [-11.0..-1.0] | -6.5% [-10.8..-4.5] | noise |
| sieve | +2.6% [2.4..3.7] | +2.9% [2.1..3.3] | +2.4% [0.3..5.3] | +2.9% [1.4..6.3] | noise |
| sortw | -1.3% [-2.3..-0.7] | -1.3% [-1.9..-0.9] | -1.3% [-2.0..-1.0] | -1.2% [-2.5..-0.1] | noise |
| strwork | +2.9% [-0.4..4.0] | +3.4% [0.1..5.3] | +4.3% [-0.8..5.0] | +3.1% [0.1..4.4] | noise (rerun below) |
| tokenize | -20.7% [-21.2..-17.7] | -20.6% [-21.4..-16.2] | -19.9% [-21.1..-16.3] | -20.2% [-20.5..-17.9] | noise |
| geomean | 0.893 | 0.900 | 0.901 | 0.893 | |

Run 3 (base against the byte-identical `IRCOMPACT` module) is the noise
floor of the two-column comparison: geomean 0.894 against 0.893, largest
row difference 0.7 points (`chars_alpha`), `matmul` -53.6% against
-53.7%, `strwork` +2.0% against +2.0%.

Two kernels rerun with `--perturb=8 --layouts=3` (24 placements each):

| kernel | base | CONSTINTER |
|---|---|---|
| matmul | 9.906 ms, -53.9% [-54.1..-53.3] | 11.111 ms, -48.2% [-48.4..-48.0] |
| strwork | +2.5% [-1.0..5.5] | +3.1% [-1.0..6.5] |
| strwork, columns swapped | +2.2% [-0.8..5.5] | +2.0% [-1.7..6.1] |

**matmul is a real loss**: 10.15 -> 11.35 ms (+11.8%) in run 1, the same
in run 2 with the columns swapped, +12.2% over 24 placements, ranges
never overlapping. It is still 0.52x LLVM, but it gives back part of a
win we have. strwork's formatting callees changed, but the sign of its
delta flips with the column order: noise.

### What changed in wasm `matmul`

The bounds-check-free 4-wide inner loop grows from 81 to 91 wasm
instructions per trip. The base steps one pointer into `b`'s row by 32
and loads at offsets 0, 8, 16, 24. Under `CONSTINTER` the row is
addressed as `offset + base` again: two `i32.add`s rebuild two addresses
inside the loop, one more local is carried, and the exit path has one
more copy.

`PLIRON_CLIF=6matmul6matmul` on both builds (45 dumps each):

- As lowered, the two functions differ only in constants: 14 `iconst`
  in the base, 11 with interning (a shared constant is one value), which
  shifts value numbers and where each constant is first defined.
- From `loadfwd` through `lcse` (steps 4 to 23) the opcode counts are
  equal at every dump.
- The first count difference is after `dgvn` (264 against 265), it
  widens at `edgespec` (233 against 236) and `lcse` (256 against 286),
  and the final function is 227 against 233 instructions with two more
  `iadd` and one more `isub`.

So the lowered input is equivalent and some pass from `dgvn` on is
sensitive to value numbering or to where a constant is defined. Which
pass decides it was not bisected. Native `matmul` goes the other way
under the same knob (-0.31% instructions), so this is the wasm pipeline's
handling of the shifted constants, not a loss of information in the IR.

## Not measured

- **Held-out programs** (`harness/placement.py heldout all`, callgrind
  exact counts). The kernels are the measurement this run was asked for.
  Since `BOTH` equals `CONSTINTER` and `IRCOMPACT` equals the base on
  everything compared here, a held-out run needs one candidate,
  `CONSTINTER`, not three. It is the missing native evidence before a
  native-only flip.
- **dsa wasm program** and native wall time (`--wall`): not run.
- `IRCOMPACT` is byte-identical on syn (12-06), the wasm kernel module
  and, per function, the native kernels. It was not checked for byte
  identity on the held-out programs.

## Reading

- `IRCOMPACT`: runtime-neutral wherever it was looked at, because it
  changes no generated code. Its open questions are the compile-side
  ones from 12-06 (26.7 MiB on syn, a possible small wall cost).
- `CONSTINTER`: native kernels clear the no-loss bar with two real wins.
  Wasm does not: `matmul` +12%. Either find the pass after `dgvn` that
  reads constant identity or definition order in wasm `matmul` and make
  it insensitive, or flip native only (after the held-out run) and leave
  wasm off.

Raw outputs (not committed): `target/placement/memflip-kernels.{log,json}`,
`memflip-strwork-raw.json`, `memflip-wasm-{1,2-swapped,3-aa,4-targeted}.log`;
modules `target/v8prof/mf-*.wasm`.
