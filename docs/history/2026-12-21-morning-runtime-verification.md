# Morning runtime verification at `2d8e925e` (macOS `aarch64`)

Date: 2026-12-21
Measured backend: **`2d8e925e`** (`nightly-2026-12-19`, release dylib,
`aarch64-apple-darwin`)
Previous full runtime baseline:
[`2026-12-20-parity-refresh-1fab892e.md`](2026-12-20-parity-refresh-1fab892e.md)
(`1fab892e`).

Combines the full overnight stack on `origin/main`, including:
`PLIRON_INLINE_TWOPASS` (`=4`, `MODE=2`, `T=170`, `SPEC`, `NOSAVE`, `SLOTMEM`,
`WARMCALL=0`, `FANIN`, `ZERO_WARM`, `INVAL`), `PLIRON_EPIMERGE=5`,
`PLIRON_BCHECK_SKIP_REVSUB`, `PLIRON_BCHECK_COLDEXIT`,
`PLIRON_EQTREE_SWITCHMAP`, `PLIRON_SROA_NO_PINCOPY_GAP` (restored under
`SRETNOSYNC`), `PLIRON_IRCOMPACT_POSTINLINE`, `PLIRON_CHUNK` (≥4,096-item cgu-1
crates), `PLIRON_MEMCPYOPT_PW_LOOP`, `PLIRON_DEMANDED_BOR`, `PLIRON_PLACE_OPT`,
`PLIRON_LOCAL_STORE_DSE`, `PLIRON_IVSCALE`, `PLIRON_UNREACH_PHICMP`,
`PLIRON_EDGESEL_CMP`, `PLIRON_VEC_LOADFWD`, `PLIRON_VSIMD_FMINMAX`,
`PLIRON_BITCAST_FOLD`, `PLIRON_MEMFAST_COMPACT`, `PLIRON_JT_REUSE_PARAM`,
`PLIRON_PUNROLL_MAX=2`, `PLIRON_TAILMERGE_STORE`, and packed 16 B `regalloc2`
`Flow` arcs.

## Master summary (`1fab892e` -> `2d8e925e`)

| Suite | `1fab892e` (2026-12-20) | **`2d8e925e` (2026-12-21)** | Delta |
|---|---|---|---|
| `heldout` 8/8 `wall / ins / cyc` (single layout, 5 rounds) | `1.036x / 1.007x / 1.030x` | **`0.996x / 1.000x / 1.006x`** | `-4.0 / -0.7 / -2.4 pp` |
| `heldout` 8/8 `wall / ins / cyc` (4-phase placement med, 5 rounds) | — | **`0.999x / 1.002x / 0.993x`** | `p0..p36` all within `±0.9 pp` wall |
| `heldout` 8/8 total `__text` | `3,825,984 B` (`1.141x`) | **`3,717,248 B` (`1.109x`)** | **`-108,736 B` (`-3.2 pp`)** |
| `appbench-ext` 5/5 `wall / ins / cyc` (5 rounds, 5/5 OK) | `1.048x / 1.112x / 1.042x` | **`1.030x / 1.076x / 1.027x`** | **`-1.8 / -3.6 / -1.5 pp`** |
| `wasm` 16 kernels (single layout) | `0.969x` *(carried `b81bc946`)* | **`0.919x`** | **`-5.0 pp`** |
| `wasm` 16 kernels (`--perturb=4`) | — | **`0.937x`** | 4 shifted V8 layouts |
| `wasm` bench module size | `~109 KiB` (`1.142x`, *carried*) | **`107,015 B` (`1.086x`)** | **`-5.6 pp`** vs LLVM `98,561 B` |

*(No fresh `bench/run.sh` native kernel sweep or `ctime-v3` run in this task;
all measured rows above are fresh at `2d8e925e`.)*

## 1. `lz4_roundtrip` residual spill check at `1.127x`

Verdict: **no hot-loop `Err`-payload spill cascade remains; diminishing returns.**

- `lz4_flex::block::decompress_safe::decompress` at `2d8e925e`:
  - `3,616 B`, 901 insns, `sub sp, sp, #0xd0` (`208 B` frame), 16 frame slots,
    `ldur=30, stur=28, ldr=14, str=25, ldp=18, stp=22` (39 sp/x29 loads,
    44 sp/x29 stores total; loads by quarter `[0, 15, 12, 12]`, stores
    `[8, 14, 5, 17]`).
  - Inspecting the mid-function stack ops (e.g. idx `242..260`, `311..328`)
    shows **every pair wraps a slow-path `bl _memcpy` call** (`1000500e8`,
    `1000501f8`): saving/reloading caller-saved registers `x1, x30, x17, x15,
    x14, x3, x13` and rematerializing constants (`-1`, `64`, `2`). The fast
    copy path (`str q1, [x2, x19]`, etc.) has no spills.
- `compress_internal` is already smaller than LLVM (`1,776 B / 444 insns /
  #0xa0` vs `1,984 B / 496 insns / #0xc0`, and `1,808 B / 444 insns` vs
  `1,936 B / 484 insns`).
- LLVM inlines `decompress` into `appbench_ext::main` (`9,852 B`); pliron keeps
  it out-of-line.
- Runtime is at parity (`0.998x` wall, `0.996x` cycles, `1.127x` ins vs LLVM);
  the remaining ~1 pp above `PATHWIN=0` (`1.117x`, `3,504 B`) plus out-of-line
  `decompress` and slow-path `bl _memcpy` saves is honest residual work.

## 2. `bench/appbench-ext` 5/5 (5 interleaved rounds, 5/5 checksums OK)

| Workload | `1fab892e` ins | LLVM ms | pliron ms | wall | ins | cyc |
|---|---:|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | 1.252x | 23.58 | 23.53 | **0.998x** | **1.127x** | **0.996x** |
| `fft_f64` | 1.063x | 25.86 | 27.80 | 1.075x | **1.060x** | 1.073x |
| `petgraph_alloc` | 1.190x | 6.86 | 7.47 | 1.089x | **1.126x** | 1.079x |
| `bigint_modpow` | 1.060x | 19.31 | 19.38 | 1.003x | **1.059x** | 1.001x |
| `chacha_arx` | 1.012x | 27.89 | 27.64 | **0.991x** | 1.012x | **0.989x** |
| **Geomean (5)** | **1.112x** | — | — | **1.030x** | **1.076x** | **1.027x** |

## 3. `bench/heldout` 8/8 (`ab.py`, 5 interleaved rounds vs LLVM)

### Single layout + `__text` sizes (direct comparison to `1fab892e`)

| Program | wall | ins | cyc | LLVM `__text` | pliron `__text` | SIZ | `Δ` vs `1fab892e` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `blake3-scalar` | 1.052x | 1.007x | 1.053x | 231,088 B | 233,648 B | 1.011x | 0 B |
| `blind-sig` | **0.980x** | **0.995x** | 1.063x | 381,040 B | 434,224 B | 1.140x | -9,536 B |
| `pulldown-cmark` | 1.006x | 1.006x | **0.956x** | 333,040 B | 383,088 B | 1.150x | -11,520 B |
| `regex` | 1.000x | **0.994x** | 1.011x | 598,064 B | 654,256 B | 1.094x | -15,680 B |
| `rust-compression` | 1.042x | **0.990x** | 1.019x | 652,208 B | 753,328 B | 1.155x | -27,264 B |
| `rust-html-rewriter` | 1.018x | 1.053x | 1.011x | 587,120 B | 646,960 B | 1.102x | **-29,696 B** |
| `rust-json` | **0.970x** | **0.999x** | **0.999x** | 316,336 B | 344,240 B | 1.088x | -11,072 B |
| `rust-protobuf` | **0.909x** | **0.962x** | **0.944x** | 253,808 B | 267,504 B | 1.054x | -3,968 B |
| **Geomean / Total** | **0.996x** | **1.000x** | **1.006x** | **3,352,704 B** | **3,717,248 B** | **1.109x** | **-108,736 B** |

### 4-phase placement control (`PLIRON_PLACE_PHASE=0,12,24,36`, 5 rounds, load 28.7)

| Program | wall med `[range]` | ins med `[range]` | cyc med `[range]` |
|---|---|---|---|
| `blake3-scalar` | `1.038x [1.033..1.044]` | `1.005x [1.005..1.007]` | `1.012x [0.996..1.023]` |
| `blind-sig` | `0.982x [0.981..0.989]` | `0.998x [0.997..0.999]` | `1.015x [1.008..1.029]` |
| `pulldown-cmark` | `1.011x [1.007..1.013]` | `1.006x [1.005..1.009]` | `1.010x [1.004..1.013]` |
| `regex` | `1.006x [0.993..1.064]` | `0.996x [0.994..0.997]` | `1.018x [0.992..1.037]` |
| `rust-compression` | `1.041x [1.030..1.044]` | `0.991x [0.990..0.991]` | `1.022x [1.012..1.035]` |
| `rust-html-rewriter` | `1.029x [1.012..1.048]` | `1.051x [1.049..1.057]` | `0.992x [0.989..1.008]` |
| `rust-json` | `0.989x [0.982..1.019]` | `1.000x [0.999..1.001]` | `0.938x [0.912..1.010]` |
| `rust-protobuf` | `0.901x [0.886..0.924]` | `0.966x [0.964..0.968]` | `0.940x [0.937..0.950]` |
| **Geomean (medians)** | **`0.999x`** | **`1.002x`** | **`0.993x`** |

Per-phase geomeans: `p0` `0.996 / 1.001 / 1.002x`, `p12` `1.000 / 1.002 /
0.989x`, `p24` `1.009 / 1.002 / 0.992x`, `p36` `0.999 / 1.002 / 0.995x`.
*(Notice `blake3-scalar` `1.052x -> 1.038x` wall and `1.053x -> 1.012x` cyc,
and `blind-sig` `1.063x -> 1.015x` cyc under 4-phase control.)*

## 4. `bench/wasm` (16 kernels, node/V8, release dylib)

Module size: LLVM `98,561 B`, pliron **`107,015 B` (`1.086x`)**.

| Kernel | single layout | `--perturb=4` `[range]` |
|---|---:|---:|
| `chars_alpha` | +5.7% | +7.0% `[+6.3..+8.9%]` |
| `chars_ascii` | -1.7% | -2.6% `[-3.2..-0.3%]` |
| `chars_mixed` | -3.2% | +4.9% `[+1.0..+7.3%]` |
| `contains_rng` | +13.8% | +14.1% `[+12.8..+17.5%]` |
| `eqbug` | -0.6% | +0.1% `[-1.5..+4.4%]` |
| `fib` | -7.0% | -6.5% `[-7.8..-6.1%]` |
| `hashmap` | +0.2% | +2.0% `[+0.5..+2.2%]` |
| `hmget` | -4.7% | -3.9% `[-4.8..-3.8%]` |
| `iterw` | -22.6% | -23.2% `[-23.6..-21.7%]` |
| `matmul` | -51.6% | -52.3% `[-52.5..-52.2%]` |
| `nbody` | +1.0% | +1.1% `[+0.7..+1.8%]` |
| `parse_only` | -2.2% | +10.4% `[-3.4..+10.6%]` |
| `sieve` | -5.5% | -5.9% `[-14.4..-4.8%]` |
| `sortw` | -0.4% | -0.1% `[-2.1..+4.3%]` |
| `strwork` | +9.6% | +16.6% `[+16.1..+16.8%]` |
| `tokenize` | -32.7% | -31.0% `[-31.9..-30.4%]` |
| **Geomean (16)** | **`0.919`** | **`0.937`** |

## What remains

- `appbench-ext`: `petgraph_alloc` (`1.126x` ins, `1.089x` wall), `fft_f64`
  (`1.060x` ins, `1.075x` wall), `lz4_roundtrip` (`1.127x` ins, `0.998x` wall —
  diminishing returns).
- `heldout`: `rust-html-rewriter` (`1.051x` ins, `0.992x` cyc, `1.029x` wall),
  `blake3-scalar` (`1.005x` ins, `1.038x` wall), `rust-compression` (`0.991x`
  ins, `1.041x` wall).
- `wasm`: `strwork` (`+16.6%`), `contains_rng` (`+14.1%`), `parse_only`
  (`[-3.4..+10.6%]` V8 alignment spread).
