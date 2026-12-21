# Wasm `contains_rng` (+14.0% -> +0.6%) and `strwork` (+12%) attribution

Date: 2026-12-21
Task: `task_4a7a6bd991e5`

## 1. `contains_rng`: `cparm` broke `PLIRON_PUNROLL_COUNTED_WASM=4`

`harness/v8/hotloops.sh` showed 100% of `k_contains_rng` ticks inside a
single un-unrolled loop (`mc 0x02a4..0x0358`, 46 insns), with **80.9%** of
ticks on 4x TurboFan-unrolled per-element `cmp w24, w21; b.eq` exit checks.

Tracing `k_contains_rng::{closure#0}` across the CLIF pipeline revealed:
- **After `licm`**: `block32(v74, ..., v218, v223, v231)` carried both the
  0-based offset `v218` and the stepped pointer `v223` (`base + off`), with
  latch compare `icmp eq (v223 + 4), v231`.
- **After `cparm` (34)**: `webmerge` kept `v218` and replaced `v223` with
  `v243 = iadd v218, v12` (where `v12 = black_box(ptr)` is loop-invariant),
  turning the latch compare into `icmp eq ((v218 + v12) + 4), v242`.
- **`punroll`** (`PLIRON_PUNROLL_COUNTED_WASM=4`, originally built for
  `contains_rng`) then bailed out with `no counting test` because neither
  `affine_param` nor `resolve_affine` matched `(p + inv) + d`.

### Rejected probe: `PLIRON_WM_KEEPPTR`

Sorting non-const-seeded slots first in `webmerge_ctx` when `!keep_count`
did not fix `contains_rng` (`+13.9%`) and regressed `matmul` from `-52.4%`
to `-3.1%` (`10.167 ms -> 21.035 ms`, module `107,015 -> 107,307 B`, geomean
`0.924 -> 0.963`). Reverted immediately.

*(Diagnostic check: `PLIRON_CPARM=0` alone restored `punroll` on `block32`,
moving `contains_rng` from `+14.0% [14.0..14.0%]` to `+0.1% [-0.2..0.4%]`,
`matmul` `-52.4% -> -53.6%`, `tokenize` `-33.2% -> -33.3%`, `strwork`
`+12.1% -> +12.0%`, module `-1,024 B`.)*

### Fix: `PLIRON_PUNROLL_BASEINV` (`pliron-clif-opt/src/punroll.rs`)

Adds `base: Option<Value>` on `Cnt` and a shared `affine_with_inv` helper
called by both the chain matcher (`run_loop` path) and `latch_count` when
`eq == true` (`IntCC::NotEqual` continue test). It matches `(p + base) + d`
and `base + (p + d)` where `base` is defined outside the loop body and
dominates every entry edge of `h`.

Soundness: in `guard`, `a0 = p0 + base + d` (mod `2^w`); `ok1 = a0 u< bound`
and `ok2 = (bound - a0) u> (k - 2) * step` ensure `a0 + j * step < bound`
with no wrap for every interior copy `0..=k-2`. `guard_cap`,
`exact_max_trips`, `known`, and the `Ranges` floor bail when
`cnt.base.is_some()`.

Unit test: `punroll::tests::affine_with_inv_matches_cparm_ptr_latch`
(positive cases for `ptr` and `ptr + 4`; negative case rejecting a
loop-variant base).

### Measurements (`PLIRON_PUNROLL_BASEINV=1`)

- **Wasm 16 kernels (`node bench/wasm/run.mjs --layouts=3`)**:
  - **`contains_rng`**: **`+13.7% [13.6..13.9%] -> +0.6% [0.6..1.0%]`**
    (**`-13.1 pp`**).
  - **Geomean (16)**: **`0.920 -> 0.914`** (**`-0.6 pp`**).
  - Module size: `107,015 B -> 107,865 B` (`+850 B`).
  - All other 15 kernels clean: `matmul -52.4%`, `tokenize -32.3%`,
    `iterw -22.8%`, `fib -7.4%`, `sieve -5.4%`, `hmget -4.5%`,
    `parse_only -4.1%`, `chars_ascii -2.4%`, `eqbug -0.5%`,
    `chars_mixed 0.0%`.
- **Native `appbench-ext` 5/5 (3 rounds)**:
  - `geomean`: `wall 1.034x · ins 1.076x · cyc 1.022x` (vs `1.030 / 1.076 /
    1.027x` base; `petgraph_alloc 1.126x -> 1.121x` ins, `1.079x -> 1.033x`
    cyc).
- **Native `heldout` 8/8 (`placement.py --no-exact --copies 2 --rounds 5`)**:
  - 0/8 real instruction losses (`blake3-scalar +0.084%`, `pulldown-cmark
    +0.065%`, `regex +0.044%`, `rust-compression +0.086%`,
    `rust-html-rewriter -0.068%`, `rust-protobuf -0.031%`).
  - Note: `blind-sig` and `rust-json` `__TEXT,__text` are **byte-identical**
    between `base` and `baseinv` (their `-1.645%` / `+1.33%` readings were
    noise under load); only `regex` differed.
- **Corpora (`PLIRON_VERIFY=full --check`)**:
  - `smoke`: 4,155 fns — `3,802 ok`, `353 inconclusive`, 0 mismatch/panic.
  - `std`: 4,075 fns — `3,632 ok`, `443 inconclusive`, 0 mismatch/panic.

## 2. `strwork`: attributed to `dragon::format_exact` inlining (no flip)

`harness/v8/cpuprof.sh` (pliron `3,742` vs LLVM `3,234` ticks, `+508` ticks)
and `PLIRON_REMARKS` on wasm pinpoint the entire gap:

| Callee | pliron WAT | LLVM WAT | self ticks | Rejection reason |
|---|---:|---:|---:|---|
| `dragon::format_exact` | 2,302 | 2,600 | 1,403 vs 1,175 (+228) | — |
| `dragon::div_2pow10` | 445 | inlined | **199** (5.3%) | `reject (score) n=188 t=160` (`WASM_COLD=160`) |
| `Big32x40::add` | 318 | inlined | **57** (1.5%) | `reject (score) n=299 t=160` (`WASM_COLD=160`) |
| `Big32x40::mul_pow2` | 689 | 298 | 287 vs 265 (+22) | `reject (loopy) n=159 t=160` (`LOOPY=100`, x10) |

Variant probes (`node bench/wasm/run.mjs --layouts=3`):

| Variant | `strwork` vs LLVM | Module bytes | Notes |
|---|---:|---:|---|
| `base` | `+11.5..+12.4%` | `107,015 B` | — |
| `PLIRON_INLINE_WASM_COLD=200` | `+11.4%` | `107,157 B` | `+142 B` |
| `PLIRON_INLINE_WASM_COLD=320` | `+11.2%` | `110,374 B` | `+3.4 KiB` |
| `PLIRON_INLINE_LOOPY=160` | `+7.5%` | `111,522 B` | `+4.5 KiB` (same as `LOOPY=0`) |
| `PLIRON_INLINE_LOOPY=0` | `+8.8%` | `111,522 B` | `+4.5 KiB` |
| `LOOPY=160 + WASM_COLD=200` | `+6.9%` | `111,022 B` | `+4.0 KiB` |
| `LOOPY=0 + WASM_COLD=320` | **`+4.5%`** | `116,925 B` | **`sieve -5.5% -> +2.6%` (+8.1 pp)**, geomean `0.921 -> 0.920` |

Verdict: **do not flip global `LOOPY`/`WASM_COLD`** — `LOOPY=0 + WASM_COLD=320`
cuts `strwork` by 7 pp but regresses `sieve` by `+8.1 pp`, grows the wasm
module by `+9.9 KiB` (+9.3%), and leaves the 16-kernel geomean flat (`0.920`).
A future targeted fix should address `Big32x40::mul_pow2`'s 689-line / 8-loop
wasm lowering (vs LLVM 298 lines / 2 loops) or `format_exact`-specific cold
callsite inlining without expanding `sieve`.
