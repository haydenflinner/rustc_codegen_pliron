# Kernel scoreboard at `ce4f59a9` (2026-12-21, evening)

Task: `task_b3d2dd1f4c1e`. This is a fresh measurement of both kernel suites
after the day's `parse_only`, `chars_alpha` and `PLIRON_RANGEFOLD_EARLY`
work. The PARITY.md SCOREBOARD tables are from the 2026-12-19 `parity.py`
run (`93db402c`).

## Native (aarch64, M3 Max)

`bench/run.sh` at load 10-12 gave unusable wall times: LLVM's matmul had a
±113% spread and nbody ±136%, and the run does not interleave the two
sides. Its medians are still appended to `bench/history.tsv`. The table
below comes from the same two bench binaries instead: three rounds,
alternating which side goes first, exact retired instructions and cycles
per op as `(I(2N) - I(N)) / N` under `/usr/bin/time -l`. The cycle range is
the minimum and maximum over all pairs of rounds.

| kernel | LLVM ins/op | pliron ins/op | ins x | LLVM cyc/op | pliron cyc/op | cyc x | cyc range |
|---|---:|---:|---:|---:|---:|---:|---|
| arrayvec | 20.15M | 23.53M | 1.168 | 14.44M | 13.61M | 0.942 | 0.931..0.956 |
| chars_alpha | 41.10M | 38.80M | 0.944 | 5.35M | 4.92M | **0.919** | 0.881..0.925 |
| chars_ascii | 48.02M | 24.00M | 0.500 | 33.09M | 3.29M | 0.099 † | 0.099..0.100 |
| chars_mixed | 153.59M | 158.10M | 1.029 | 39.92M | 42.01M | 1.052 | 1.048..1.061 |
| contains_rng | 25.00M | 20.01M | 0.800 | 5.68M | 4.38M | 0.772 | 0.768..0.774 |
| eqbug | 2.45M | 2.30M | 0.939 | 0.29M | 0.35M | 1.179 | 1.169..1.194 |
| fib | 107.34M | 105.47M | 0.983 | 37.86M | 33.56M | 0.886 | 0.867..0.909 |
| hashmap | 480.14M | 465.50M | 0.970 | 149.98M | 147.59M | 0.984 | 0.970..1.006 |
| hmget | 149.00M | 103.92M | 0.697 | 30.12M | 26.18M | 0.869 | 0.849..1.016 |
| iterw | 239.94M | 140.04M | 0.584 | 50.35M | 30.92M | 0.614 | 0.603..0.629 |
| matmul | 101.29M | 120.91M | 1.194 | 22.02M | 23.00M | 1.045 | 0.995..1.065 |
| nbody | 760.61M | 917.83M | 1.207 | 296.91M | 234.25M | 0.789 | 0.770..1.054 |
| parse_only | 5340.14M | 4940.05M | **0.925** | 949.78M | 825.30M | **0.869** | 0.867..0.871 |
| sieve | 103.13M | 81.80M | 0.793 | 31.32M | 32.93M | 1.052 | 1.045..1.056 |
| sortw | 85.25M | 111.28M | 1.305 | 17.74M | 19.40M | 1.094 | 1.075..1.105 |
| strwork | 199.47M | 196.82M | 0.987 | 39.62M | 37.65M | 0.950 | 0.691..1.012 |
| tokenize | 59.51M | 66.39M | 1.116 | 11.02M | 9.80M | 0.889 | 0.867..0.898 |
| varint | 48.30M | 39.68M | 0.822 | 32.38M | 25.97M | 0.802 | 0.777..0.814 |
| varint_postcard | 22.63M | 13.78M | 0.609 | 15.67M | 9.77M | 0.624 | 0.607..0.632 |
| **geomean (19)** | | | **0.897** | | | **0.797** | |
| **geomean without chars_ascii (18)** | | | **0.926** | | | **0.894** | |

† In `bench/history.tsv`, LLVM's `chars_ascii` is 1.55-1.57 ms until
2026-12-19 and 9.0 ms from 2026-12-20 (`b81bc946`) on. That is the
toolchain rebase to `nightly-2026-12-19` (`b0a4e9ae`). The cycle count is
deterministic (IPC 1.45 on 48M instructions), so this is a stock-LLVM
regression on the new nightly, not noise. Our side moved too, from 0.83 ms
(12-19) to 1.15-1.27 ms. Read the row as "LLVM regressed". The honest
summary number is the 18-kernel geomean.

Slower than LLVM in cycles: eqbug 1.18x (0.3M cycles an op, so call
overhead dominates), sortw 1.09x, chars_mixed and sieve 1.05x, matmul
1.045x (its range reaches 0.995). Instruction counts above LLVM's on
faster cycles (nbody, arrayvec, tokenize) are the known count/IPC split:
we retire more and cheaper instructions.

## wasm (node, 16 kernels)

`node bench/wasm/run.mjs <llvm> cur.wasm --perturb=8` at load 8-12. Module
110,563 B against LLVM's 98,561 B (1.122x). Absolute times are inflated by
the load. The ratios agree with three `--perturb=4` runs of the same module
earlier in the evening, whose geomeans were 0.913, 0.914 and 0.912 (the
same module under another name).

| kernel | LLVM | pliron | change [perturb range] |
|---|---:|---:|---|
| chars_alpha | 4.541 ms | 3.994 ms | -11.9% [-14.8..-10.7] |
| chars_ascii | 1.471 ms | 1.438 ms | -0.5% [-2.7..-0.3] |
| chars_mixed | 17.536 ms | 18.385 ms | +2.4% [-0.6..7.3] |
| contains_rng | 4.895 ms | 4.905 ms | +0.4% [-0.7..1.0] |
| eqbug | 0.135 ms | 0.134 ms | -0.8% [-1.3..1.1] |
| fib | 9.487 ms | 8.744 ms | -7.4% [-8.9..-2.0] |
| hashmap | 66.202 ms | 66.472 ms | +0.9% [0.0..17.5] |
| hmget | 11.466 ms | 10.964 ms | -4.6% [-12.1..2.5] |
| iterw | 66.650 ms | 51.974 ms | -22.1% [-22.3..-21.5] |
| matmul | 30.918 ms | 14.704 ms | -52.3% [-52.6..-52.1] |
| nbody | 84.262 ms | 85.130 ms | +1.1% [0.8..1.8] |
| parse_only | 381.919 ms | 415.872 ms | +9.7% [-4.4..10.3] |
| sieve | 13.981 ms | 13.237 ms | -5.4% [-6.1..-4.4] |
| sortw | 6.118 ms | 6.149 ms | +0.5% [0.1..1.3] |
| strwork | 17.177 ms | 18.441 ms | +7.6% [5.3..12.1] |
| tokenize | 7.662 ms | 5.285 ms | -30.8% [-31.8..-30.3] |
| **geomean** | | | **0.913** |

Behind LLVM on wasm: strwork +7.6% (see
`2026-12-21-wasm-strwork-inline-closure.md`: the inline decisions are no
longer the gap) and parse_only +9.7%. parse_only is bimodal in its
perturb range, as in the 2026-12-20 audit (+8.4% [-4.6..+12.6]). On
2026-12-19 a single-layout run gave 0.962. Everything else is within
±2.5% or ahead.

## chars_mixed (closed with documentation)

Native: 1.029x instructions, and 1.02-1.05x cycles depending on load (1.02x
in the quiet runs of `2026-12-21-chars-alpha-attrib.md`, 1.05x here at load
10). `PLIRON_RANGEFOLD_EARLY` does not move it (41.88M -> 41.96M cycles).
The rest is the multi-byte decode's `csel` against a null pointer. The one
rule that removes that `csel` (`PLIRON_UNREACH_PHI_NATIVE`) costs
chars_alpha +26% and chars_ascii +53% cycles, so it stays off. wasm: +2.4%,
and the perturb range crosses zero.
