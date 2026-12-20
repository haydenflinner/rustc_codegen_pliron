# 2026-12-20: `selectors_vm` / `rust-html-rewriter` residual attribution at `2551dcca`

Re-measurement of `rust-html-rewriter` (macOS aarch64, `target/fast`) against
stock LLVM after `LOOPCOMB`, `SINGLE_LIVE`, `LOOPIDIOM_NUW`, `LOOPVEC_BAND1`,
and `UNROLL_KEEP_VEC` all landed in `DEFAULT_ON`.

## Headline

- **Runtime (5 rounds, `bench/heldout/run.py`):** LLVM `4.88 ms` vs PLIRON
  `5.04 ms` (**`1.032×`** `[1.016, 1.060]*`, down from `1.068×`).
- **Total `__text` section:** LLVM `587,120 B` vs PLIRON `716,336 B`
  (**`1.220×`, `+129,216 B`**).

## Bucket breakdown

| Bucket | LLVM | PLIRON | Ratio | Delta |
|---|---:|---:|---:|---:|
| `lol_html::selectors_vm` | 93,300 B | 148,448 B | **1.591×** | **+55,148 B** |
| `lol_html` (other) | 115,116 B | 152,848 B | 1.328× | +37,732 B |
| `cssparser` | 28,340 B | 49,440 B | **1.745×** | **+21,100 B** |
| `std/core/alloc` | 182,292 B | 188,640 B | 1.035× | +6,348 B |
| `encoding_rs` | 88,856 B | 93,016 B | 1.047× | +4,160 B |
| `selectors` | 2,880 B | 6,224 B | 2.161× | +3,344 B |
| `other` | 80,268 B | 81,624 B | 1.017× | +1,356 B |
| `servo_arc` | 60 B | 144 B | 2.400× | +84 B |

`lol_html::selectors_vm` is down from the original `1.85×` to **`1.591×`**
(`+55.1 KB`), and `selectors_vm` + `cssparser` + `lol_html (other)` account
for **88.2%** (`+114.0 KB` of `+129.2 KB`) of the remaining gap.

## Named shapes from prior history

| Shape | LLVM (count) | PLIRON (count) | Delta | Ratio | Status |
|---|---:|---:|---:|---:|---|
| `OnTagNameExpr` | 2,588 B (20) | 5,408 B (29) | +2,820 B | 2.09× | **Fixed** (down from 12,400 B) |
| `from_header_and_iter` | 0 B (0) | 976 B (1) | +976 B | — | **Fixed** (down from 7,040 B) |
| `build_state` | 568 B (1) | 1,472 B (1) | +904 B | 2.59× | **Improved** (down from 3,232 B) |
| `parse_one_simple_selector` | 1,692 B (3) | 5,728 B (2) | +4,036 B | 3.39× | Boundary shift (LLVM inlined into `parse_selector`: L=10,688 vs P=2,000 B) |
| `parse_attribute_selector` | 2,336 B (1) | 5,568 B (1) | **+3,232 B** | **2.38×** | **Open** (Cause #1 below) |

## Three residual root causes

### 1. Inlining `cssparser::tokenizer::Token::clone` 22 times (~35–45 KB)

`Token` (`cssparser-0.35.0`) is a 33-variant enum with ~10 `CowRcStr`
refcount-bump arms (`Token::clone` is `828–844 B` LLVM, `1,040 B` PLIRON):

- **LLVM:** `24` `bl Token::clone` calls across `14` functions (`rc_refcount_ldur = 232`).
- **PLIRON:** only **`2`** `bl Token::clone` calls left (`22` sites inlined, `rc_refcount_ldur = 323`).

Direct impact on the top deltas in the entire binary:

| Function | LLVM | PLIRON | Delta | Ratio |
|---|---:|---:|---:|---:|
| `cssparser::nth::parse_nth` | 1,780 B | 6,192 B | +4,412 B | 3.48× |
| `selectors::parser::parse_attribute_selector` | 2,336 B | 5,568 B | +3,232 B | 2.38× |
| `selectors::parser::parse_qualified_name` (×2) | 1,088 + 380 B | 3,856 + 2,704 B | +5,092 B | 4.47× |
| `selectors::parser::parse_attribute_flags` | **312 B (4 calls)** | **2,896 B (4 calls)** | **+2,584 B** | **9.28×** |
| `<cssparser::parser::Parser>::expect_exhausted` | 0 B | 3,200 B | +3,200 B | — |

`parse_attribute_flags` is the cleanest proof: both sides make **4 calls**,
yet LLVM emits `79` instructions (calling `Token::clone`) while PLIRON emits
`722` instructions (`mov:180, b:83, ldr:80, str:71, ldur:26, stur:23, cmn:23`)
with ~10 duplicated `CowRcStr` refcount-bump blocks inlined onto the stack.
`Component::clone` (`0 → 2,016 B`) is the same large `derive(Clone)` enum
class.

**Next lever:** multi-arm `switch` / large-enum `derive(Clone)` cost accounting
in `pliron-ir-opt/src/inline.rs` (keeping `Token::clone`-shaped callees out of
line when called repeatedly).

### 2. Vectorized `eq_ignore_ascii_case` duplicated inside `OnAttributesExpr::compile_expr` (~12.5 KB)

Now that `OnTagNameExpr` collapsed, `OnAttributesExpr::compile_expr` (20
symbols) is the largest remaining `selectors_vm` codegen cluster:

- **LLVM:** `8–352 B` per symbol (`~2.4 KB` total).
- **PLIRON:** `368–1,632 B` per symbol (`~14.9 KB` total, `+12.5 KB`, `~6.2×`).
- The largest PLIRON instantiation (`1,632 B` vs LLVM `284 B`) contains
  **`cmeq.16b: 40`, `orr.16b: 38`, `movi.16b: 10`** — `eq_ignore_ascii_case`
  (vectorized by `BAND1 + KEEP_VEC`) inlined multiple times per closure across
  20 generic `compile_expr` instantiations, plus `eq_ci` still uses a 4-step
  `ext.16b + and.16b` horizontal reduction instead of `uminv.16b`.

**Next lever:** `uminv.16b` for `i8x16` `band` reduction in `loopvec` /
aarch64 lowering (also tightens standalone `eq_ci` from `480 B` toward LLVM's
`300 B`), plus checking whether `eq_ignore_ascii_case` should stay out-of-line
when vectorized.

### 3. Minor / secondary findings

- **Constant `.rodata` byte loads** in `parse_attribute_flags`: comparing
  against `b'i'`/`b's'` emits `adrp; add; ldrb` from `.rodata` instead of
  folding to `cmp w1, #0x69` / `cmp w1, #0x73` (~6 extra instructions per byte
  compare).
- **`encoding_rs` (`+4,160 B`, `1.047×`):** largely inlining-boundary shifts
  (`SingleByteEncoder::encode_from_utf8_raw` `−4,616 B` and `ksx1001_encode_misc`
  `−3,636 B` out-of-line in LLVM, absorbed into `VariantDecoder`/
  `VariantEncoder`/`Gb18030Decoder`/`EucKrDecoder` in PLIRON).

## Coordination note (`mem-siz` / wasm)

`git log origin/main` at `2551dcca` shows `haydenflinner/mem-siz` (`e115b2ec`)
has landed `PLIRON_ALIGN16_LOCAL`, `PLIRON_VRP_LATCH_RANGE`, and
`PLIRON_X64_FMADDSUB` — no wasm/v128 commits have landed on `origin/main` yet.
(The earlier wasm audit remains at `5b9941e2` on `haydenflinner/corpus-breadth`.)
