# wasm strwork: an i64 division, not limb memory (2026-12-21)

Task: `task_e7a1842536a5`. Commits `636dc11f` (`PLIRON_WASM_DIV64`,
default off) and `0efaae88` (default on).

## The question

`2026-12-21-wasm-strwork-inline-closure.md` left strwork at +7..8%
against LLVM on wasm. It named `dragon::format_exact`'s static
`i32.store` count, 57 against LLVM's 34, and suspected that the
`Big32x40` limbs round-trip through memory where LLVM keeps them in
locals. The question was why: does indexed access defeat `loadfwd`, does
LLVM scalarize the limb array, or is it the `mul_pow2` zero fill?

## Exact executed wasm ops

Static counts mislead here: we inline `mul_pow2`/`mul_pow10` into
`format_exact` and LLVM keeps them out of line, so our function carries
copies that rarely run. Instead, `wasm-interp --trace` counted every
executed wasm op of one `k_strwork(1)` (40,000 formats), per istream
offset. Ranges were attributed to functions by the first offset seen after
each `call $N`, so code entered only through `call_indirect` is charged to
its neighbour.

- Total: ours **389.4M** ops, LLVM **343.9M** (+13.2%).
- Dragon (`format_exact` with `mul_pow2`/`mul_pow10` inlined, against
  LLVM's three functions): 197.5M against 174.1M, **+23.4M**.

Memory ops in that dragon code:

| op | ours | LLVM |
|---|---:|---:|
| `i32.load` | 6.02M | 5.57M |
| `i32.store` | 2.54M | 2.27M |
| `i64.load32_u` | 1.02M | 1.02M |

So the limbs do not round-trip through memory more than LLVM's: the
difference is 0.7M of the 23.4M. LLVM does not scalarize the limb arrays
either. `Big32x40` is `[u32; 40]` indexed by a runtime `size`, and both
compilers keep all five bignums of `format_exact` in the frame.

The excess was i64 arithmetic:

| op | ours | LLVM |
|---|---:|---:|
| `i64.const` | 7.2M | 3.1M |
| `i64.shr_u` | 3.4M | 0.5M |
| `i64.add` | 2.8M | 0.6M |
| `i64.mul` | 2.1M | 1.0M |
| `i64.div_u` | 0 | 0.48M |

All of it sits in one straight-line block that runs five times per call.
It is `div_2pow10(&mut scale.clone(), buf.len())`:
`float_to_decimal_common_exact` passes a 1024-byte buffer, so the bignum is
divided by 10^9 `1024 / 9 = 113` times, limb by limb, each step
`(rem << 32 | limb) / 1_000_000_000`. LLVM's wasm backend emits one
`i64.div_u`. Ours took the magic-number route (`divconst` ahead of the
egraph on wasm, and the egraph's own `arithmetic.isle` rules):
`umulhi.i64`, which wasm lacks, built from four 32-bit products plus the
add/shift fixup. That is about 60 ops per division, and V8
strength-reduces a constant `i64.div_u` on its own.

## The change

`PLIRON_WASM_DIV64` (default on, `=0` off). On a target with no
one-instruction i64 multiply-high (`Target::mulhi64` false: wasm32), an
i64 `udiv`/`urem`/`sdiv`/`srem` by a constant stays a division unless
`divconst` can narrow it to 32 bits. The narrowing (`i % 5` of a bounded
loop counter, parse_only's) still happens. The pipeline sets a per-thread
flag in vendored Cranelift for each function
(`pliron_set_div64_keep`), and the four general i64 rules of
`arithmetic.isle` check it. Native never sets it. Test
`pliron-clif-opt/tests/wasm_div64.rs`: the knob off expands, on keeps,
bounded dividends still narrow, i32 divisions unchanged.

Results:
- wasm kernels (`--perturb=8`, `WASM_PER=1`): strwork **+8.2% -> +2.3%**
  against LLVM, better in all eight copies. The other 15 kernels are within
  their ranges. Geomean 0.896 -> 0.893. The module shrinks by 366 B.
- The wasm corpus of the bench module (2,649 functions), replayed with
  `PLIRON_VERIFY=full --check` with the knob off and on: 2243 ok / 406
  inconclusive both ways.
- `harness/gate.py --full` green.

## What is left on strwork (+2.3%)

The rest is spread thin. The trace puts about +3.6M ops in the strwork
closure itself. It also shows 18M ops in the range after `Chars::count`,
but `Chars::count` itself is about 55 ops a call (40,000 calls); most of
that range is an out-of-line `Big32x40` compare entered through
`call_indirect`. LLVM inlines the count into its callers. The dragon
residual after this change is in the loop shapes:
- `Big::cmp`'s two reversed cursors: ivmerge did not merge them in
  `format_exact`, so the loop carries two pointers and one end test, where
  LLVM's carries one index.
- The bookkeeping around each inlined `cmp`/`sub`: `umax` of the sizes, the
  `< 41` bounds test, and the `Ordering` byte passed through block
  parameters.

None of it is a memory-forwarding or SROA problem.
