# `PLIRON_SROA_MOVEWHOLE` evaluation (2026-12-20)

Follow-up to [`2026-12-20-sroa-fragcopy-i48-audit.md`](2026-12-20-sroa-fragcopy-i48-audit.md), where `PLIRON_SROA_MOVEWHOLE=0` removed `append_text`'s `sturb w0, [sp]; ldur x23, [sp]` sequence (`sub sp, #0x50 -> #0x20`) and dropped `pulldown-cmark` instructions.

## Why `MOVEWHOLE=0` won on `pulldown-cmark`

Tracing `PLIRON_TRACE=pliron::sroa=info` across `pulldown-cmark`:
- **83 of 84** `movewhole` refusals are the **48 B `Node<Item>`** (`6 pieces, 2 direct, 2 touched`) — `FirstPass::parse_line::{closure#0}` (18×), `FirstPass::parse_table_row_inner` (6×), `Tree<Item>::append_text` (2×), `Parser::handle_inline_pass1` (3×), plus others. The remaining 1 is `56 B`; there are **0** `>= 64 B` `movewhole` hits in `pulldown-cmark`.
- Keeping `Node<Item>` whole forces: build 32 B `Item` (tag byte `1` + `start`/`end`, `15 B` enum padding) on the stack -> `ldur x23, [sp]` (1 B -> 8 B STLF stall) -> store into the 48 B `Node<Item>` slot -> copy 48 B into `Vec<Node<Item>>`.
- Splitting `Node<Item>` lets `sroa` + `memcpyopt` build `Node<Item>` directly into the destination (`mov w1, #1; fmov h0, w1; stur q0, [x2]`), cutting `append_text`'s frame `0x50 -> 0x20`.
- `ab.py --prof` on `pulldown-cmark` (`mw0` vs `pliron`) showed self-tick drops across `parse_line::{closure#0}` (`-178`), `escape_html_scalar` (`-176`), `parse_paragraph` (`-170`), `Parser::next` (`-144`), `HtmlWriter::run` (`-114`), `handle_inline_pass1` (`-110`), and `parse_fenced_code_block` (`-106`).

### Size distribution of `movewhole` refusals across held-out programs

| Program | `< 64 B` | `>= 64 B` |
|---|---|---|
| `pulldown-cmark` | `83 × 48 B`, `1 × 56 B` | `0` |
| `rust-compression` | `0` | `12 × 104 B`, `6 × 120 B` |
| `rust-json` | `4 × 48 B` | `8 × 128 B`, `8 × 120 B`, `2 × 112 B`, `2 × 72 B`, `2 × 64 B` |
| `regex` | `152 × 48 B`, `5 × 56 B` | `37 × 128 B`, `37 × 80 B`, `34 × 72 B`, `5 × 64 B`, `4 × 112 B`, `2 × 120 B` |
| `rust-html-rewriter` | `50 × 56 B`, `19 × 48 B` | `20 × 64 B`, `6 × 88 B`, `2 × 72 B`, `2 × 104 B` |

Added `PLIRON_SROA_MOVEWHOLE_MIN` (target words, default `6` = `48 B` on 64-bit, preserving existing behavior; `=8` = `64 B`) in `pliron-ir-opt/src/sroa.rs`.

## Measurements (macOS ARM64)

### 1. `ctime-v3` 14-crate exact text bytes (`--runs 1`, release dylib)

`MOVEWHOLE`'s original Dec 2 justification (`syn -31,664 B` in `2026-11-28-grind.md:1439`) has **largely evaporated** at `d6bea5b9` (`syn` is now `753 KB`, down from `1,057 KB`):

| Crate | `base` B | `mw0` Δ B | `mw0 %` | `mw8` Δ B (6-crate run) |
|---|---:|---:|---:|---:|
| `kernels` | `37,416` | `+0` | `0.000%` | — |
| `kernels-wasm` | `32,270` | `+0` | `0.000%` | — |
| `regex-syntax` | `262,384` | `+288` | `+0.110%` | `+352` |
| `regex-wasm` | `242,726` | `+0` | `0.000%` | — |
| `syn` | `753,396` | `+960` | `+0.127%` | `+576` |
| `aho-corasick` | `160,876` | `-96` | `-0.060%` | `+0` |
| `regex-automata` | `688,334` | `-464` | `-0.067%` | `+128` |
| `gimli` | `52,688` | `+0` | `0.000%` | — |
| `serde-derive` | `1,827,632` | `-320` | `-0.018%` | `+64` |
| `serde-json` | `88,556` | `+0` | `0.000%` | — |
| `miniz-oxide` | `56,592` | `+0` | `0.000%` | — |
| `num-bigint` | `170,828` | `+0` | `0.000%` | — |
| `unicode-norm` | `4,596` | `+0` | `0.000%` | — |
| `futures-util` | `4,596` | `-64` | `-1.393%` | `+0` |
| **TOTAL** | **`4,382,890`** | **`+304`** | **`+0.007%`** | **`+1,120`** (6 crates) |

Geomean `SIZ`: `base 1.1884` vs `mw0 1.1873` (`-0.09%`).

### 2. `harness/frames.py` (`STK`, `regex-syntax`, 339 shared fns)

- `base` (`MOVEWHOLE=1`, `MIN=6`): `45,984 B` vs LLVM `47,728 B` = `0.963x`
- `mw8` (`MOVEWHOLE_MIN=8`): `45,936 B` = `0.962x` (`-48 B`)
- `mw0` (`MOVEWHOLE=0`): **`45,568 B` = `0.955x` (`-416 B`)**

### 3. `heldout` 8/8 (`ab.py --rounds 10`, macOS ARM64)

First sweep (`base` vs `mw0` vs `llvm`): `mw0 / pliron` geomeans were `ins 0.99972 (-0.03%)`, `wall 0.99809 (-0.19%)`, `cyc 1.00328 (+0.33%)`, exact `__text 1.0003 (+0.03%)` (`pulldown-cmark -0.28M` ins / `-640 B` `__text`).

Second sweep (`base` vs `mw8` vs `mw0`):

| Program | `pliron` ins M | `mw8` ins M (`×`) | `mw0` ins M (`×`) | `mw8` wall `×` / cyc `×` | `mw0` wall `×` / cyc `×` |
|---|---:|---:|---:|---|---|
| `pulldown-cmark` | `68.06` | `67.92` (`0.998`) | `68.02` (`0.999`) | `0.999` / `0.996` | `1.010` / `1.004` |
| `regex` | `62.31` | `62.29` (`1.000`) | `62.34` (`1.000`) | `1.028` / `1.030` | `1.002` / `1.031` |
| `rust-compression` | `56.27` | `56.33` (`1.001`) | `56.33` (`1.001`) | `1.001` / `1.005` | `1.002` / `0.998` |
| `rust-html-rewriter`* | `108.31` | `110.55` (`1.021`) | `112.16` (`1.035`) | `1.001` / `1.008` | `1.024` / `1.017` |
| `rust-json` | `72.29` | `72.38` (`1.001`) | `72.48` (`1.003`) | `1.004` / `1.001` | `1.026` / `1.002` |
| `rust-protobuf` | `103.64` | `103.66` (`1.000`) | `103.64` (`1.000`) | `0.968` / `0.990` | `0.970` / `0.991` |
| `blind-sig` | `46.89` | `46.97` (`1.002`) | `46.85` (`0.999`) | `0.992` / `0.993` | `0.975` / `0.994` |
| `blake3-scalar` | `64.51` | `64.58` (`1.001`) | `64.52` (`1.000`) | `1.000` / `0.992` | `1.007` / `1.001` |

*\*Note: `rust-html-rewriter`'s `instructions retired` swings `±3.5%` across identical runs of the same binary (`pliron`: `108.0M–112.1M`, `mw8`: `109.7M–114.0M`, `mw0`: `111.5M–115.2M`), and `ab.py --prof` showed `+590` self ticks in `mach_absolute_time`. Needs callgrind (`irdiff.py`) for an exact instruction verdict.*

### 4. `bench/appbench-ext` 5/5 (3 interleaved rounds)

- `base`: `wall 1.036x  ins 1.082x  cyc 1.025x` (5/5 OK)
- `mw0`:  `wall 1.031x  ins 1.083x  cyc 1.026x` (5/5 OK)

## Verdict

Keep `PLIRON_SROA_MOVEWHOLE=1` and `PLIRON_SROA_MOVEWHOLE_MIN=6` as the defaults for now — `mw0` and `mw8` are neutral overall on deterministic `heldout` programs and `appbench-ext`, and `rust-html-rewriter` showed an apparent `+2–3M` upward shift despite `±3.5%` run-to-run variance. However, `MOVEWHOLE`'s original `syn -31.7 KB` justification is gone (`+960 B` today, `SIZ 1.1884 -> 1.1873`, `STK 45,984 -> 45,568 B`), so `MOVEWHOLE=0` is a clean candidate for future simplification once verified under callgrind on `rust-html-rewriter`.
