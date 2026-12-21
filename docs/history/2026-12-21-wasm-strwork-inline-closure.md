# Wasm `strwork`: the inline decisions are no longer the gap

Date: 2026-12-21
Task: `task_b3d2dd1f4c1e` (main `75e59c12`, release dylib)

## Question

Can a narrow extension of the wasm inline cost model take the bignum helpers
behind `dragon::format_exact` (the hot function of `strwork`) without the
`sieve` regression that stopped the global change? The guess was that
`PLIRON_INLINE_WASM_LEAF` (`nwarm == 0`, `n <= 320`, `callers <= 3`) had
missed them.

## Premise is out of date: LEAF already takes them

The `PLIRON_REMARKS` of the default build show `dragon::div_2pow10`,
`Big32x40::add` and `Big32x40::mul_pow2` inlined; none of them has a reject
remark. The calls into `format_exact` that we still reject:

| callee | reason | n | notes |
|---|---|---:|---|
| `Big32x40::cmp` (`Ord::cmp`) | `score` (t=160); `loopy` when probed free | 558 | over `LEAF_MAX=320`, so the LEAF rule never sees it |
| `Big32x40::sub` | `wasm-growth` | 278 | format_exact has already grown 1995 of 2048 |
| `grisu::format_exact_opt` | `score` | 336 | 3 warm calls |
| `mul_pow10` | `score` | 499 | 5 warm calls |

LLVM's module does the reverse for two helpers. It inlines `cmp` and
`div_rem_upto_16` into `format_exact` and keeps `mul_pow2` as a call (5
sites). We inline `mul_pow2` and keep `cmp` (2 call sites left) and
`div_rem_upto_16` as calls.

## Variants

All rows are `node bench/wasm/run.mjs LLVM A B --perturb=4` (the
all-inlined row uses `--perturb=8` on `strwork`). Load average was 5-7.
LLVM's module is 98,561 B.

| variant | module | strwork | sieve | geomean (16) |
|---|---:|---:|---:|---:|
| default (`cur`) | 110,563 B | +9.5% [5.9..12.8] | -6.2% | 0.914 |
| `PLIRON_INLINE_WASM_LEAF=0` | 107,727 B | **+16.8%** [11.4..18.0] | -5.8% | 0.918 |
| `LEAF_MAX=600` | 113,395 B | +7.9% [5.5..10.8] | -5.6% | 0.912 |
| `LEAF_MAX=600` + `INLINE_PROBE=..Ord3cmp` (cmp inlined) | 113,890 B | +7.8% [4.2..11.5] | -5.8% | 0.912 |
| cmp + `sub` inlined (`GROWTH=4096`, `WASM_GROWTH=4000`, the probe) | 113,890 B | +7.1% [4.5..12.6] (cur +7.6% in the same run) | -6.1% (cur -6.2%) | — |

`PLIRON_INLINE_WASM_GROWTH=3000` alone gives a byte-identical module. The
`sub` rejection comes from the general `PLIRON_INLINE_GROWTH` cap
(`limit * GROWTH_MULT` = 2048), not the wasm cap.

- Turning LEAF off costs 7pp on `strwork`. The `mul_pow2` inline that LLVM
  does not do is not what hurts.
- Making our inline decisions in `format_exact` match LLVM's moves
  `strwork` by about 0.5..1.7pp, inside the run's own range, for +3.3 KB of
  module. `sieve` does not move in any variant, and neither does the
  geomean.

**Verdict: no predicate extension.** Changing the inline cost model has
little left to win on `strwork`, and what it can win is smaller than the
noise.

## Where the gap is

`cpuprof.sh` (1 iteration, 60 reps), self ticks:

| function | LLVM | pliron |
|---|---:|---:|
| `dragon::format_exact` | 924 (+198 in an out-of-line `mul_pow2`) | 1421 (mul_pow2 inlined) |
| strwork closure | 259 | 339 |
| `fmt::write` | 247 | 250 |
| `write_formatted_parts` | 199 | 213 |
| `pad_integral_slow` | 91 | 139 |

On a like-for-like basis `format_exact` is about +300 ticks (1421 against
1122). The disassembly is 3,550 lines against 2,603, with `i32.store` 57
against 34 and `i32.load` 61 against 52 (LLVM uses more
`i64.load32_u`/`i64.store32`: 21/21 against 15/7). `hotw.sh` spreads the
ticks over many limb loads and stores at the `Big32x40` struct offsets (0,
160, 324, 488, 652, 816) plus one `memory.copy`, with no single hot spot.
The remaining gap is code quality in the bignum limb loops: store traffic,
plus the closure and `pad_integral_slow` (+80 and +48 ticks). Inline
economics do not explain it. The next step, if `strwork` matters, is a
per-loop `wasm2wat` diff of `mul_small` / `sub` / the digit loop in
`format_exact` against LLVM's.

## Aside: `parse_only` on wasm

Every run above has `parse_only` at +8.9..9.9% against LLVM, with
`--perturb` ranges from -4.9% to +11%. That range is layout-bimodal (see
`docs/history/2026-11-17-v8-placement.md`). It is not new with today's
commits: the 2026-12-20 audit had +8.4% [-4.6..+12.6] (PARITY.md), and
`PLIRON_BUNROLL_UB` and `CMPCANCEL_SUB` left the wasm module
byte-identical. The parity sessions of 2026-11 had it at 0.99x, so it
regressed somewhere between then and 2026-12-20. That window is still
unbisected.
