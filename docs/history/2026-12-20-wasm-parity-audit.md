# 2026-12-20 — Wasm Parity Audit (`b501155d`, `nightly-2026-12-19`, LLVM 23.1.8)

Measurement-only audit of wasm32 runtime (`--perturb=8` in V8/node), `+simd128`
lowering quality, and `wasmbench.wasm` / `kernels-wasm` `SIZ` breakdowns on
macOS `aarch64` at `b501155d` (release dylib + `tools/pliron-wasm-ld`,
`-Zbuild-std=std,panic_abort`). No compiler passes were modified.

## 1. Runtime & Module Size (`node bench/wasm/run.mjs --perturb=8`)

- **Module size**: LLVM **`98,561 B`** vs pliron **`112,518 B`** = **`1.142x` (`+13,957 B`)** *(Round 20 `e5d6bd47`: `97,403` vs `110,958 B`, `1.139x`)*.
- **Geomean (16 kernels, `--perturb=8`)**: **`0.959x`** (`4.1%` faster than LLVM 23.1.8; *Round 20 single-layout: `0.922x`*).

| kernel | LLVM ms | pliron ms | change (`--perturb=8` range) |
|---|---:|---:|---|
| `matmul` | 22.046 | 10.500 | **−52.4%** `[−52.7%..−52.3%]` |
| `tokenize` | 5.463 | 3.745 | **−31.5%** `[−32.3%..−29.8%]` |
| `iterw` | 48.093 | 37.229 | **−22.3%** `[−22.9%..−22.2%]` |
| `fib` | 6.732 | 6.228 | −7.4% `[−7.7%..−1.9%]` |
| `sieve` | 9.936 | 9.451 | −5.1% `[−6.3%..+2.2%]` |
| `hmget` | 8.209 | 7.835 | −4.7% `[−5.1%..−4.4%]` |
| `sortw` | 4.260 | 4.190 | −1.1% `[−2.3%..−0.3%]` |
| `eqbug` | 0.097 | 0.097 | −0.7% `[−1.3%..−0.0%]` |
| `hashmap` | 47.328 | 47.592 | +0.6% `[−0.3%..+1.5%]` |
| `nbody` | 60.002 | 60.585 | +1.0% `[+0.4%..+1.3%]` |
| `chars_mixed` | 12.457 | 13.115 | +2.8% `[+0.0%..+6.9%]` |
| `chars_alpha` | 3.289 | 3.560 | +7.8% `[+6.6%..+55.7%]` |
| `parse_only` | 271.748 | 292.759 | +8.4% `[−4.6%..+12.6%]` *(placement-sensitive)* |
| `strwork` | 12.286 | 13.849 | **+12.8%** `[+10.3%..+15.7%]` |
| `contains_rng` | 3.508 | 3.960 | **+12.9%** `[+12.4%..+13.2%]` |
| **`chars_ascii`** | 1.049 | 1.658 | **+59.0%** `[+56.0%..+59.9%]` |

Mechanism note on the two biggest non-placement regressions:
- `k_chars_ascii` (`+59.0%`): LLVM emits `718` insns (`12` `loop`s, specialized fast paths) vs pliron `368` insns (`0.51x`, single generic loop with `i32.store`).
- `k_contains_rng` (`+12.9%`): LLVM emits `1,010` insns (`60` `i32.le_u`, `42` `i32.and`, `38` `i32.load`) vs pliron `313` insns (`0.31x`).

## 2. Wasm SIMD128 Lowering Audit (`-C target-feature=+simd128`)

**Verdict: NOT scalarized — emits real `v128` ops — but severely degraded by linear-memory stack-frame bouncing.**

Standalone `no_std` probe (`core::arch::wasm32` intrinsics + two autovec loops, compiled with `--target wasm32-unknown-unknown -C target-feature=+simd128`):

| function | LLVM lines / `sp` refs / `v128` ops | pliron lines / `sp` refs / `v128` ops | notes |
|---|---|---|---|
| `simd_add_mul` | 42 / 0 / 6 | **101 / 3 / 24 (`4.0×`)** | 64 B `__stack_pointer` frame; every `v128` load/op/store bounces through `[sp + 0/16/32/48]` |
| `simd_dot_sum` | 50 / 0 / 10 | **139 / 3 / 34 (`3.4×`)** | same per-op stack round-trip |
| `simd_swizzle_mask` | 7 / 0 / 4 | **47 (`6.7×`) / 3 / 13 (`3.25×`)** | same per-op stack round-trip |
| `autovec_add_i32` | 159 / 0 / 4 (`i32x4.add`) | **71 / 0 / 0** | stays 100% scalar (no wasm `simd128` autovec on this loop) |
| `autovec_dot_f32` | 134 / 0 / 0 | 71 / 0 / 0 | both scalar |

Mechanism notes:
1. `pliron-wasm/src/lib.rs:651–685` (`vw_intrinsic`) maps 24 wasm32/LLVM vector intrinsics cleanly to native `v128` ops.
2. In `simd_add_mul`, every `v128.load` is immediately followed by `v128.store [sp+0]; v128.load [sp+0]; local.set`, pointing at unpromoted `v128` allocas (`sroa`/`slotprom` or `v128` ABI pass-through slots).
3. `wpeep` explicitly treats `v128` locals as opaque (`pliron-wasm/src/lib.rs:1515, 1978, 2545, 3833`), preventing local forwarding/elision once lowered.

## 3. Wasm `SIZ` Breakdown

### `wasmbench.wasm` (`98,561` → `112,518 B`, **`+13,957 B`**, `1.142x`)

| section | LLVM B (count) | pliron B (count) | delta | ratio | share of gap |
|---|---:|---:|---:|---:|---:|
| **`Code`** | 77,535 (159) | 89,223 (168) | **+11,688 B** | 1.151x | **83.7%** |
| `Custom` (names) | 11,452 | 12,623 | +1,171 B | 1.102x | 8.4% |
| `Data` | 8,871 (2) | 9,866 (2) | +995 B | 1.112x | 7.1% |
| other sections | 703 | 806 | +103 B | 1.147x | 0.7% |

All `Code` bloat sits in **`[1024, 4096)`**: LLVM `13` fns (`21,628 B`) vs pliron **`25` fns (`39,177 B`, `+17,549 B`)**; `[4096, ∞)` is `−4,103 B` (`dlmalloc` split/outlined) and `[0, 1024)` is net `−1,780 B`. Top individual inflations: `dragon::format_exact` (`6,156 → 7,681 B`, `+1,525 B`), `k_hmget` (`1,428 → 2,268 B`, `+840 B`), `smallsort` (`2,235 → 2,976 B`, `+741 B`), `grisu::format_shortest` (`1,788 → 2,496 B`, `+708 B`).

### `kernels-wasm` (`Code`: `27,414` → `32,372 B`, **`+4,958 B`**, `1.181x`)

LLVM has `35` functions, pliron has `46` (`16` pliron-only = `12,725 B`, mostly outlined closures such as `smallsort` `2,976 B`, `k_hashmap` closure `2,467 B`, `reserve_rehash` `1,679 B`, `k_strwork` closure `1,363 B`, `k_tokenize` `1,085 B`).

Top bloated shared functions all exhibit **2–3.7× duplication & `local.get`/`local.set`/`block`/`br` churn**:
- `k_hmget` (`+933 B`, `1.65x`, `694 → 1,221` insns): SipHash doubled (`i64.rotl 28→58`, `i64.xor 35→67`, `i64.const 60→111`, `block 17→35`).
- `k_matmul_prep` (`+830 B`, `2.62x`, `165 → 616` insns, `3.73×`): `local.get 16→130`, `local.set 5→73`, `block 5→41`, `br 36`, `f64.const/f64.store 17`.
- `k_chars_mixed` (`+487 B`, `1.65x`, `338 → 653` insns, `1.93×`): `block 13→33`, `br 7→27`.
- `k_chars_alpha` (`+455 B`, `1.60x`).
- `matmul` (`+391 B`, `2.37x`, `147 → 374` insns, `2.54×`): `f64.load 3→13`, `f64.mul 6` (explains the `−52.4%` runtime win on `matmul`).
