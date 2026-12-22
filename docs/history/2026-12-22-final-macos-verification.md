# Final macOS verification and the official parity card at the freeze (2026-12-22)

**Freeze commit: `e24594128940070561be54c517150efa829b912e`** (`e2459412`,
"Flip PLIRON_EGSAFE_I128 default on, with its four readers"), checked out
detached from `origin/main`. Host: `aarch64-apple-darwin` (M3 Max),
toolchain `nightly-2026-12-19`. Task `task_e30f56e77e81` (wrap). The
x86-64 lane verified the same commit at the same time. This file does not
edit `PARITY.md`.

Every number below comes from that commit. The release and debug dylibs
were built from it.
- `PLIRON_VERSION=1` prints `e245941289` for the debug dylib.
- The release dylib prints `e245941289-dirty-818029413`. Its build script
  ran after `bench/run.sh` had appended its medians to `bench/history.tsv`,
  and that append is the whole diff (`git diff --stat`: `bench/history.tsv`
  only). `ctime.py` rebuilt the release dylib at that point.
- The summary header shows the same suffix, because `parity.py` calls
  `harness/src-rev.sh` when it writes the summary.

The machine was shared with other agents: load average 7-9 when
`parity.py` started, 3-6 during the native and wasm scoreboards, and 25-27
at the end.

## 1. The official card: `harness/parity.py`

`RUSTC_ICE=target/ices python3 harness/parity.py`: about 15 minutes, all
four legs, nothing else run on the machine meanwhile. Here is
`target/parity/summary.md`, verbatim:

# Parity run — 2026-12-22, aarch64-apple-darwin, backend e245941289-dirty-818029413

## Parity card: **105** overall, worst: SIZ **95** (1.068x)

| SPD | CMP | MEM | SIZ | STK | COR |
|---|---|---|---|---|---|
| **113** | **110** | **98** | **95** | **103** | **100** |

| category | weight | pliron/LLVM | rating | from |
|---|---|---|---|---|
| SPD runtime speed | 30 | 0.836 | 113 | native 0.791 · wasm 0.885 |
| CMP compile time | 15 | 0.865 | 110 | 14 inputs (ctime-v3); v2 0.860, v1 0.796 |
| MEM compile memory | 10 | 1.027 | 98 | peak RSS, 14 inputs (ctime-v3); v2 1.029, v1 0.976 |
| SIZ code size | 10 | 1.068 | 95 | machine code, 14 inputs (ctime-v3) + wasm module 1.03; v2 1.023, v1 0.993 |
| STK stack frames | 15 | 0.961 | 103 | regex-syntax, 345 shared fns |
| COR correctness | 20 | 1.000 | 100 | crates: 0 pliron-only across 34 crates (2 h old; t2: 2 h old, t3: missing) |

Rating = 100 + 50·log2(LLVM/pliron), clamped to 0–150: 100 is parity, 150 twice as good, 50 half as good. Overall = weighted mean of ratings.

## Axes

| axis | pliron/LLVM |
|---|---|
| native runtime (geomean, 19 kernels) | 0.791 |
| wasm runtime (geomean, 16 kernels) | 0.885 |
| wasm module size | 1.03 (98 KiB vs 96 KiB) |
| compile time: kernels | 1.08 (0.30 s vs 0.28 s) |
| compile time: kernels-wasm | 0.67 (0.27 s vs 0.40 s) |
| compile time: regex-syntax | 0.79 (0.77 s vs 0.98 s) |
| compile time: regex-wasm | 0.71 (1.29 s vs 1.81 s) |
| compile time: syn | 0.79 (1.86 s vs 2.37 s) |
| compile time: aho-corasick | 0.90 (0.56 s vs 0.62 s) |
| compile time: regex-automata | 1.12 (2.11 s vs 1.88 s) |
| compile time: gimli | 0.93 (0.77 s vs 0.84 s) |
| compile time: serde-derive | 0.94 (1.83 s vs 1.95 s) |
| compile time: serde-json | 0.93 (0.43 s vs 0.46 s) |
| compile time: miniz-oxide | 0.63 (0.29 s vs 0.46 s) |
| compile time: num-bigint | 0.93 (0.68 s vs 0.73 s) |
| compile time: unicode-norm | 0.88 (0.17 s vs 0.19 s) |
| compile time: futures-util | 0.99 (0.57 s vs 0.58 s) |

## Native runtime

| kernel | LLVM | pliron | pliron/LLVM |
|---|---|---|---|
| arrayvec | 4.033 ms | 3.706 ms | 0.919 ◄ faster |
| chars_alpha | 1.504 ms | 1.364 ms | 0.907 ◄ faster |
| chars_ascii | 9.302 ms | 0.901 ms | 0.097 ◄ faster |
| chars_mixed | 11.226 ms | 11.786 ms | 1.050 ▲ slower |
| contains_rng | 1.582 ms | 1.242 ms | 0.785 ◄ faster |
| eqbug | 0.082 ms | 0.090 ms | 1.109 ▲ slower |
| fib | 10.483 ms | 9.349 ms | 0.892 ◄ faster |
| hashmap | 41.903 ms | 40.368 ms | 0.963 ◄ faster |
| hmget | 8.379 ms | 7.434 ms | 0.887 ◄ faster |
| iterw | 14.323 ms | 8.743 ms | 0.610 ◄ faster |
| matmul | 6.212 ms | 6.200 ms | 0.998 |
| nbody | 82.545 ms | 66.349 ms | 0.804 ◄ faster |
| parse_only | 266.244 ms | 232.536 ms | 0.873 ◄ faster |
| sieve | 8.879 ms | 8.774 ms | 0.988 |
| sortw | 5.001 ms | 4.784 ms | 0.957 ◄ faster |
| strwork | 11.065 ms | 10.712 ms | 0.968 ◄ faster |
| tokenize | 3.145 ms | 2.743 ms | 0.872 ◄ faster |
| varint | 4.721 ms | 4.564 ms | 0.967 ◄ faster |
| varint_postcard | 4.330 ms | 2.678 ms | 0.618 ◄ faster |

## Wasm runtime

| kernel | LLVM | pliron | pliron/LLVM |
|---|---|---|---|
| chars_alpha | 3.347 ms | 2.894 ms | 0.868 ◄ faster |
| chars_ascii | 1.077 ms | 1.051 ms | 0.976 |
| chars_mixed | 13.390 ms | 13.358 ms | 0.996 |
| contains_rng | 3.545 ms | 3.546 ms | 0.997 |
| eqbug | 0.099 ms | 0.090 ms | 0.916 ◄ faster |
| fib | 6.823 ms | 6.266 ms | 0.921 ◄ faster |
| hashmap | 47.972 ms | 48.854 ms | 1.017 |
| hmget | 8.277 ms | 7.896 ms | 0.957 ◄ faster |
| iterw | 48.623 ms | 37.822 ms | 0.776 ◄ faster |
| matmul | 22.394 ms | 10.641 ms | 0.475 ◄ faster |
| nbody | 61.107 ms | 61.793 ms | 1.011 |
| parse_only | 276.815 ms | 265.217 ms | 0.957 ◄ faster |
| sieve | 9.978 ms | 8.744 ms | 0.875 ◄ faster |
| sortw | 4.342 ms | 4.283 ms | 0.984 |
| strwork | 12.363 ms | 12.365 ms | 0.997 |
| tokenize | 5.663 ms | 3.772 ms | 0.671 ◄ faster |

Compile-time leg, per input (`target/parity/ctime.log`, `ctime-v3`,
release, interleaved, median of 3; the columns are wall time, then
pliron/LLVM ratios for peak RSS and machine-code bytes):

```
input                LLVM    pliron   ratio     RSS    size  (ctime-v3, release, interleaved, med/3)
kernels              280ms      303ms   1.08x   1.01x   1.20x
kernels-wasm         401ms      269ms   0.67x   1.02x   1.03x
regex-syntax         979ms      771ms   0.79x   1.15x   1.10x
regex-wasm          1810ms     1289ms   0.71x   0.90x   1.08x
syn                 2366ms     1862ms   0.79x   0.83x   0.66x
aho-corasick         617ms      558ms   0.90x   1.21x   1.24x
regex-automata      1884ms     2107ms   1.12x   1.09x   1.22x
gimli                835ms      773ms   0.93x   1.07x   0.82x
serde-derive        1954ms     1829ms   0.94x   0.93x   0.95x
serde-json           457ms      426ms   0.93x   1.07x   1.23x
miniz-oxide          459ms      288ms   0.63x   1.00x   1.16x
num-bigint           729ms      679ms   0.93x   1.28x   1.36x
unicode-norm         191ms      168ms   0.88x   0.95x   1.17x
futures-util         578ms      571ms   0.99x   0.96x   1.00x

geomean (ctime-v3, 14 inputs): CMP 0.865x  MEM 1.027x  SIZ 1.071x
subset  (v1, 5 inputs): CMP 0.796x  MEM 0.976x  SIZ 0.993x
subset  (v2, 8 inputs): CMP 0.860x  MEM 1.029x  SIZ 1.023x
```

Stack leg: `regex-syntax: 345 shared fns, frames 46064 B vs LLVM 47952 B = 0.961x`.

Against the previous card in `PARITY.md` (measured 2026-12-21,
`b475b154`/`3c69a74e`, Overall **104**):

| | SPD | CMP | MEM | SIZ | STK | COR | Overall |
|---|---|---|---|---|---|---|---|
| previous card | 111 (0.860) | 108 (0.898) | 99 (1.013) | 95 (1.070) | 102 (0.969) | 100 (carried) | 104 |
| **freeze `e2459412`** | **113 (0.836)** | **110 (0.865)** | **98 (1.027)** | **95 (1.068)** | **103 (0.961)** | **100** | **105** |

- **SPD**: native 0.811 -> 0.791 and wasm 0.912 -> 0.885. Both are
  wall-time geomeans of `bench/run.sh` and `bench/wasm/run.sh`.
- **SIZ**: the 14 inputs measure 1.071x here. The last SIZ measurement,
  at `0966df53` (`2026-12-22-siz-closing.md`), was 1.073x for card 1.070.
  The rating stays 95.
- **MEM**: 1.013 -> 1.027, one point. This run is median of 3 on a
  loaded machine, and the per-input spread is the same as in
  `2026-12-21-compile-mem-fix.md` (num-bigint 1.28x, aho-corasick 1.21x).
- **COR**: read from saved runs, as usual. 34 crates, 0 pliron-only
  failures, 2 hours old.

## 2. Correctness

- **`harness/gate.py --full`, first run: passed, 165 jobs in 230.5 s.**
  This includes the wasm sysroot leg (`wasm 33.1s`), `unit` (226 s),
  `rafuzz`, `fuzzreg` and every `test.sh` stanza. This workspace had no
  recorded corpora at that point, so the `corpus:*` jobs had nothing to
  replay.
- **Corpora recorded at the freeze.** All three were recorded with
  `RUSTC_WRAPPER=` unset, because the std scratch project sits outside
  the repo and sccache served cached std objects the first time.
  - `harness/corpus.sh smoke`: 4,111 functions.
  - `harness/corpus.sh std`: 4,129 functions, the same count as a std
    corpus recorded this morning in another workspace.
  - `harness/corpus.sh clcg`: 37,063 functions.
- **`harness/gate.py --full`, second run, with the corpora: passed, 168
  jobs in 104.8 s.** The extra jobs are `corpus:smoke` (13.3 s),
  `corpus:std` (10.6 s) and `corpus:clcg` (51.0 s). Under `--full`,
  `corpus:clcg` replays all 37,063 functions, not a sample. All three run
  with `PLIRON_VERIFY=full`.
- **Standalone replay, `PLIRON_VERIFY=full clif-check report <corpus>
  out.json --check`.** "Inconclusive" means the interpreter could not
  run the function (calls, unsupported ops); it is not a mismatch.

  | corpus | functions | ok | inconclusive | mismatch / verifier / panic |
  |---|---:|---:|---:|---:|
  | smoke | 4,111 | 3,760 | 351 | **0** |
  | std | 4,129 | 3,661 | 468 | **0** |

## 3. Kernel scoreboard at the freeze

### Native exact counts (aarch64)

The protocol is the same as `2026-12-21-kernel-scoreboard-0efaae88.md`:
- The binaries are the LLVM and pliron `kernels` bench binaries that
  `parity.py`'s native leg built.
- Each kernel runs three rounds, alternating which side goes first.
- Each run is `/usr/bin/time -l BIN =KERNEL -benchtime Nx -count 1 -cpu 1`
  at N and at 2N, and per op = (X(2N) - X(N)) / N.
- N is about 0.1 s of work per run, and at least 2.
- The table shows the median over the three rounds. The cycle range is
  pliron/LLVM over all pairs of rounds.
- Load average was 3-6 during the run.

| kernel | LLVM ins/op | pliron ins/op | ins x | LLVM cyc/op | pliron cyc/op | cyc x | cyc range |
|---|---:|---:|---:|---:|---:|---:|---|
| arrayvec | 20.14M | 23.50M | 1.167 | 14.35M | 12.91M | 0.899 | [0.882..0.932] |
| chars_alpha | 41.10M | 38.80M | 0.944 | 5.36M | 4.85M | 0.904 | [0.884..0.951] |
| chars_ascii | 48.01M | 23.97M | 0.499 | 33.03M | 3.33M | 0.101 | [0.092..0.102] |
| chars_mixed | 153.58M | 158.05M | 1.029 | 40.00M | 41.82M | 1.045 | [1.005..1.072] |
| contains_rng | 25.00M | 20.00M | 0.800 | 5.65M | 4.39M | 0.777 | [0.763..0.781] |
| eqbug | 2.45M | 2.10M | 0.857 | 0.29M | 0.32M | 1.097 | [1.096..1.103] |
| fib | 107.26M | 101.66M | 0.948 | 36.36M | 32.60M | 0.897 | [0.865..0.916] |
| hashmap | 479.82M | 465.29M | 0.970 | 148.28M | 143.99M | 0.971 | [0.970..0.981] |
| hmget | 148.84M | 105.49M | 0.709 | 29.70M | 26.51M | 0.893 | [0.874..0.896] |
| iterw | 240.04M | 140.01M | 0.583 | 50.61M | 30.77M | 0.608 | [0.603..0.609] |
| matmul | 101.30M | 120.82M | 1.193 | 22.07M | 22.15M | 1.004 | [0.996..1.006] |
| nbody | 760.07M | 918.03M | 1.208 | 293.93M | 237.07M | 0.807 | [0.805..0.817] |
| parse_only | 5337.70M | 4942.27M | 0.926 | 940.07M | 841.26M | 0.895 | [0.870..0.907] |
| sieve | 103.13M | 77.02M | 0.747 | 31.63M | 30.94M | 0.978 | [0.977..1.011] |
| sortw | 85.25M | 77.39M | 0.908 | 17.80M | 17.10M | 0.961 | [0.941..0.970] |
| strwork | 199.49M | 196.81M | 0.987 | 38.84M | 38.73M | 0.997 | [0.911..1.040] |
| tokenize | 59.51M | 66.39M | 1.116 | 10.94M | 9.77M | 0.892 | [0.876..0.898] |
| varint | 25.68M | 25.88M | 1.008 | 16.74M | 16.04M | 0.958 | [0.932..0.998] |
| varint_postcard | 22.62M | 13.76M | 0.608 | 15.18M | 9.57M | 0.631 | [0.600..0.640] |
| **geomean (19)** | | | **0.881** | | | **0.794** | |
| **geomean without chars_ascii (18)** | | | **0.909** | | | **0.891** | |

**Correction to the `0efaae88` table.** Its `varint` row counted
`varint` and `varint_postcard` together, because that run selected the
kernel with a substring filter:
- LLVM: 25.68M + 22.62M = 48.30M, where that table had 48.32M.
- pliron: 25.88M + 13.76M = 39.64M, where it had 39.67M.

The kernel source has not changed since that commit. This run selects
each kernel with an exact filter (`=varint`), and the count is stable
over N: 25.65M / 25.68M / 25.68M at N = 5 / 21 / 80.

With the `varint` row corrected, the `0efaae88` geomeans become about
**0.881x** instructions and **0.795x** cycles (reported as 0.872 /
0.788). The freeze measures **0.881x / 0.794x**: **unchanged**.

Per kernel against `0efaae88`, by instructions (exact):
- **fib**: 0.983 -> **0.948** (pliron 105.49M -> 101.66M).
- **hmget**: 0.697 -> **0.709**. pliron went 103.88M -> 105.49M, +1.55%.
  - The cause is **`PLIRON_ARGREMAT`**, which became the aarch64 default
    in `0966df53`. `harness/placement.py kernels hmget --copies 1` with
    each 2026-12-22 default flip turned off in turn:
    - `PLIRON_ARGREMAT=0`: instructions -1.522%.
    - Every other flip: -0.07..-0.20%, the same as one placement copy's
      offset from the base. The flips tested were `EGSAFE_I128`,
      `RA2_EDGESINK`, `MEMFAST_LEAF`, `RA2_MOVEHINT`, `MEMFAST_BARE`,
      `MERGEFN` and `COUNT_SWAP_ONEEXIT`.
  - hmget's cycles are still 0.893x LLVM's.
  - Not acted on in this wrap. It is a follow-up candidate: a
    rematerialized call argument inside the lookup path.
- **The other 16 kernels** are within ±0.2% instructions.

Still behind LLVM in cycles: **eqbug 1.097x**, **chars_mixed 1.045x**,
and matmul 1.004x (inside its range). strwork is now 0.997x, with a range
of [0.911..1.040].

### wasm (node, `bench/wasm/run.mjs --perturb=8`, `WASM_PER=1`)

The modules are the ones `parity.py`'s wasm leg wrote:
`target/wasm-bench-llvm/.../wasmbench.wasm` (98,561 B) and
`target/wasm-bench/.../wasmbench.wasm` (101,294 B). The median over the
eight copies is the mean of the middle two. Load average was 3-5.

| kernel | LLVM | pliron | change [copy range] |
|---|---:|---:|---|
| chars_alpha | 3.241ms | 2.860ms | -11.9% [-14.5%..-10.7%] |
| chars_ascii | 1.046ms | 1.026ms | -1.5% [-3.0%..-0.4%] |
| chars_mixed | 12.361ms | 12.900ms | 2.3% [-0.3%..5.8%] |
| contains_rng | 3.486ms | 3.489ms | 0.2% [-0.1%..0.8%] |
| eqbug | 0.098ms | 0.088ms | -9.6% [-10.0%..-8.3%] |
| fib | 6.781ms | 6.287ms | -7.6% [-9.0%..98.3%] |
| hashmap | 47.589ms | 48.470ms | 2.0% [0.9%..2.3%] |
| hmget | 8.173ms | 7.772ms | -4.9% [-5.1%..-4.4%] |
| iterw | 48.089ms | 37.195ms | -22.6% [-23.0%..-6.3%] |
| matmul | 22.022ms | 10.572ms | -52.2% [-52.6%..-51.8%] |
| nbody | 60.075ms | 60.735ms | 1.2% [0.7%..1.5%] |
| parse_only | 268.097ms | 264.632ms | -2.0% [-4.3%..1.5%] |
| sieve | 9.882ms | 8.653ms | -12.3% [-21.0%..-12.0%] |
| sortw | 4.357ms | 4.289ms | -1.6% [-1.9%..-1.2%] |
| strwork | 12.423ms | 12.383ms | 1.5% [-1.3%..6.2%] |
| tokenize | 5.493ms | 3.778ms | -31.4% [-32.0%..-28.8%] |
| **geomean** | | | **0.891** |

Two copy ranges include an outlier:
- **fib**'s +98.3% is copy v2 alone (pliron 12.98 ms, LLVM 6.58 ms).
  This is V8's known inlining-budget mode for `fib` (6.0 vs 12.8 ms,
  AGENTS.md); the other seven copies are -9.0..-1.2%.
- **iterw**'s -6.3% end is copy v7 under a load spike. Both sides were
  slower there (LLVM 60.6 ms).

Against `0efaae88` (0.892):
- **parse_only**: +4.0% -> **-2.0%** [-4.3%..+1.5%]. This module's pad=1
  copies are -0.2..+1.0%, where they were +9..+11%. The pad=0 copies are
  -3.9..-5.3%, as before.
- **strwork**: +2.7% -> **+1.5%** [-1.3%..+6.2%].
- **contains_rng**: -2.7% -> +0.2%. The LLVM side moved, from 5.76 to
  3.49 ms. The old row's range was [-20.2%..+0.5%], so it was noisy.
- **hashmap**: -0.1% -> **+2.0%** [+0.9%..+2.3%], positive in all eight
  copies.
  - A rerun of hashmap alone, at load average 27, again gave +1.6..+2.4%
    on the six undisturbed copies.
  - Treat it as real and unattributed. The candidates are the wasm
    default flips since `0efaae88`, which were timed as "within noise":
    `WDCE`, `WIVREBASE`, `WASM_DIV32`, `WASM_IFARM`, `WTREE_EFFECT`,
    `PUNROLL_FNMAX_WASM`, `WBRIF=lean` and `EGSAFE_I128`.
- **chars_mixed** +2.3% and **nbody** +1.2%: unchanged.

## Summary

- Card **105**: SPD 113, CMP 110, MEM 98, SIZ 95 (1.068), STK 103,
  COR 100.
- gate --full green twice: 165 jobs, then 168 with the smoke, std and
  full clcg corpora under `PLIRON_VERIFY=full`.
- Standalone smoke and std replay under `PLIRON_VERIFY=full`: 0 bad rows.
- Native exact geomean **0.881x** instructions, **0.794x** cycles
  (**0.909 / 0.891** without chars_ascii).
- wasm perturb=8 geomean **0.891**.
- Two regressions since `0efaae88`, both small:
  - native hmget +1.55% instructions, caused by `PLIRON_ARGREMAT`;
  - wasm hashmap +2.0%, cause not found.

## Follow-up (task `task_408712b91659`): neither regression is a code regression

### hmget +1.55% instructions: placement, not ARGREMAT's cost model

ARGREMAT's cost model is not the question. It rematerializes only
one-instruction values (a `stack_addr`, or an `iconst` that one
`movz`/`movn` builds) in place of the one `mov` from a callee-saved
register. hmget's lookup loop has no call sites at all: `run`, SipHash
and hashbrown's probe are inlined into `Bencher::iter`'s closure
(`kernels4mains6_00`). The only calls are `Instant::now`/`elapsed` and
`expect_failed`, outside the loop.

I diffed the phase-0 binaries (default against `PLIRON_ARGREMAT=0`). The
rematerialized arguments change register assignment: the default saves
`x28` too, so the prologue and epilogue grow by one instruction each, the
frame goes from `0x30` to `0x40`, and every block behind them moves
8 bytes. The probe loop's head then needs a two-`nop` alignment pad on
the path the hash code falls through, and the emitter jumps over it:
`mov x17, xzr; b L; nop; nop; L: ldr d18, [x2, x11]`. That is one more
executed instruction per lookup: 1.5M lookups per op, against the
measured 1.67M per op (105.42M -> 103.75M).

`harness/placement.py kernels hmget --copies 4 --cand
argr:PLIRON_ARGREMAT=0`:
- instructions: median **+0.003%**, verdict **placement**. Phase 0 is
  -1.331%; the other three are -0.02..+0.09%.
- cycles: +0.30%, inside its own range [-1.78..+1.08].

No static predicate on the rematerialized value tells this case from the
winning ones. Kept as is.

### wasm hashmap +2.0%: not from this batch, and not new

Each flip below was switched off in turn on `00679e4a`, with its own
module built by `harness/v8/variant.sh`. Each module was timed with
`node bench/wasm/run.mjs LLVM base variant hashmap --perturb=8`. The
`base` module is byte-identical to `parity.py`'s.

| flip off | module B | base vs LLVM | variant vs LLVM |
|---|---:|---|---|
| `PLIRON_WASM_DIV32=0` | 101,636 | +2.0% [1.2..2.6] | +2.0% [1.3..2.5] |
| `PLIRON_WCOAL_VAL=0` | 102,769 | +1.9% [1.5..2.9] | +1.5% [1.1..2.5] |
| `PLIRON_WTREE_EFFECT=0` | 101,557 | +2.0% [1.3..2.6] | +1.8% [1.4..2.6] |
| `PLIRON_WBACKBRIF=0` | 102,169 | +1.7% [1.2..2.7] | +1.8% [1.2..2.3] |
| `PLIRON_WTHREAD=0` | 102,246 | +2.0% [1.2..2.6] | +2.0% [1.2..2.2] |
| `PLIRON_WASM_IFARM=0` | 101,626 | +1.9% [1.2..3.0] | +1.7% [1.1..2.6] |
| `PLIRON_WASM_DATAMERGE=0` | 101,326 | +2.1% [1.5..3.0] | +2.1% [1.8..3.9] |
| `PLIRON_PUNROLL_FNMAX_WASM=0` | 102,752 | +1.9% [1.2..3.2] | +1.8% [1.2..2.9] |
| `PLIRON_WDCE=0` | 101,933 | +2.1% [1.7..2.7] | +2.1% [1.4..2.7] |
| `PLIRON_WIVREBASE=0` | 101,331 | +1.9% [0.9..2.9] | +2.0% [1.2..3.4] |
| `PLIRON_WBRIF=all` | 102,457 | +2.1% [1.2..2.5] | +1.9% [-1.6..7.3] |
| `PLIRON_EGSAFE_I128=0` | — | +2.0% [1.3..2.9] | +1.8% [1.3..2.5] |

The base module is 101,294 B. No flip moves hashmap by more than 0.4%.

Older records show the gap is not new:
- `PARITY.md`'s wasm tables have hashmap at **1.037x** and **1.045x**.
- `ce4f59a9` had +0.9% [0.0..17.5].
- The `0efaae88` -0.1% had a copy range of [-4.8%..+1.0%] and was taken
  at load 8-16. That value was the outlier.

So wasm hashmap has sat about 1-4% behind LLVM for a long time. It is not
a regression from the 2026-12-21/22 batch, and it is left as is.
