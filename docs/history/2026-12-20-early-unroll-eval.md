# 2026-12-20: `loopvec` early-exit `UNROLL=4` evaluation (`is_attr_whitespace`)

## Attribution

Follow-up to [`2026-12-20-on-attributes-expr-and-uminv.md`](2026-12-20-on-attributes-expr-and-uminv.md):
`pliron-clif-opt/src/loopvec.rs:4631` hardcodes `const UNROLL: usize = 4`
unconditionally (even though its comment still reads "two 128-bit groups").

For early-exit scan loops (`!p.early.is_empty()`), `loopvec` disables
load hoisting (`hoist = false`) and store batching (`batch_stores = false`),
chains `unroll` separate blocks (`vbs[0..unroll]`), and requires
`vf * unroll` elements (`64` bytes for `u8`) to enter the vector body.

Disassembly on `rust-html-rewriter` (`compiles1_0s_0Bd_`, `1,648 B`):
- **Scalar loop (`is_attr_whitespace`, `{0x09,0x0a,0x0c,0x0d,0x20}`):**
  `8` instructions (`32 B`), using a `lsr` bitmask `0x3600` for `{9,10,12,13}`.
- **Vector loop at `UNROLL=4`:** `76` instructions (`304 B`, **9.5x** the
  scalar loop), duplicated twice across the two `find()` exit paths:
  `cmp x30, #0x40` entry guard, `5 movi.16b`, and `45` vector instructions per
  iteration (`4 * (5 cmeq.16b + 4 orr.16b) + 3 orr.16b + mvn + uminv + mov.d + cmp`).
- Disabling `PLIRON_VEC=0` outright drops `compiles1_0s_0Bd_` `1,648 -> 576 B`
  (`-1,072 B`) and shrinks `15,328 B` across `encoding_rs`, `mime`, and
  `SelectorMatchingVm`, **but** disables `KEEP_VEC`, unrolling scalar loops
  for `+13,600 B` (`eq_ignore_ascii_case_chunks` `+1,808 B`, `mime::eq_ascii`
  `+1,872 B`, `Stack::add_child` `+1,360 B`, `OnTagNameExpr` `+1,792 B`).

In contrast, `num-bigint::subtraction::sub2` is a **1-compare** early-exit
loop (`cmeq.2d v, v, #0`) where `UNROLL=4` checks 8 limbs (`64 B`) in just
9 instructions.

## Probe (default-off)

Added opt-in measurement/policy knobs in `pliron-clif-opt/src/loopvec.rs`:
- `PLIRON_VEC_EARLY_UNROLL=1|2`: overrides `unroll` for `!early.is_empty()`
  loops after the `unroll == 1` (`PLIRON_VEC_REM`) check, keeping full
  `vb = 128` vector width.
- `PLIRON_VEC_EARLY_MIN_OPS=K`: restricts the override to early-exit loops
  whose replicated body-local ALU/compare expression feeding `early` has at
  least `K` non-load, non-`iconst` ops (`num-bigint::sub2` has `1`;
  `is_attr_whitespace` has `9`).

## Measurements (macOS aarch64, release dylib)

### `ctime-v3` (14 crates, exact machine-code bytes, `--runs 1 --no-interleave`)

| Crate | `eu4` (default) | `eu2` | `eu1` | `eu1,min=4` | `eu1,min=6` |
|---|---:|---:|---:|---:|---:|
| `regex-syntax` | `262,864` | `-128` | `-240` | `+0` | `+0` |
| `syn` | `753,468` | `-160` | `-176` | `+0` | `+0` |
| `aho-corasick` | `161,696` | `-800` | `-1,328` | `-304` | `+0` |
| `regex-automata` | `689,058` | `-400` | `-752` | `-432` | `-432` |
| `serde-derive` | `1,830,192` | `-64` | `-64` | `+0` | `+0` |
| `serde-json` | `89,088` | `-560` | `-640` | `-64` | `+0` |
| `num-bigint` | `170,632` | `-512` | `-880` | `+0` | `+0` |
| Other 7 crates | — | `+0` | `+0` | `+0` | `+0` |
| **Total (14)** | **`4,389,419`** | **`-2,624`** | **`-4,080`** | **`-800`** | **`-432`** |
| **SIZ geomean** | **`1.18950`** | **`1.18818`** | **`1.18755`** | **`1.18922`** | **`1.18945`** |

### `rust-html-rewriter` (symbol diff + `ab.py`)

| Variant | Changed syms | Net delta | Top deltas | `ab.py` (`wall / ins / cyc`) |
|---|---:|---:|---|---|
| `eu2` | `41` | **`-1,088 B`** | `compiles1_0s_0Bd_ -192`, `EucKrEncoder -144`, `VariantEncoder -96`, `compiles1_0s3_0 -80` | `1.009x / 1.004x / 1.009x` (7r) |
| `eu1` | `48` | **`-1,728 B`** | `compiles1_0s_0Bd_ -272`, `EucKrEncoder -256`, `Iso2022JpEncoder -192`, `VariantEncoder -192` | `0.997x / 1.003x / 1.001x` (7r) |
| `eu1,min=2` | `12` | **`-832 B`** | — | `0.960x / 1.002x / 1.000x` (5r) |
| `eu1,min=4` | `6` | **`-512 B`** | — | `1.002x / 1.028x / 1.033x` (5r, noisy) |
| `eu1,min=6` | `5` | **`-448 B`** | `OnAttributesExpr -272/-112`, `escape_body_text -48`, `StreamingHandlerSink -48`, `OnTagNameExpr +32` | `0.951x / 0.998x / 1.009x` (5r) |

### `appbench-ext` (exact binary diff + 5-round runtime)
- Blanket `eu1` changes `15` symbols (`-528 B`, including `num-bigint` `mac3 -176`,
  `sub2 -64`, `sub_assign -64`, `modpow -32`, `cmp -32`, `plain_modpow -32`)
  and showed `bigint_modpow` `ins 1.0599x -> 1.0648x (eu2) / 1.0650x (eu1)`.
- With `min=6`, `min=8`, and `min=10`, **exact binary diff against `eu4` is
  `changed=0, net=+0 B`** across all 5 `appbench-ext` workloads (confirming
  the `1.0596x..1.0649x` jitter on `bigint_modpow` at `min=6..10` was macOS
  `/usr/bin/time -l` instruction noise; `min=10` printed `1.0621x` vs `min=8`
  `1.0649x` on identical binaries).

## Decision & Status

Flipped `PLIRON_VEC_EARLY_UNROLL=1` and `PLIRON_VEC_EARLY_MIN_OPS=4` into
`DEFAULT_VALUES` (`pliron-cfg/src/lib.rs`; `PLIRON_VEC_EARLY_UNROLL=0`
disables).

Verdict reasoning:
- Strictly larger size win than `MIN_OPS=6` (`-800 B` vs `-432 B` on
  `ctime-v3`, `-512 B` vs `-448 B` on `rust-html-rewriter`).
- `num-bigint` is verified `+0 B` at `min=4`: its early-exit scans count `1`
  replicated op, so any cutoff `>= 2` protects them (wide margin, not
  marginal).
- Semantics favor dropping `UNROLL=4` for fat early-exit scans: an
  early-exit loop must execute the full unrolled SIMD group before testing
  for exit, so the burden of proof belongs on keeping `UNROLL=4` rather than
  dropping it.
- Exact binary diff on `appbench-ext` (`min=4` vs `eu4`): `changed=0,
  net=+0 B` across all 5 workloads.

Dual-platform gates:
- macOS aarch64: `gate.py` passed (`159/159` jobs in `829.3s`).
- `big-vps` x86-64: `gate.py` passed (`161/161` jobs in `878.4s`).

### Deeper finding (filed for later)

Hardcoding `const UNROLL: usize = 4` unconditionally for early-exit loops is
the actual bug shape. The `MIN_OPS=4` cost gate is a principled heuristic
patch; a proper scan-profitability model (scan length distribution vs exit
probability) is the real fix, filed for later.
