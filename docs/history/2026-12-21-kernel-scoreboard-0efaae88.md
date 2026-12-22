# Kernel scoreboard at `0efaae88` (2026-12-21, close of the kernel chapter)

Task: `task_e7a1842536a5`, item 2. This table follows today's sortw and
wasm strwork work (`2026-12-21-sortw-reverse-vec.md`,
`2026-12-21-wasm-strwork-div64.md`). The previous table was at `ce4f59a9`
(`2026-12-21-kernel-scoreboard-ce4f59a9.md`).

## Native (aarch64, M3 Max)

The LLVM and pliron `kernels` bench binaries, three rounds, alternating
which side goes first. Exact retired instructions and cycles per op are
`(I(2N) - I(N)) / N` under `/usr/bin/time -l`. The cycle range is the
minimum and maximum over all pairs of rounds. Load average was 8-16.

| kernel | LLVM ins/op | pliron ins/op | ins x | LLVM cyc/op | pliron cyc/op | cyc x | cyc range |
|---|---:|---:|---:|---:|---:|---:|---|
| arrayvec | 20.15M | 23.53M | 1.168 | 14.45M | 13.44M | 0.930 | [0.924..0.940] |
| chars_alpha | 41.11M | 38.81M | 0.944 | 5.38M | 4.88M | 0.906 | [0.894..0.921] |
| chars_ascii | 48.05M | 24.01M | 0.500 | 33.28M | 3.28M | 0.099 † | [0.097..0.100] |
| chars_mixed | 153.62M | 158.10M | 1.029 | 40.03M | 42.00M | 1.049 | [1.043..1.058] |
| contains_rng | 25.01M | 20.01M | 0.800 | 5.78M | 4.56M | 0.788 | [0.753..0.816] |
| eqbug | 2.45M | 2.10M | 0.857 | 0.29M | 0.32M | 1.096 | [1.091..1.100] |
| fib | 107.33M | 105.49M | 0.983 | 37.60M | 33.37M | 0.888 | [0.878..0.890] |
| hashmap | 479.97M | 465.37M | 0.970 | 148.83M | 144.69M | 0.972 | [0.971..0.993] |
| hmget | 148.95M | 103.88M | 0.697 | 30.10M | 25.85M | 0.859 | [0.838..0.881] |
| iterw | 240.05M | 140.03M | 0.583 | 52.87M | 33.33M | 0.630 | [0.598..0.670] |
| matmul | 101.30M | 120.84M | 1.193 | 22.18M | 22.26M | 1.004 | [0.994..1.008] |
| nbody | 760.34M | 918.11M | 1.207 | 295.02M | 235.94M | 0.800 | [0.792..0.805] |
| parse_only | 5341.00M | 4941.47M | 0.925 | 958.47M | 834.18M | 0.870 | [0.862..0.880] |
| sieve | 103.16M | 77.05M | 0.747 | 31.59M | 31.45M | 0.996 | [0.990..1.005] |
| sortw | 85.27M | 77.42M | 0.908 | 18.33M | 17.54M | 0.957 | [0.949..0.973] |
| strwork | 199.51M | 196.82M | 0.987 | 38.86M | 39.40M | 1.014 | [0.996..1.024] |
| tokenize | 59.51M | 66.40M | 1.116 | 11.13M | 9.80M | 0.881 | [0.873..0.887] |
| varint | 48.32M | 39.67M | 0.821 | 32.36M | 26.23M | 0.811 | [0.801..0.815] |
| varint_postcard | 22.64M | 13.77M | 0.608 | 15.53M | 9.85M | 0.634 | [0.616..0.637] |
| **geomean (19)** | | | **0.872** | | | **0.788** | |
| **geomean without chars_ascii (18)** | | | **0.900** | | | **0.884** | |

† Stock LLVM's `chars_ascii` got slow with the `nightly-2026-12-19`
toolchain (see the `ce4f59a9` table).

Against `ce4f59a9` (0.897x / 0.797x):
- sortw 1.305x -> 0.908x instructions, 1.094x -> 0.957x cycles.
- sieve 0.793x -> 0.747x instructions, 1.052x -> 0.996x cycles.
- eqbug 0.939x -> 0.857x instructions, 1.179x -> 1.096x cycles.
- The rest are unchanged, apart from cycle noise (strwork's cycle range
  was 0.69..1.01 then).

Still behind LLVM in cycles:
- eqbug 1.10x.
- chars_mixed 1.05x.
- strwork 1.01x and matmul 1.00x, both inside their ranges.

## wasm (node, `bench/wasm/run.mjs --perturb=8`, `WASM_PER=1`)

The median over the eight copies is now the mean of the middle two
(`36a5ef3a`), so a 4/4 split reports the layout average.

| kernel | LLVM | pliron | change [copy range] |
|---|---:|---:|---|
| chars_alpha | 3.390ms | 2.972ms | -12.2% [-14.5%..-0.9%] |
| chars_ascii | 1.055ms | 1.042ms | -1.4% [-2.5%..-0.3%] |
| chars_mixed | 12.704ms | 13.315ms | 2.0% [0.4%..7.1%] |
| contains_rng | 5.760ms | 4.931ms | -2.7% [-20.2%..0.5%] |
| eqbug | 0.101ms | 0.092ms | -9.5% [-12.2%..-6.4%] |
| fib | 8.106ms | 7.080ms | -7.4% [-27.0%..18.0%] |
| hashmap | 48.301ms | 48.305ms | -0.1% [-4.8%..1.0%] |
| hmget | 8.169ms | 7.810ms | -4.4% [-5.9%..-4.0%] |
| iterw | 48.164ms | 37.258ms | -22.9% [-23.0%..-22.0%] |
| matmul | 22.611ms | 10.733ms | -52.5% [-54.3%..-52.2%] |
| nbody | 60.383ms | 61.189ms | 1.2% [1.0%..2.2%] |
| parse_only | 278.077ms | 301.752ms | 4.0% [-4.5%..11.1%] |
| sieve | 9.905ms | 8.725ms | -12.1% [-12.8%..-11.3%] |
| sortw | 4.265ms | 4.196ms | -1.2% [-3.0%..-0.6%] |
| strwork | 12.110ms | 12.404ms | 2.7% [0.8%..6.4%] |
| tokenize | 5.474ms | 3.738ms | -31.4% [-32.1%..-30.9%] |
| **geomean** | | | **0.892** |

Against `ce4f59a9`'s 0.913 (taken with the old median):
- strwork +7.6% -> **+2.7%** (`PLIRON_WASM_DIV64`).
- sieve -6% -> -12.1% and sortw +0.6% -> -1.2% (`PLIRON_COUNT_SWAP`).
- parse_only +9.7% -> +4.0%: the same code under the new median. It is
  bimodal on the 4-byte pad: every pad=0 copy is -4.0..-4.8% and every
  pad=1 copy +9.0..+11.1%, with LLVM at 273-274 ms in all eight.

Behind LLVM on wasm:
- parse_only +4.0% (the pad=1 mode only).
- strwork +2.7%, ahead of LLVM in none of the eight copies.
- chars_mixed +2.0%.
- nbody +1.2%, consistent across copies.

## What is left in the kernel chapter

- eqbug native cycles (1.10x).
- chars_mixed on both targets (about 1.05x / +2%).
- parse_only's sensitivity to a 4-byte shift on V8. This is a placement
  question: our loop's speed depends on the shift and LLVM's does not.
- The strwork residuals listed in `2026-12-21-wasm-strwork-div64.md`:
  `Big::cmp`'s two cursors in `format_exact` and the bookkeeping around
  each inlined bignum op.

