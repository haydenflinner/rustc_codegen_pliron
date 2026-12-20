# `PLIRON_INLINE_TRAMPOLINE` + `PLIRON_LOOPVEC_BAND1_ALLTRUE`

Date: 2026-12-20
Base: `95d81613` (following [`2026-12-20-on-attributes-expr-and-uminv.md`](2026-12-20-on-attributes-expr-and-uminv.md))
Status: **both flipped to `DEFAULT_ON`** (`=0` off switches)

## 1. Quick attribution for `OnAttributesExpr` cloning

`PLIRON_TRACE=pliron::inline=debug` on `lol_html` (`compiles1_0s_0`) confirmed
why the address-taken closure body `f` was cloned into `!f` and both
`FnOnce::call_once::vtable` shims:

```text
# Step 1: !f (negation wrapper, size=3 before inline) clones taken f:
!f -> f:
  n=774 calls=6 warm=1/764 cost=894 t=1280: accept [single=false taken=true callers=2]

# Step 2: FnOnce::call_once (size=37 before inline) clones taken !f:
call_once(!f) -> !f:
  n=777 calls=6 warm=1/767 cost=897 t=1280: accept [single=false taken=true callers=2]

# Step 3: vtable::call_once absorbs already-bloated call_once via single=true:
vtable(!f) -> call_once(!f):
  n=814 calls=10 warm=3/795 cost=814 t=3840: accept [single=true taken=false callers=1]
```

Neither `f` nor `!f` escalated via `single=true` — both had
`taken=true, callers=2`, and were accepted purely because `f`/`!f` carried
`#[inline]` (`t = 320 * 4 = 1,280 >= 894/897`) and `!f` / `call_once` were not
recognized as cold trampolines.

## 2. Implementation

- **`PLIRON_INLINE_TRAMPOLINE`** (`pliron-ir-opt/src/inline.rs`):
  `is_call_once_shim` + `trampoline_cap` cap the callsite threshold at `limit`
  when duplicating a large (`callee_n > limit`) address-taken (`callee_taken`)
  callee into a `FnOnce::call_once` / `vtable::call_once` shim or thin wrapper
  (`caller_size <= 16` ops). Leaves `#[inline(always)]`, PGO `hot_site`,
  non-taken single-caller merges, and small callees (`n <= limit`) untouched.
  Unit test: `trampoline_cap_matches_call_once_and_thin_wrappers` (`17/17`
  `inline` tests passing).
- **`PLIRON_LOOPVEC_BAND1_ALLTRUE`** (`pliron-clif-opt/src/loopvec.rs`):
  lowers 128-bit `Band` reductions with `post_mask == Some(1)` via
  `vall_true(band(v, splat(1)))` (`uminv.16b` on aarch64, `pcmpeq`+`pmovmskb`/`ptest`
  on x86-64, `i8x16.all_true` on wasm). Integration test:
  `pliron-clif-opt/tests/loopvec_band1_alltrue.rs`.

## 3. Combined evaluation (macOS aarch64, `target/fast`)

### `rust-html-rewriter` (5 rounds, ratios to `llvm`)

| Side | `__text` | `selectors_vm` | `OnAttributesExpr` | `compiles1_0s_0` | ms | ins M | cyc M |
|---|---:|---:|---:|---:|---:|---:|---:|
| `llvm` | 587,120 B | 93,300 B | 9,460 B | 668 B | 4.721 | 103.64 | 23.22 |
| `pliron` (`0/0`) | 699,376 B | 142,512 B | 32,896 B | 6,512 B | 4.958 | 111.64 | 23.77 |
| `tramp` (`1/0`) | **676,656 B** | **120,368 B** | **13,824 B** | **1,904 B** | **4.884** | **109.56** | **23.66** |
| `both` (`1/1`) | **676,656 B** | **120,320 B** | **13,824 B** | **1,904 B** | 4.953 | 110.73 | 23.91 |

Combined with `PLIRON_INLINE_SWITCHSHAPE` (`dafb3cbe`), `rust-html-rewriter`
`__text` dropped **`716,208 -> 676,656 B` (`-39,552 B`, `-5.5%`)** and
`selectors_vm` dropped **`148,640 -> 120,320 B` (`-28,320 B`, `-19.1%`, `1.290×`
LLVM)**.

### `eq_ci` (`PLIRON_LOOPVEC_BAND1_ALLTRUE`)

`123 -> 115` instructions (`-8` insns / `-32 B`): both 8-instruction
`ext.16b`+`and.16b` trees replaced by `and.16b`+`uminv.16b` sharing a hoisted
`movi.16b #0x1`.

### `heldout` 8/8 byte-watch (`pliron` vs `both`, 5 rounds)

| Program | `pliron` `__text` | `both` `__text` | Delta | `both/pliron` ms | ins | cyc |
|---|---:|---:|---:|---:|---:|---:|
| `blake3-scalar` | 233,648 B | 233,648 B | `+0 B` | 1.009× | 1.001× | 1.003× |
| `blind-sig` | 443,760 B | 443,760 B | `+0 B` | 0.991× | 1.003× | 1.012× |
| `pulldown-cmark` | 396,336 B | **394,608 B** | **`-1,728 B` (-0.44%)** | 1.039× | 1.003× | 1.018× |
| `regex` | 669,936 B | 669,936 B | `+0 B` | 1.002× | 1.002× | 1.000× |
| `rust-compression` | 780,592 B | 780,592 B | `+0 B` | 1.015× | 1.003× | 1.010× |
| `rust-html-rewriter` | 699,376 B | **676,656 B** | **`-22,720 B` (-3.25%)** | **0.994×** | **0.998×** | **0.970×** |
| `rust-json` | 355,312 B | 355,312 B | `+0 B` | 1.002× | 1.001× | 0.999× |
| `rust-protobuf` | 271,472 B | 271,472 B | `+0 B` | 1.006× | 1.001× | 1.002× |

Net `__text` across 8 held-out apps: **`-24,448 B` (`-23.9 KB`)**, zero size
regressions (`6/8` exact `+0 B`).

### `appbench-ext` 5/5 (`both`, 5 rounds, all checksums OK)

`wall 1.053×`, `ins 1.114×` (exact match to baseline `1.114×`), `cyc 1.048×`.

### `ctime-v3` (7 crates, `--runs 1`)

`SIZ` geomean: **`1.208×` -> `1.208×`** (every crate exact: `regex-syntax 1.21×`,
`syn 0.74×`, `regex-automata 1.37×`, `serde-derive 0.98×`, `serde-json 1.49×`,
`miniz-oxide 1.50×`, `num-bigint 1.40×`).
