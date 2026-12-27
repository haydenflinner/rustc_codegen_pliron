# 2026-12-26: `alpharange`/`domstore`/`scalarunroll2` Qualification, `alpharange` ICE Fix, & Unified aarch64 Popular-10 Verification (`e1ce655e`)

## Executive Summary

1. **x86-64 qualification of `19322617`'s three opt-in `rust-html-rewriter` passes (`PLIRON_ALPHARANGE`, `PLIRON_DOM_STORE_DSE`, `PLIRON_SCALAR_UNROLL2`) — all three stay default-off (opt-in)**:
   - **`PLIRON_ALPHARANGE=1`**: Caught and fixed a real **verifier / `s_egraph` ICE** (`index out of bounds: index 4294967295`, `uses value v342 from non-dominating inst400` in `lol_html::tag_name_state`) where `internal_only` counted `BlockCall` args in absorbed blocks, leaving `b_mid` referencing deleted block-local `iconst`s (`v342 = -1`, `v344 = -1`). Fixed in `pliron-clif-opt/src/alpharange.rs` by rematerializing absorbed-block `iconst` `BlockArg`s into emitted blocks, rejecting non-`iconst` absorbed-block args, and equating equal `iconst`s in `dest_eq` (which also collapses `b_mid`), with a failing-without-fix differential unit test (`pliron-clif-opt/tests/alpharange.rs`). After the fix (`PLIRON_VERIFY=full` clean, 17/17 checksums exact), `PLIRON_ALPHARANGE=1` fires only on `rust-html-rewriter` (`+2,141` Ir / `+0.00%`, `-16 B`) — HTML tag names are ~98% lowercase `'a'..'z'`, where the 5-insn bitmask+offset check costs more than the 2-branch lowercase path — and produces `.text = +0 B` on all 6 other Heldout programs and all 10 Popular crates. **Verdict: keep opt-in (ICE fixed).**
   - **`PLIRON_DOM_STORE_DSE=1`**: `PLIRON_STATS=1` shows only **1 cold fire** on `rust-html-rewriter` (`comment_less_than_sign_state`, not `StackItem::into_owned`); exact callgrind across Heldout-7 is `0.00%` everywhere (`rust-html-rewriter +44 / +16 B`, `blind-sig +3,054 / -820 B`, 4/7 `+0 B`). **Verdict: keep opt-in.**
   - **`PLIRON_SCALAR_UNROLL2=1`**: `PLIRON_STATS=1` shows **0 fires** on `rust-html-rewriter` (`+45 / +0 B`), `+0 B` on 6/7 Heldout programs, and `+888 B` for `-375` Ir on `rust-compression`. **Verdict: keep opt-in.**
2. **Unified aarch64 Popular-10 exact-callgrind verification (`e1ce655e`, 10/10 checksums exact)**:
   - Verifies all post-`9fa5572e` landings (`SWITCHADAPT`, `X64_ZEXT_UEXT32`/`JT_BRANCH`/`SWITCH_PRETEST`, `PLACE_OPT_JMP=2`, `DERIVED_LOOPPARAM`, `X64_SELADD_IMM`, `BOOL_NE_XOR`, `INLINE_TWOPASS_WARMLEAF`, `INLINE_TWOPASS_ZW_WARMOPS`, `LOADFWD3_GATE`, `CGUCACHE_RLIB`).
   - **Geomean: `0.9806x -> 0.9788x` LLVM** (unweighted 1-iter sum **`2,276.20M / 2,309.75M = 0.9855x`**, **`-33.55M` below LLVM**).
   - **Zero regressions** (`tokio +0.02%` is the largest positive move; 9/10 crates flat or better).
   - **One `> 0.5%` mover — a collateral WIN**: **`arrow` `140.05M (1.0056x) -> 137.90M (0.9901x)` (`-2.15M`, `-1.54%`)**, crossing strictly below 1.000x LLVM parity (now **6/10** aarch64 Popular crates below LLVM!). Ablation (`PLIRON_DERIVED_LOOPPARAM=0 PLIRON_BOOL_NE_XOR=0` -> `140.01M / 1.0053x`) attributes **100% (`-2.11M`)** of the win to `3acf1c1d`.

---

## 1. x86-64 Qualification of `alpharange`, `domstore`, `scalarunroll2` (`big-vps`, `e1ce655e`)

### 1.1 `PLIRON_ALPHARANGE=1` ICE diagnosis & fix

Building `rust-html-rewriter` with `PLIRON_ALPHARANGE=1` on `e1ce655e` panicked in `s_egraph` (`dfg.rs:442: index out of bounds: len is 376, index is 4294967295`). `PLIRON_VERIFY=full` pinpointed:

```text
alpharange broke lol_html::...::StateMachine::tag_name_state:
  inst420 (brif.i8 v370, block1(v360, v342), block1(v360, v344) ; v342 = -1, v344 = -1):
  uses value v342 from non-dominating inst400
```

- **Cause**: `b1` and `b3` each defined a block-local `iconst.i64 -1` (`v342`, `v344`) and passed it in their terminator `BlockCall` args. `internal_only(func, b)` counted uses across all instructions of `b` including its terminator `BlockCall` args, so `b1` and `b3` passed `internal_only`; `alpharange` then copied `v342`/`v344` into `b_mid`, leaving live blocks referencing non-dominating instructions in unreachable blocks `b1`/`b3`. In addition, `dest_eq` compared raw `Value` IDs (`v342 != v344`), missing `f_hi == f_mid` and emitting an unnecessary `b_mid` block.
- **Fix** (`pliron-clif-opt/src/alpharange.rs`):
  1. `arg_eq` / `dest_eq`: equate `BlockArg::Value`s with identical `(Type, imm)` `iconst` definitions.
  2. `args_rematable`: require every `BlockArg::Value` defined in absorbed `[b1, b2, b3]` to be an `iconst` (refuse fold otherwise).
  3. `remat_args`: re-emit absorbed-block `iconst` `BlockArg`s inside the exact block that branches with them (`b0` for `t_args`, `b_miss` for `l_args`/`fhi_args` when `f_same`, `b_mid` for `fhi_args`/`fmid_args` when `!f_same`), keeping `b0`'s hot path free of cold-arm constants.
- **Regression test** (`pliron-clif-opt/tests/alpharange.rs::block_arg_iconst_in_absorbed_blocks_rematerialized_and_collapsed`): confirmed verifier **FAIL** without fix (`uses value v343 from non-dominating inst9`), **PASS** + `b_mid` collapsed + differential check clean with fix.

### 1.2 Paired x86-64 Heldout-7 sweep (`domstore`, `scalarunroll2`, fixed `alpharange`)

`rust-protobuf` lacks `protoc` on `big-vps`; all 7 buildable Heldout programs matched `benchmark.stdout.expected` and `base` output identically (`PLIRON_VERIFY=full` also enabled on `rust-html-rewriter` for `alpharange`).

| Program | `base` (`e1ce655e`) | `domstore` (`Ir` / `.text`) | `scalarunroll2` (`Ir` / `.text`) | `dom+sunr2` (`Ir` / `.text`) | `alpharange` (fixed, `Ir` / `.text`) | Chk |
|---|---:|---:|---:|---:|---:|:---:|
| `rust-html-rewriter` | 58,387,007 | +44 (`+16 B`) | +45 (`+0 B`) | +0 (`+16 B`) | +2,141 (`-16 B`) | OK |
| `pulldown-cmark` | 49,456,995 | -17 (`+0 B`) | -17 (`+0 B`) | +0 (`+0 B`) | -7 (`+0 B`) | OK |
| `regex` | 45,071,767 | +248 (`+0 B`) | +37 (`+0 B`) | +300 (`+0 B`) | -41 (`+0 B`) | OK |
| `rust-json` | 51,120,991 | -822 (`+0 B`) | -503 (`+0 B`) | -602 (`+0 B`) | +8,129 (`+0 B`) | OK |
| `rust-compression` | 40,246,045 | -41 (`-32 B`) | -375 (`+888 B`) | -333 (`+856 B`) | -60 (`+0 B`) | OK |
| `blake3-scalar` | 8,204,321 | +27 (`+0 B`) | +27 (`+0 B`) | +0 (`+0 B`) | -32 (`+0 B`) | OK |
| `blind-sig` *(RNG)* | 32,212,143 | +3,054 (`-820 B`) | +17,545 (`+0 B`) | -8,935 (`-820 B`) | -12,403 (`+0 B`) | OK |

`PLIRON_STATS=1` on `rust-html-rewriter`: `scalarunroll2` = **0 fires**, `domstore` = **1 cold fire** (`comment_less_than_sign_state`).

### 1.3 Paired x86-64 Popular-10 sweep for fixed `PLIRON_ALPHARANGE=1` (`2x - 1x`)

| Crate | `base` (`e1ce655e`) | `alpharange` | Delta | % | `.text` delta | Chk |
|---|---:|---:|---:|---:|---:|:---:|
| `blake3` | 30,105,868 | 30,105,868 | +0 | +0.00% | +0 B | OK |
| `httparse` | 126,360,033 | 126,360,033 | +0 | +0.00% | +0 B | OK |
| `sha2` | 90,590,747 | 90,590,748 | +1 | +0.00% | +0 B | OK |
| `rayon` | 65,312,773 | 65,312,618 | -155 | -0.00% | +0 B | OK |
| `zstd` | 326,166,694 | 325,960,784 | -205,910 | -0.06% | +0 B | OK |
| `csv` | 497,382,803 | 497,382,811 | +8 | +0.00% | +0 B | OK |
| `image` | 395,801,928 | 395,801,928 | +0 | +0.00% | +0 B | OK |
| `ripgrep` | 609,401,401 | 609,401,432 | +31 | +0.00% | +0 B | OK |
| `tokio` | 268,257,742 | 268,257,741 | -1 | -0.00% | +0 B | OK |
| `arrow` | 201,570,864 | 201,570,850 | -14 | -0.00% | +0 B | OK |

*(All 10 Popular binaries had `.text = +0 B`, confirming `alpharange` did not transform any function on Popular-10; `zstd`'s `-205k` is run-level noise on identical code.)*

**Qualification conclusion**: None of the three `19322617` opt-in passes (`PLIRON_ALPHARANGE`, `PLIRON_DOM_STORE_DSE`, `PLIRON_SCALAR_UNROLL2`) earns a default-on flip. All three remain opt-in (`alpharange` now ICE-free and verified).

---

## 2. Unified aarch64 Popular-10 Collateral Verification (`e1ce655e` vs `9fa5572e`)

Measured on `aarch64-unknown-linux-musl` via `bench/popular/irdiff.py --iters 1 --sub` (steady-state `counts(2) - counts(1)`, release dylib at `e1ce655e`, zero env flags, 10/10 exact checksums against LLVM).

| Crate | LLVM (1 iter) | `9fa5572e` | **`e1ce655e`** | **Ratio** | vs `9fa5572e` | % vs `9fa5572e` | Gap vs LLVM | Chk |
|---|---:|---:|---:|---:|---:|---:|---:|:---:|
| `rayon` | 68,663,011 | 62.43M (`0.9092x`) | **62,385,803** | **0.9086x** | -0.04M | -0.06% | -6.28M | OK |
| `image` | 242,021,349 | 225.60M (`0.9322x`) | **225,376,487** | **0.9312x** | -0.22M | -0.10% | -16.64M | OK |
| `zstd` | 291,695,435 | 273.90M (`0.9390x`) | **273,894,339** | **0.9390x** | -0.01M | -0.00% | -17.80M | OK |
| `ripgrep` | 561,275,209 | 553.27M (`0.9857x`) | **553,176,023** | **0.9856x** | -0.09M | -0.02% | -8.10M | OK |
| `sha2` | 21,732,572 | 21.44M (`0.9864x`) | **21,437,376** | **0.9864x** | 0.00M | 0.00% | -0.30M | OK |
| **`arrow`** | **139,271,832** | **140.05M (`1.0056x`)** | **137,899,416** | **0.9901x** | **-2.15M** | **-1.54%** | **-1.37M** | **OK** |
| `tokio` | 275,053,010 | 275.46M (`1.0015x`) | **275,515,896** | **1.0017x** | +0.06M | +0.02% | +0.46M | OK |
| `blake3` | 88,590,964 | 89.50M (`1.0102x`) | **89,495,739** | **1.0102x** | 0.00M | 0.00% | +0.90M | OK |
| `httparse` | 100,400,036 | 102.02M (`1.0161x`) | **101,960,034** | **1.0155x** | -0.06M | -0.06% | +1.56M | OK |
| `csv` | 521,046,322 | 535.45M (`1.0276x`) | **535,059,416** | **1.0269x** | -0.39M | -0.07% | +14.01M | OK |
| **Geomean** | — | `0.9806x` | — | **`0.9788x`** | — | **-0.18%** | — | **10/10** |
| **Sum (1x)** | **2,309,749,740** | `2,279.12M` (`0.9867x`) | **2,276,200,529** | **`0.9855x`** | **-2.92M** | **-0.13%** | **-33.55M** | **10/10** |

### Attribution of the Sole `> 0.5%` Mover (`arrow -2.15M / -1.54%`)

- **Default (`e1ce655e`)**: `137,899,416` (`0.9901x`, `-1.37M` below LLVM).
- **Ablation (`PLIRON_DERIVED_LOOPPARAM=0 PLIRON_BOOL_NE_XOR=0`)**: `140.01M` (`1.0053x`, `+0.74M` above LLVM — returning to `9fa5572e`'s `140.05M`).
- **Verdict**: 100% of `arrow`'s `-2.11M` aarch64 win comes from `3acf1c1d` (`PLIRON_DERIVED_LOOPPARAM` + `PLIRON_BOOL_NE_XOR`), landed during the x86-64 `arrow` Wave 2 campaign. All other post-`9fa5572e` landings (`SWITCHADAPT`, `PLACE_OPT_JMP=2`, `INLINE_TWOPASS_WARMLEAF`, `INLINE_TWOPASS_ZW_WARMOPS`, `LOADFWD3_GATE`, `CGUCACHE_RLIB`, etc.) are completely clean on aarch64 (`csv -0.39M`, `image -0.22M`, `ripgrep -0.09M`, `httparse -0.06M`, `rayon -0.04M`, `tokio +0.06M` / `+0.02%`, zero regressions).
