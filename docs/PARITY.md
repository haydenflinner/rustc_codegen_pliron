# LLVM parity: status and work list

The goal is parity with stock rustc + LLVM, native and wasm, on the speed
of the generated code, compile time, compile memory, code size and stack
use, without giving up correctness. This page has the parity card
definition, the current scoreboard, the known gaps by axis, the ranked
work list, and how to measure. Session logs and older measurements are in
[`history/`](history/README.md).

Update the scoreboard when a number moves. Put the narrative of how it
moved in a dated `history/` file, not here.

## The parity card

`harness/parity.py` opens its summary (`target/parity/summary.md`) with
one rating per category and an overall, FIFA-style. Each category reduces
to a ratio r = pliron / LLVM (lower is better) and rates
**100 + 50·log2(1/r)**, clamped to 0–150: 100 is parity, 150 twice as
good, 50 half as good. The overall is the weighted mean of the ratings of
the categories that have data. Inside the clamp that is a weighted
geomean of the ratios, so 2x better on one axis offsets 2x worse on
another of equal weight.

| code | category | ratio from | weight |
|---|---|---|---|
| SPD | runtime speed | geomean of the native (`bench/run.sh`) and wasm (`bench/wasm/run.sh`) kernel geomeans | 30 |
| CMP | compile time | `harness/ctime.py` wall-time geomean (`ctime-v3`, 14 inputs; `--v2` 8, `--v1` 5) | 15 |
| MEM | compile memory | `ctime.py` peak-RSS geomean (`ctime-v3`, 14 inputs) | 10 |
| SIZ | code size | `ctime.py` machine-code bytes (text / wasm `CODE` sections), plus the wasm bench module | 10 |
| STK | stack frames | `harness/frames.py`: frame bytes summed over the functions both backends define in regex-syntax (one CGU) | 15 |
| COR | correctness | geomean over suites of (pliron failures + 1) / (LLVM failures + 1): UI stage-2-only vs stage-1-only (capped at parity), `harness/crates.py` pliron-only failures vs 0 (only runs of 10+ crates count), fuzz seeds whose status is not `pass` (`env-*` included) vs 0 (only runs of 100+ seeds count). Freshness tags: `crates`/`fuzz` aging > 7 d, `STALE` > 14 d; `ui` aging > 14 d, `STALE` > 30 d (plus `t2`/`t3` report ages). | 20 |

The weights are `CARD` in `harness/parity.py`. Correctness is an
attribute, not a gate: it can be traded for a while, at a visible price
(one pliron-only crate failure rates COR 50). `parity.py` does not rerun
the slow correctness suites (`selfhost/verify.sh`, `harness/crates.py`,
the fuzz suite); it reads their saved results and shows each one's age.

The CubeCL CPU-kernel path has its own card (`harness/cubecl_card.py`,
[`cubecl-burn.md`](cubecl-burn.md#the-card)).

## Scoreboard

<!-- SCOREBOARD:BEGIN -->
**Last measured 2026-12-22** (the wrap freeze, end of the two-day
multi-lane operation), `aarch64-apple-darwin`, `nightly-2026-12-19`,
backend **`e2459412`** — verified simultaneously on x86-64
(`big-vps`, [`history/2026-12-22-x64-final-verification.md`](history/2026-12-22-x64-final-verification.md))
and macOS ([`history/2026-12-22-final-macos-verification.md`](history/2026-12-22-final-macos-verification.md)).
One latent x64 lowering ICE (`SINKCHAIN`, dormant since 12-13) was found
by the verification itself and fixed in `b9839d61` with a regression
test. The size/speed tradeoff methodology this operation developed is
synthesized in [`size-speed.md`](size-speed.md).

**Overall 105** (was `104` at the 2026-12-21 noon freeze, `101` at
`1fab892e`). The official `harness/parity.py` card at the freeze; every
axis at 95 or above, three axes decisively better than LLVM. Worst axis
`SIZ 95` — closed, with total `ctime-v3` machine code **smaller than LLVM
outright** (`0.957x`).

| SPD | CMP | MEM | SIZ | STK | COR |
|---|---|---|---|---|---|
| **113** | **110** | **98** | **95** | **103** | **100** |

| category | weight | pliron/LLVM | rating | from |
|---|---|---|---|---|
| SPD runtime speed | 30 | 0.836 | 113 | native **0.791** (19 kernels; exact geomean `0.881x` ins / **`0.794x` cycles**, `0.909/0.891` without `chars_ascii`) · wasm **0.885** (16 kernels, perturb=8 `0.891`; `matmul 0.476`, `iterw 0.779`, `tokenize 0.692`) — [`history/2026-12-22-final-macos-verification.md`](history/2026-12-22-final-macos-verification.md) |
| CMP compile time | 15 | 0.865 | 110 | 14 inputs, `ctime-v3` at the freeze (`v2 0.860`, `v1 0.796` — **small crates in 80% of LLVM's time**; `regex-wasm 0.71x`, `syn 0.79x`, `regex-syntax 0.79x`; `regex-automata` the remaining outlier, its residual diffuse across ~200 passes: [`history/2026-12-21-regex-automata-cmp-reprofile.md`](history/2026-12-21-regex-automata-cmp-reprofile.md)) |
| MEM compile memory | 10 | 1.027 | 98 | peak RSS, 14 inputs (`v2 1.029`, `v1 0.976` — small crates under LLVM; the overhead is CGU-parallel IR in flight, [`history/2026-12-21-compile-mem-attrib.md`](history/2026-12-21-compile-mem-attrib.md); the giant-`cgu-1` dsa crates measure **`0.930x` stock** under default-on `PLIRON_CHUNK` — memory superiority where it matters most) |
| SIZ code size | 10 | 1.068 | 95 | machine code, 14 inputs `1.071x` + wasm module `1.029`; total bytes `0.957x` LLVM. **Axis closed** — genus accounting: 53% deliberate speed purchases, 17.5% RA quality, ~3.5% remaining waste; floor ~95 at current speed choices: [`history/2026-12-22-siz-closing.md`](history/2026-12-22-siz-closing.md); 2026-12-25 `PLIRON_INLINE_SMALLSLOT=16` is a further deliberate purchase, single-run ctime SIZ 1.063x -> 1.095x ([`history/2026-12-25-image-nfold.md`](history/2026-12-25-image-nfold.md)), methodology in [`size-speed.md`](size-speed.md) |
| STK stack frames | 15 | 0.961 | 103 | `regex-syntax`, 345 shared fns — beats LLVM |
| COR correctness | 20 | 1.000 | 100 | at freeze `e2459412`: macOS `gate --full` **168/168** (twice), x64 **168/168**; corpora `0` bad on both platforms incl. the full x64 `clcg` corpus **18,291 fns** at `b9839d61`; `34/34` tier-1+2 crates `0` pliron-only failures |

**x86-64 at the freeze** (`big-vps`, i7-7700; instruction/byte/RSS columns
are exact, wall/cycles annotated by load — full table in the x64
verification doc): ctime-v3 CMP `0.967x`/`1.008x` (two runs, mean
`0.987x`), MEM `1.145x`/`1.156x` (worst `num-bigint 1.46x`,
`regex-automata 1.45x`), SIZ **`1.109x`** (was `1.163x` the day before —
the 12-22 size work transferred: `MERGEFN`, `ARGREMAT`/`EDGESINK`,
`MOVEHINT`, wasm rounds), STK `0.977x`. **8-app PMU instructions
`0.9865x`** (cycles `0.9775x` at load ~4) — real applications below
parity; `appbench-ext` instructions `1.094x` (was `1.150x`, wall/cycles
`1.057x`; residual carriers `fft`/`bigint`/`petgraph` documented in
[`history/2026-12-22-x64-appbench-ext-attrib.md`](history/2026-12-22-x64-appbench-ext-attrib.md)).
Known x64 remainders: `num-bigint` SIZ `1.55x` / MEM `1.46x` (the
vectorized `reverse` plus carry code), an x64 crates.py compile sweep
pending.

**x86-64 closing state (2026-12-25, `big-vps`, main + `SELKNOWN_VEC` off
x86-64; the x64 tail is closed).** Exact instructions, the freeze dylib
rebuilt in the same harness for the comparison:
[`history/2026-12-25-x64-num-bigint.md`](history/2026-12-25-x64-num-bigint.md)
§10-13.

| axis | at the freeze (12-22) | now | what moved it |
|---|---|---|---|
| 8-app instructions | `0.9871x` | **`0.9887x`** | regex `1.0270x -> 1.0237x`; syn `+1.05%`, serde `+0.41%`, tiny_skia `+0.43%` are the accepted prices of `INLINE_SMALLSLOT=16` and `INLINE_SLOTFLOW` (bisected) |
| appbench-ext instructions | `1.0946x` | **`1.0885x`** | fft `1.2124x -> 1.1750x` (`VEC_ILV`); lz4 had drifted to `1.1521x` (`SELKNOWN_VEC`, bisected to 81ff714a) and is `1.0628x` again with that knob scoped off x86-64 |
| ctime-v3 SIZ | `1.109x` | **`1.072x`** | `X64_CONSTRO` (`1.094x`, `.text` -39.2 KB on 12 inputs), `SSE2SHUF`, `SLOTFLOW`, then default-on `PLIRON_XDEDUP` (`1.093x -> 1.072x` across all 14 `ctime-v3` inputs, [`history/2026-12-25-xdedup.md`](history/2026-12-25-xdedup.md)) |
| num-bigint SIZ | `1.55x` (`1.588x` 12-25 base) | **`1.209x`** | default-on `PLIRON_XDEDUP` cuts per-CGU copies (`1.304x -> 1.209x`, `-13.2 KB`, verified, [`history/2026-12-25-xdedup.md`](history/2026-12-25-xdedup.md)); remaining residual is inlining (`SMALLSLOT`, a paid purchase) |
| MEM | `1.145-1.156x` | unchanged | architectural: num-bigint `1.49-1.55x` = serial floor +30 MB, inlining IR +59 MB, CGUs in flight +54 MB over stock's 260 MB (§7) |
| CMP | `0.967-1.008x` | not re-measured | Linux rebuild loop: warm `0.15x` stock, edit `1.12-1.34x`, cold `2.1-2.6x` ([`history/2026-12-25-compile-time-close.md`](history/2026-12-25-compile-time-close.md)) |
| correctness | crates sweep pending | tier 3 `--deps pliron`: every fetched crate equal to stock ([`history/2026-12-22-x64-crates-sweep.md`](history/2026-12-22-x64-crates-sweep.md)) | |

`PLIRON_EHRESUME` closed as negative: no x64 workload faster, syn
`+0.148%` from register moves at the new pad joins (§12).

- **macOS `bench/appbench-ext` (`2d8e925e` verification stack, 5 interleaved rounds, 5/5 OK)**:
  geomean **`wall 1.030x · ins 1.076x · cyc 1.027x`** (vs `1fab892e` `1.048x / 1.112x / 1.042x`):
  `lz4_roundtrip` **`0.998x` wall / `0.996x` cyc** / `1.127x` ins (down from `1.252x` ins),
  `petgraph_alloc` `1.126x` ins (down from `1.190x`), `fft_f64` `1.060x` ins (down from `1.063x`),
  `bigint_modpow` sub-parity. lz4 disassembly confirms **zero remaining hot-loop spill
  cascade** — fast path spill-free, `compress` statically smaller than LLVM.
- **macOS `bench/heldout` 8/8 (`2d8e925e`, 5 rounds + 4-phase placement control)**:
  geomean **`wall 0.999x · ins 1.002x · cyc 0.993x`** (single-layout `0.996/1.000/1.006x`;
  vs `1fab892e` `1.036/1.007/1.030x`) — **wall and cycles now at-or-below LLVM**,
  total `__text` **`3,717,248 B` (`1.109x`, `-108,736 B` vs the previous card)**.
- **aarch64-musl `bench/heldout` 8/8 exact-callgrind post-campaign verification
  (2026-12-26, `a5c28b5e` + `maskbic` fix; [`history/2026-12-26-heldout-verification.md`](history/2026-12-26-heldout-verification.md))**:
  **8/8 checksums equal, 8/8 improved** vs 12-25 pre-campaign musl callgrind
  (`-5.09M` total, `-1.25%`, zero regressions): geomean **`0.9924x`** (was
  `1.0038x`), unweighted sum **`0.9996x`** (`401.75M -> 401.60M`); 5/8 strictly
  below LLVM (`rust-protobuf 0.9441x`, `rust-compression 0.9663x`,
  `blind-sig 0.9703x`, `regex 0.9741x`, `rust-json 0.9983x`); caught and fixed
  a `maskbic` dominance ICE on `brotli v7.0.0`; follow-up codegen pass
  (`PLIRON_SHRINKWRAP_RETCALL`, `PLIRON_X30_NONPREF`, `PLIRON_TAILARGCOPY=2`,
  `PLIRON_LOADFWD3`, `PLIRON_LOADFWD_TERMCALL`, plus opt-in `PLIRON_TMPARAM_NOLOOP`)
  cut `rust-html-rewriter` `91.45M -> 91.18M` (`1.0659x -> 1.0627x`, `-273k`,
  `tag_open_state -94.6k`, `state.rs -199k`, `action.rs -250k+`) while also
  improving `tokio -1.73M`, `csv -0.75M`, and `ripgrep -0.54M`; remaining
  `rust-html-rewriter` `+5.38M` is dominated by `TWOPASS` inlining
  (`to_ascii_lowercase` `from_iter`, `token_produced` / `into_bytes`
  devirtualization, `Drain`) plus `foldhash` `u128` sponge and `encoding_rs`.
- **x86-64 `bench/heldout` 8/8 exact-callgrind board
  (2026-12-26, `big-vps`, `c3a1b5f6` -> Waves 1–4;
  [`history/2026-12-26-heldout-x64.md`](history/2026-12-26-heldout-x64.md),
  [`history/2026-12-26-x64-board-refresh.md`](history/2026-12-26-x64-board-refresh.md))**:
  **8/8 expected outputs & LLVM stdout equal**. On `c3a1b5f6`, x86-64 heldout-8
  measured **`1.0320x`** (`exe` `1.0517x`, unweighted sum `1.0334x`, `+11.93M`),
  trailing aarch64 (`0.9920x`) by `+4.0%`. Wave 1 (`PLIRON_X64_ALU_ZF_FLAGS` +
  `arg_is_lea_base`-refined `PLIRON_X64_SUAMODE_LEA`, `1.0113x`), Wave 2
  (`PLIRON_SROA_CALLREAD` + `PLIRON_SLOTPROM_CALLREAD`, `1.0088x`), Wave 3
  (`PLIRON_LOADPRE_DEPTH` + `PLIRON_LOADPRE_X64_NORMW`, `1.0060x`, and unified
  `5bd030fb` with merged `rayon`/`csv`/`sha2` passes at `1.0035x`, `exe`
  `1.0191x`, sum `1.0039x`; `rust-html-rewriter` inliner-knob sweep documented
  negative in [`history/2026-12-26-html-rewriter-x64-inliner.md`](history/2026-12-26-html-rewriter-x64-inliner.md)),
  and **Wave 4** (`PLIRON_LOADPRE_BACKEDGE_DOM` + `PLIRON_INLINE_COLDONCE_HOT` +
  `PLIRON_MEMFAST_SMALLFN_WARM`: `pulldown-cmark -2.23M` to **`1.0386x`** with
  `HtmlWriter::run` beating LLVM and `scan_containers -288k`,
  `rust-html-rewriter -294k`, `rust-compression -210k`, `regex -81k`,
  `rust-json -49k`, `rust-protobuf` flat, plus x86-64 popular-8 **`-18.00M` net**:
  `zstd -10.90M`, `ripgrep -4.61M`, `image -2.00M`, `csv -473k`, `sha2 -13k`,
  0 regressions; aarch64 `pulldown-cmark` `-2.14M` / `-3.7%` wall) drove x86-64
  heldout-8 strictly **below LLVM parity** at geomean **`0.9990x`** (`exe`
  `1.0146x`, unweighted sum **`0.9988x`, `-442k` below LLVM** on the Wave 3 -> 4
  series: `regex 0.9107x`, `rust-json 0.9693x`, `rust-compression 0.9705x`,
  `rust-protobuf 0.9887x`, `blake3-scalar 1.0060x`, `blind-sig 1.0340x`,
  `pulldown-cmark 1.0386x`, `rust-html-rewriter 1.0844x`). **Wave 5 (`arrow` x86-64
  campaign, [`history/2026-12-26-arrow-x64.md`](history/2026-12-26-arrow-x64.md))**:
  `PLIRON_ELABKEEP_EXACT` (cross-target flip) + `PLIRON_EXIT_OFFPARAM` +
  `PLIRON_X64_TWOADDR_DEFBLK` cut **`-13.82M`** exact Ir across 18/18 x86-64
  programs (0 regressions above `+0.02%`, 18/18 checksums exact), taking `arrow`
  x86-64 from `1.0951x` to **`1.0647x`** (`-5.95M` vs board LLVM; `searcher_kind_avx2`
  `-4.12M`, `quicksort` `-1.83M`), Popular-10 **`-12.67M`** (`ripgrep -5.69M`,
  `image -1.08M`), and x86-64 heldout-8 further down to **`0.9960x`** (`-1.15M`:
  `rust-json -652k` to `0.9570x`, `rust-compression -206k` to `0.9656x`,
  `rust-protobuf -118k` to `0.9870x`, `blind-sig -114k` to `1.0303x`,
  `pulldown-cmark -70k` to `1.0372x`). **Wave 5b (`arrow` x86-64 Wave 2,
  [`history/2026-12-26-arrow-x64-wave2.md`](history/2026-12-26-arrow-x64-wave2.md))**:
  `PLIRON_DERIVED_LOOPPARAM` + `PLIRON_X64_SELADD_IMM` + `PLIRON_BOOL_NE_XOR`
  cut another **`-6.35M`** exact Ir across 18/18 paired x86-64 programs at
  `f8d3aaf5` (0 regressions > `+0.003%`, 18/18 checksums/stdouts exact), taking
  `arrow` x86-64 from `1.0636x` to **`1.0322x`** vs board LLVM (`-6.14M`:
  `quicksort -5.53M` tying LLVM 21-for-21, `small_sort_general`/`sort8_stable -357k`,
  `from_unary -262k`; combined Wave 1+2 **`-12.34M`**, closing 66% of the
  original `+18.64M` gap), plus `csv -202k` and Heldout-8 `-5.7k` (`0.9982x`).
  **Wave 6 (inliner cost-model precision audit,
  [`history/2026-12-26-inliner-precision-audit.md`](history/2026-12-26-inliner-precision-audit.md))**:
  `PLIRON_INLINE_TWOPASS_WARMLEAF` + `PLIRON_INLINE_TWOPASS_ZW_WARMOPS` fix two
  Pass 1 vs Pass 2 raw-vs-lean/warm-ops mismatches on loop-body helpers with
  zero extra IR walks, cutting **`-2,324,656` exact Ir** across x86-64 Heldout-8
  to geomean **`0.9929x`** (unweighted sum **`0.9909x`**, `-3.54M` below LLVM;
  `pulldown-cmark -1.43M` to **`1.0093x`**, `rust-protobuf -904k` to
  **`0.9747x`** at `.text -84 B`, `rust-json -13k`, `rust-html-rewriter -5.6k`,
  0 regressions > `+0.08%`) and **`-112` net Ir** across all 10 Popular crates
  (0 regressions, `.text +0 B` on 7/10 crates, 18/18 checksums exact), while
  closing the remaining `arrow` `from_unary` (`freeframe`), `pulldown-cmark`
  big-frame, and `tokio` `poll` questions as documented register-pressure /
  control-flow boundaries.
  Both aarch64 and x86-64 heldout-8 suites remain strictly below 1.000x LLVM parity.
- **wasm kernels (`70e9a5f1`+`b475b154`)**: 16-kernel geomean **`0.914x`** single-layout
  (`0.937x` `--perturb=4`) — `contains_rng` closed `+13.7% -> +0.6%`
  (`PLIRON_PUNROLL_BASEINV`), `strwork` improved to `+6.5%` (`PLIRON_INLINE_WASM_LEAF`;
  `dsa-bench` `literate-wasm` matched LLVM on all 19 workloads), `chars_ascii`
  inversion permanent (`+59.2%` -> `-0.6%` on the `PHICMP` stack).
  Linked `wasmbench.wasm` `110,057 B` vs LLVM `98,561 B` (`1.117x` total, down from
  `112,482 B` at the audit; `s10` code `1.126x`). **2026-12-21: `108,023 B`
  (`1.096x`; `107,379 B`, `1.089x`, with std paths remapped as `run.sh` does)** after `PLIRON_WASM_DIV64` (`-729 B`) and `PLIRON_WCOAL_VAL`
  (waffle value-level edge-copy coalescing, `-1,411 B`; `tests/wasm/real.sh`
  module `-1.6%`), then **`106,554 B` (`1.081x`, remapped) with
  `PLIRON_WBACKBRIF`**: loops close with `<moves>; br_if` as LLVM's do
  (`br` to a loop 303 -> 50, LLVM 46; real.sh `174,410 B`, `1.234x`), and
  **`105,660 B` (`1.072x`) with `PLIRON_WTHREAD`** (branch threading on the
  stackify tree; real.sh `172,693 B`, `1.222x`). 2026-12-22: **`104,543 B`
  (`1.061x`)** with `PLIRON_WBRIF=lean` (the if -> `block`+`br_if`
  rewrite only in loops and loop guards) and `PLIRON_WASM_DATAMERGE`
  (identical constants merged at link: `-32 B` here); real.sh
  **`169,352 B` (`1.198x`)** after `PLIRON_LDMERGE_MASK` (sha256's word
  loads, `-270 B`), `DATAMERGE` (`-1,672 B`) and `WBRIF=lean`
  (`-1,399 B`): `history/2026-12-22-wasm-size-pure-wins.md`. Then
  **`103,048 B` (`1.046x`)**, real.sh **`166,723 B` (`1.180x`)** with
  `PLIRON_PUNROLL_FNMAX_WASM=800` (dragon's loop copies; timed kernels
  unchanged; wasm only, native rust-compression lost 0.57%). real.sh's
  op-count excess (+28.3%) by genus: code copies 29% (jump threading,
  load-bearing for speed: bench geomean 0.895 -> 0.999 without it), the
  inliner's `WASM_LEAF` waiver 22% (`Big32x40::mul_pow2` alone 3.6 KB, a
  strwork trade), expansions 5%, backend locals/control/frames 45%
  (stackify leaves single-use values in locals; every `if` has an `else`):
  `history/2026-12-22-wasm-op-genus.md`. Then **`102,102 B` (`1.036x`)**,
  real.sh **`165,162 B` (`1.169x`)** with `PLIRON_WASM_DIV32` (i32
  divisions by constants kept), `PLIRON_WASM_IFARM` (empty `if` arms,
  `!= 0` tests) and `PLIRON_WTREE_EFFECT` (single-use calls in their
  consumer's tree), times within noise. The locals excess is phi/edge
  copies (899 back-to-back `local.set`s, LLVM 0), not single-use values;
  `br` before `end` is join layout, not dead jumps:
  `history/2026-12-22-wasm-waste.md`. Then **`101,422 B` (`1.029x`)**,
  real.sh **`163,459 B` (`1.157x`)** with `PLIRON_WDCE` (waffle had no
  DCE: folded address adds were still computed into locals) and
  `PLIRON_WIVREBASE` (reads of a loop parameter below its step use the
  stepped value). The remaining edge copies are real overlaps. Final
  genus accounting of real.sh's +11,924 ops: copies 3,825 and the
  `WASM_LEAF` inliner 2,963 (speed tradeoffs), residual 5,136 (locals
  3,430 of which edge moves ~1,060, control 1,487 = join layout, memory
  468, ext/wrap 212, const/compute -395):
  `history/2026-12-22-wasm-edge-copies.md`. Reordering stackify's
  joins so a `br` before `end` becomes a fallthrough
  (`PLIRON_WJOINPLACE`, not kept) saved 21 B of real.sh and none of the
  bench: the control excess is the number of joins, not their order
  (`history/2026-12-22-wasm-join-layout.md`). The wasm size chapter is
  closed. real.sh's
  `1.24x` is decomposed in `history/2026-12-21-wasm-real-size.md`: op
  count `+36%` (loop copies, a missed `i32.load` combine), the same
  control-flow shapes, duplicate path strings. The gap's first decomposition is in
  `history/2026-12-21-wasm-module-size.md`. Code is `+8.5 KB` at `109,434 B`:
  locals `+7.6 KB`, structured control flow `+4.4 KB`, with LLVM's padded
  relocations `-3.4 KB` in our favour. Data `+1.6 KB` is the `-Zbuild-std` panic
  paths, a property of the measurement.
- **wasm32 `+simd128` (`1138cac3`, 2026-12-26 — [`history/2026-12-26-wasm-simd.md`](history/2026-12-26-wasm-simd.md))**:
  `tests/wasm/bench.sh --simd` (22 kernels, V8 TurboFan, 0 mismatches) moved from
  `0.734x` (`26,439 B`, `2.533x`) to **`0.564x`** (**`23,280 B`**, **`2.231x`**
  vs stock `10,437 B`) via four general default-on transforms:
  `PLIRON_COUNT_BASEINV` (`k_sum_u32 2.29x -> 0.27x`, `k_dot_i32 2.18x -> 0.35x`),
  `PLIRON_VEC_GATHER_COST` (`k_matmul64 1.37x -> 1.26x`, `120v -> 0v`, `-1,169 B`),
  `PLIRON_IFCONV_CASCADE` + `PLIRON_VEC_FOR` (`k_split_ws 2.09x -> 0.34x`, `0v -> 59v`),
  and `PLIRON_PUNROLL_NO_VECEPI` + `PLIRON_VEC_WASM_BIGU2` (`-3,606 B` at flat speed;
  global `PLIRON_VEC_WASM_UNROLL` stays opt-in because V8 needs `U>=2` on tight 1-op loops).
  All 11 LLVM-vectorized kernels are now vectorized and beat LLVM (`0.16x–0.93x`);
  `35.4%` (`4,170 B`) of the remaining SIMD code-section delta is dead `core::panicking`/`fmt`/`Chars::count`
  kept alive by 3 bounds checks in scalar `k_matmul64`/`k_sort_small`. Scalar `bench/wasm/run.sh`
  remains **`0.897x`** (`wasmbench.wasm` `97,539 B` vs LLVM `98,561 B`, `0.9896x`).
- **`dsa` large-workspace memory (`ae6f1aef`+retune, `big-vps` x86-64, default config,
  no env vars — `history/2026-12-21-chunked-partitioning-rollout.md`)**:
  `PLIRON_CHUNK` default-on. **`literate-eval-gen` `2,015.2 MB` = `0.930x` stock LLVM
  (`-48.3%` vs pre-chunk base, `-151.5 MB` BELOW stock)**, `literate-seal` `1.280x`
  (`-42.4%` vs base, `81/81` tests), `literate-mls` `1.256x` (`-41.5%`, `5/5` tests),
  `literate-page` auto-chunked cleanly. Compile wall improves with chunking
  (`seal` `0.71x` of baseline). `34/34` tier-1+2 crates pass with `0` pliron-only
  failures at `cgu-1` with chunking forced.
- **Compile memory on normal-sized crates, attributed (`f2a5fb7f`, macOS,
  `history/2026-12-21-compile-mem-attrib.md`, tools `harness/heapprof/`)**:
  - **No fixed floor**: `--emit=metadata` RSS is equal on both backends;
    a one-function lib is +2 MiB.
  - **Crates with 9 or more CGUs**: the gap is the concurrent live IR of
    the 8 CGUs in IR-opt at once. The peak falls during IR-opt, mostly
    `Context` arenas (`CodegenCx::new` 54.8 MiB on regex-syntax) plus the
    inliner's growth. That is about 50-80 MiB per 100k in-flight ops.
    Serial is at LLVM's level: aho 0, num-bigint +10, regex-syntax −3,
    regex-automata +2 MiB footprint.
  - **Crates with 3-7 CGUs**: jemalloc's 10 s dirty retention of our
    churn (kernels +20, miniz +14 MiB footprint) plus one CGU's IR at
    about 2x LLVM's module (serial residual +5..+19 MiB).
- **Compile memory, fix round (`df1ce3e9`, macOS,
  `history/2026-12-21-compile-mem-fix.md`)**:
  - `PLIRON_JEDECAY` (default on) gives the retention back: MEM
    1.087x -> **1.013x** (`ctime.py`). CPU changes by -0.7..+1.3% per
    crate (page faults); a decay of 100 ms already keeps nearly all
    the retention.
  - **On Linux** rustc's jemalloc does not export `mallctl`; since
    2026-12-22 the backend resolves it from `/proc/self/exe`'s symbol
    table (`PLIRON_JEELF`). memprobe on big-vps, six inputs: x64 MEM
    **1.306x -> 1.138x** (`MALLOC_CONF` decay 0: 1.132x), CPU +4.5%
    geomean, wall +0.3%. Not yet on the x64 card.
  - Admission by IR ops (`PLIRON_CGU_IOPS`/`AOPS`, opt-in) is
    byte-identical but only moves along the RSS/wall curve that
    `INFLIGHT` gives. What is left of the gap on 9+-CGU crates is the
    parallelism itself.
- **Native code size by genus (`history/2026-12-22-native-siz-genus.md`,
  tools `harness/sizgenus/`)**: serde-json, miniz-oxide, num-bigint and
  regex-automata are +233 KB over LLVM in all. The `memcpy` expansion is
  24% of it, register moves and stack traffic 22%, pass copies 14%, entry
  and loop padding 11%. Two pure-size wins that LLVM has and we lacked:
  MergeFunctions (30.7 KB of identical same-CGU bodies on seven inputs;
  **done as `PLIRON_MERGEFN`, default on, -53.3 KB measured**, SIZ
  `1.134x -> 1.088x` on the 14 inputs) and deleting uncalled internalized
  globals (7.8 KB; object-only, since `-dead_strip`/`--gc-sections`
  already drop them from binaries, and it needs a crate-wide barrier past
  `xcgu-home`: not done). Entry alignment only where a loop is padded
  (`PLIRON_FNALIGN_LOOPONLY=1`, aarch64, -25.0 KB) is a cycles trade
  (rust-json +1.7%, rust-compression -1.0%) and stays opt-in
  ([`history/2026-12-22-native-siz-attack.md`](history/2026-12-22-native-siz-attack.md)).
  The `memcpy` genus's speed/size frontier
  ([`history/2026-12-22-memcpy-frontier.md`](history/2026-12-22-memcpy-frontier.md)):
  only `PLIRON_MEMFAST_BARE` is free (sites without small tiers call libc
  plainly, -9.2 KB, default on; not on x86-64, where it is
  mixed: toml +0.34%, hashbrown -0.63%). Every tier outside loops costs 0.1-0.8% on
  json/protobuf/pulldown/html. B5's frameless leaf helper
  (`PLIRON_MEMFAST_LEAF`, default `1`) is at its floor: rewritten after the
  pipeline where the tiers survived (at lowering it lost 4-8%: most sites
  fold to constants), it takes 3.5-5.1 KB on 12 inputs for about two
  instructions a call (html +0.012%, json flat). The genus's remaining
  bytes are tiers at hot sites. The argument-register shuffles are an artifact of
  `arg_detach`'s copy plus no copy hint, not the ABI.
  `PLIRON_RA2_MOVEHINT=2` (default on) cuts them on regex-automata
  1,378 -> 1,020 (LLVM 274): -10.5 KB, pulldown -0.57%, compression
  -0.32%, none worse. Machine outlining is
  not one of them: LLVM does none at `-O`, and our code repeats sequences
  less than LLVM's. num-bigint is `1.424x` on the pinned inputs (the
  `1.15x` in the SIZ row is stale).
- **Code size, copy tiers and the swap (`history/2026-12-21-memstride.md`)**:
  `ctime-v3` pinned inputs, 14 (no wasm module), SIZ **1.142x -> 1.134x**
  (-26.6 KB), with both default on:
  - `PLIRON_MEMFAST_STRIDE`: no inline copy tier that holds no multiple
    of the size's stride (-20.3 KB, regex-automata -11.6 KB).
  - `PLIRON_COUNT_SWAP_ONEEXIT`: regex-syntax -8.5 KB together with it,
    giving back `53c6bb66`'s +2.3%.

  Held-out exact counts flat, kernels byte-identical. The card row above
  is not re-rated: it is still `b475b154`'s inputs plus the wasm module.
  - IR is 238 B/op at submit. Compacting inside the inliner saves
    nothing measurable.
  - **rustc's heap is identical**, and LLVM loses 82-199 MiB to arena
    spread on regex-automata and syn.
  - Fix candidates: purge at `doneB`, admit stage A by ops, IR density.
- **Compile time (`b475b154` freeze, `ctime-v3` med/5 interleaved, `STEPCACHE=0`,
  loadavg 22-28 — pessimistic)**:
  **CMP `1.017x` med / `1.014x` min** (vs `1.108x` at the morning baseline, `-8.5%`
  from the twelve byte-identical compile-cost rounds); `v2` `1.006x`, `v1` `0.936x`;
  `regex-automata` additionally benefits `-15%` wall from chunking parallelism
  *(only at `cgu-1` with `-C embed-bitcode=no`: the `ctime-v3` invocation is 16 CGUs with
  default embed-bitcode, so its `regex-automata` CMP is unchunked —
  [`history/2026-12-21-regex-automata-cmp-attribution.md`](history/2026-12-21-regex-automata-cmp-attribution.md))*.
  After the freeze, byte-identical: regex-automata `134.9G -> 133.0G` retired
  instructions (`-1.4%`, `c95bd770 -> d87c2081`, same session; LLVM `78.3G`):
  memcpyopt `-23%` CPU and the embedded IR encode `-15%`. The encode still costs `4.4x` LLVM's bitcode (raw payload `5.7x` its
  size, a format question), and exact analysis reuse across CLIF passes is worth
  at most `4-6%` of the CLIF pipeline
  ([`history/2026-12-21-memcpyopt-and-lto-encode.md`](history/2026-12-21-memcpyopt-and-lto-encode.md),
  [`history/2026-12-21-shared-analyses-scope.md`](history/2026-12-21-shared-analyses-scope.md)).
  The CFG/domtree/loop part of that reuse is now in (`ce4f59a9`, vendored
  `analysis_memo.rs`, byte-identical): regex-automata `-1.6%` instructions on
  the whole compile, `-3.3%` in `clif-check bench` on its corpus.
  **SIZ total `4,240,199 B` vs LLVM `4,272,846 B` = `0.9924x` — pliron smaller outright**;
  `ctime-v3` per-crate geomean `1.136x`, all 14 crates under `1.40x`.
- **Correctness at freeze**: `gate.py` **162/162** (unit, waffle, wasm smoke, debuginfo,
  fuzzreg, rafuzz, corpus smoke+std `~8,000` fns, `0` mismatch / `0` panic).

Prior card: **measured 2026-12-20**, `aarch64-apple-darwin`,
`nightly-2026-12-19`, backend **`1fab892e`** (`ctime-v3` 14 inputs, release
dylib, interleaved med/3, plus fresh `bench/appbench-ext` 5 rounds and
`bench/heldout` 8/8 `ab.py` + `__text`; `SPD`, `STK`, `COR`, wasm module `1.14`,
and `big-vps` x86-64 rows carried from `b81bc946`; full log:
[`history/2026-12-20-parity-refresh-1fab892e.md`](history/2026-12-20-parity-refresh-1fab892e.md)).
Adds default-on `PLIRON_LOADFWD_SLOTPROV`, `PLIRON_DSE_SLOTPROV`,
`PLIRON_VECSLOTFWD_DSE`, `PLIRON_ADDRDIST_INV`, `PLIRON_INLINE_SWITCHSHAPE`,
`PLIRON_INLINE_TRAMPOLINE`, `PLIRON_LOOPVEC_BAND1_ALLTRUE`, and
`PLIRON_SLP_PAIR_INV` on top of `b81bc946`.
*(Commit boundary: `4ba8f608`..`e6beeb7a` — 20 B `UseSlot`/`NodeLinks` +
`PLIRON_COLMAP_HASH_HOT=1` — landed mid-measurement and is not included in
the `1fab892e` numbers below.)*

**Overall 101** (`100.65` across the 5 measured axes, weight 80; `100.52` incl.
carried `COR 100`, weight 20 — `COR` not present locally in this worktree; prior
`b81bc946`: `101.00` / `100.80`; `70405d6b` `ctime-v2`: `100.27`; `86364df5`:
`100.18`; `7c797dd1`: `100.09`; Round 20 `e5d6bd47`: `99.91`; Round 15
`6806f92c`: `100` / `99` no-COR; prior `ctime-v1` Round 9 `ea8282cd`: 101,
Round 5: 100, 2026-12-08: 98, 2026-11-16: 95, 2026-11-07: 94).

| SPD | CMP | MEM | SIZ | STK | COR |
|---|---|---|---|---|---|
| **106** | **102** | **93** | **88** | **102** | *100 (carried)* |

| category | weight | pliron/LLVM | rating | from |
|---|---|---|---|---|
| SPD runtime speed | 30 | 0.919 | 106 | *carried from `b81bc946`*: native 0.872 (19 kernels) · wasm 0.969 (16 kernels, single-layout) |
| CMP compile time | 15 | 0.971 | 102 | 14 inputs, `ctime-v3` (`1fab892e`; `v2 1.000`, `v1 0.895`; **9/14 <= 1.00x**, `regex-wasm 0.74x`, `kernels-wasm 0.76x`, `miniz-oxide 0.78x`, `regex-syntax 0.89x`, **`syn 0.92x`**, `num-bigint 0.92x`, `unicode-norm 0.92x`, `serde-json 0.93x`, `futures-util 0.98x`, `gimli 1.03x`, `serde-derive 1.10x`, `aho-corasick 1.22x`, `kernels 1.24x`, `regex-automata 1.39x`) |
| MEM compile memory | 10 | 1.104 | 93 | peak RSS, 14 inputs, `ctime-v3` (`1fab892e`; `v2 1.116`, `v1 1.105`; **`syn 0.90x`**, `unicode-norm 0.98x`, `futures-util 0.99x`, `serde-derive 1.00x`, `gimli 1.05x`, `regex-wasm 1.10x`, `serde-json 1.11x`, `regex-automata 1.14x`) |
| SIZ code size | 10 | 1.187 | 88 | machine code, 14 inputs, `ctime-v3` (`1fab892e`: `1.190` excl. wasm module; `v2 1.124`, `v1 1.098`; **`syn 0.74x`**, **`gimli 0.87x`**, `serde-derive 0.98x`, `num-bigint 1.41x`, `serde-json 1.49x`, `miniz-oxide 1.50x`) + carried wasm module `1.14` (`109 KiB` vs `96 KiB`) |
| STK stack frames | 15 | 0.971 | 102 | *carried from `b81bc946`*: `regex-syntax`, 339 shared fns (`46,336` B vs LLVM `47,728` B; up from `0.986x` / `101`) |
| COR correctness | 20 | *1.000* | *100* | *carried from 2026-12-19 20/20 `crates.py --tier 1` run on `7eda90ef`, `aarch64-apple-darwin` (`big-vps` last run 2026-12-08); not present in this worktree* |

- **macOS `bench/appbench-ext` (`1fab892e`, 5 interleaved rounds, 5/5 OK)**:
  geomean **`wall 1.048x · ins 1.112x · cyc 1.042x`** (vs `b81bc946` `1.044x / 1.113x / 1.044x`): **`chacha_arx` `0.992x` wall / `1.012x` ins / `0.993x` cyc**, **`bigint_modpow` `1.003x` wall / `1.060x` ins / `1.003x` cyc**, `fft_f64` `1.085x` wall / **`1.063x` ins** (down from `1.071x`) / `1.081x` cyc, `petgraph_alloc` `1.081x` wall / `1.190x` ins / `1.062x` cyc, `lz4_roundtrip` `1.087x` wall / `1.252x` ins / `1.076x` cyc.
- **macOS `bench/heldout` 8/8 (`1fab892e`, `ab.py`, 5 interleaved rounds)**:
  geomean **`wall 1.036x · ins 1.007x · cyc 1.030x`**, total `__text` **`3,825,984 B` vs LLVM `3,352,704 B` (`1.141x`)**; **`rust-html-rewriter` `__text` `676,656 B` (`1.153x`, `-39,552 B` / `-5.5%` vs `716,208 B` at `2551dcca`)**, `rust-protobuf 0.960x` wall / `0.974x` ins, `blind-sig 0.984x` wall / `0.998x` ins, `rust-json 0.984x` wall / `1.008x` ins.
- **x86-64 Linux (`big-vps`, `b81bc946`, `ctime-v3` med/3 + `frames.py`, 2026-12-20 — carried)**:
  **`MEM 1.337x (79)`** *(`v2 1.373x`, `v1 1.339x` — down from `1.462x / 73` at `f0dee821`; `syn 1.47x`, `futures-util 1.03x`, `unicode-norm 1.05x`, `gimli 1.08x`)* ·
  **`SIZ 1.215x (86)`** *(`v2 1.164x`, `v1 1.146x` — down from `1.228x`; `syn 0.79x`, `serde-derive 0.97x`, `gimli 1.03x`)* ·
  **`STK 0.983x (101)`** *(`regex-syntax`, 337 shared fns, `43,072` vs `43,824 B` — **inverted from `1.025x / 98`, now beats LLVM on x86-64 too**)* ·
  `CMP 1.115x (92)` *(`v2 1.117x`, `v1 1.096x`; `syn 0.87x`, `unicode-norm 0.91x`, `kernels-wasm 0.94x`, `miniz-oxide 0.95x`, `regex-wasm 0.96x`, `gimli 1.00x` — **noisy: host load jumped `14.34 → 50.51` on 8 cores during `ctime-v3`**)*.

Prior `70405d6b` (`2026-12-19`, `nightly-2026-10-22`, `ctime-v2`): Overall **100** (`100.27`) — SPD `107` (`0.902`: native `0.883`, wasm `0.922`), CMP `99` (`1.009`), MEM `88` (`1.179`), SIZ `92` (`1.122`), STK `101` (`0.986`), COR `100` (`1.000`).
Prior **x86-64 Linux (`big-vps`, `70405d6b` `PLIRON_PLACE_MERGE=5` / `01574690` `PLIRON_VCONST_DEDUP=1`)** synced 2026-12-19 (`nice -n 10`,
`history/2026-12-19-vconst-dedup-and-x64-pmu.md`,
`history/2026-12-19-round3-x64-jmp-layout.md`): **`ctime-v2`** (8 inputs, `7eda90ef`) **CMP `1.146x` (`87`; `v1` `1.138x` / `88`, up from Dec 15 `1.409x` / `75`)**, **MEM `1.477x` (`68`; `v1` `1.424x` / `70`, single-arena 10 s `dirty_decay_ms` retention)**, **SIZ `1.196x` (`84`; `v1` `1.172x` / `85`; `gimli` `1.043x` `55,801/53,507 B`, `syn` `0.841x`, wasm byte-identical to macOS)**; **8-app PMU (`appbench`, 7 interleaved rounds vs fresh LLVM, 8/8 exact checksums)** at `01574690`+`PLIRON_PLACE_MERGE=5`: **insns `0.9935x`**, **cycles `0.9720x`**, **branches `1.0117x`**, **branch-misses `0.9674x`** (`-1.32%` cyc / `-4.96%` bm / `-31,893 B` `llvm-size` `text` `4,761,138 -> 4,729,245 B` vs `01574690`; `01574690` `.text` was `3,209,287` vs LLVM `2,845,687 B`, `1.128x`, `-20,480 B` from `PLIRON_VCONST_DEDUP=1`; `compress_inner` bwd `jmp`s `50 -> 18`, `decompress_fast` `23 -> 7`, `write_toml_value` `34 -> 12`; `hashbrown_100k` `cyc 0.9957 -> 0.9553x`, `flate2_deflate` `cyc 1.0590 -> 1.0388x`, `regex_search` `cyc 0.9537 -> 0.9429x`, `toml_roundtrip` `ins 1.0519 -> 1.0496x`).
Earlier full x64 card (`0f0d4624`, 2026-12-15 UTC) was **Overall 93** — SPD **111**
(`0.856`: native `0.818`, wasm `0.896`), CMP **75** (`1.409`), MEM
**63** (`1.679`; `syn` RSS `2.27x`, up from `1.544` / `69`), SIZ **86**
(`1.214`, down from `1.506` / `70`; native 3-input geomean `1.186`,
`syn` `0.843x` LLVM, wasm module `1.28` from `1.58`), STK **98**
(`1.025`, 335 shared fns), COR **100** (`1.000`, carried from the
2026-12-09 20/20 `crates.py` run). The run shared the host with other
lanes' builds (load 13-26), so the wall-clock lanes are suspect both
ways — native `sortw`/`tokenize`/`strwork` read `1.7-2.2x` while
`chars_*`/`iterw`/`matmul` read `0.4-0.6x`; SIZ and STK are byte
counts and firm, MEM is peak RSS and near-firm. The 12-09 `1c21e5bf`
card (`Overall 92`, SPD `0.928`, CMP `1.272`, MEM `1.544`, SIZ
`1.506`, STK `1.079`) was also taken under load. Windows x86-64 full card was
last measured 2026-11-29; sanity-checked 2026-12-19 at `40e04973`
(`desktop-e1abthn`, isolated `D:\pliron-r22-check`, `BelowNormal`): release
`rustc_codegen_pliron.dll` built cleanly (610.8 s) and `tests\std\main.rs`
(`-O -C codegen-units=8`, incl. `catch_unwind`) matched stock `rustc` exactly
(`STD_EXACT_MATCH=OK`, 7 lines).

Note: as of 2026-12-19 (`history/2026-12-19-corpus-breadth-ctime-v3.md`),
`harness/ctime.py` defaults to schema **`ctime-v3`** (14 inputs: keeps all 8 `v2` inputs
and adds `serde-derive`, `serde-json`, `miniz-oxide`, `num-bigint`, `unicode-norm`,
`futures-util`; `--v2` runs the 8-input fast sweep, `--v1` the original 5; interleaved
by default). The scoreboard table above remains on `ctime-v2` for historical continuity.
At the same backend (`86364df5`, med/5 interleaved, macOS `aarch64`):
- **`ctime-v3` (14 inputs)**: **`CMP 1.053x (96)`**, **`MEM 1.173x (89)`**, **`SIZ 1.203x (87)`**
  (`v2` subset `1.005/1.185/1.122`, `v1` subset `0.947/1.161/1.107`), making `SIZ` the worst axis
  (`num-bigint 1.59x`, `miniz-oxide 1.55x`, `serde-json 1.47x`; `serde-derive` 1.84 MB at `0.99x`).
- **`bench/appbench-ext` (5 new runtime shapes, med/5 interleaved)**: geomean **`wall 1.242x /
  ins 1.271x / cyc 1.209x`** (`fft_f64 1.842x / 1.743x ins`, `petgraph_alloc 1.440x / 1.348x ins`,
  `lz4_roundtrip 1.085x / 1.229x ins`, `bigint_modpow 1.025x / 1.136x ins`, `chacha_arx 1.000x / 1.012x ins`).
- **`crates.py --only-tier 2` refresh (`86364df5`, `--deps stock`, 9/11 ok)**: caught **2 longstanding pliron-only crashes**
  (fixed in `9f97c568` and `d86627b3`, verified green on `d86627b3` release dylib:
  `tokio-1.54.1` **`2310/0`**, `283.8 s`, `change_waker` fixed; `serde_json-1.0.154` **`241/0`**, `36.4 s`, `test_effectively_string_keys` fixed).
- **Tier 1 expanded 20 → 24 crates**: promoted `unicode-normalization-0.1.26` (`14/0`, 2.6 s),
  `lz4_flex-0.14.2` (`29/0`, 29.2 s), `rustfft-6.4.1` (`143/0`, 31.1 s), and `serde_json-1.0.154`
  (`241/0`, 36.4 s). All 34 tier-1+2 crates are now green (tier 2 re-verified **10/10 ok**, `4,070` passing tests, `0` pliron-only, on `big-vps` x86-64 Linux at `cca42808`).
- **Wasm parity audit (`b501155d`, `nightly-2026-12-19`, macOS — `history/2026-12-20-wasm-parity-audit.md`)**: refreshed `bench/wasm` (`--perturb=8`) **`0.959x`** (16 kernels; `matmul −52.4%`, `tokenize −31.5%`, `iterw −22.3%`, **`chars_ascii +59.0%`**, `contains_rng +12.9%`, `strwork +12.8%`, `parse_only +8.4% [−4.6..+12.6%]`); `wasmbench.wasm` `98,561 → 112,518 B` (**`1.142x`**, `Code +11,688 B` = `83.7%`, concentrated in `[1024, 4096)` **`+17,549 B`**); `kernels-wasm` `Code` `27,414 → 32,372 B` (**`1.181x`**, `k_hmget` SipHash 2×, `k_matmul_prep` 3.73× insns). **`+simd128` audit**: emits real `v128` ops (not scalarized), **but bounces every `v128` through a 64 B `__stack_pointer` frame** (`3.25–4×` `v128` ops, `wpeep` treats `v128` locals as opaque, `autovec_add_i32` stays scalar).
- **`dsa` large-workspace viability (`fd07a150`, `dsa` `78015b55`, `nightly-2026-12-19`, `big-vps` x86-64 — `history/2026-12-20-dsa-viability.md`)**: fresh shallow clone (45 workspace members, 2,228 lock pkgs, 10 Rust submodules; `cargo metadata --offline` exit `0`, 0 `asm!`/`#![feature]` hits across `host/`, `lina/`, `loro/`, `gpui-kit/`, `vortex/`). **13/13 host crates built, linked, and matched stock exactly** (`--deps stock`, `lto=off`, `-fuse-ld=bfd`): **`1,005/1,005` passing tests**, `7` shared failures, **`0` pliron-only failures, `0` crashes, `0` ICEs** — incl. `literate-eval --no-default-features --features gen` (`469` passed, `6` shared fail). **⚠️ Exposes a larger real-world RSS gap than `ctime-v3`**: peak RSS geomean **`1.921x`** (vs `ctime-v3` `1.462x` on `big-vps`) — **`literate-seal` `3.102x` (`1.38 GB`)**, **`literate-mls` `2.830x` (`1.09 GB`)**, **`literate-eval-gen` `2.419x` (`5.35 GB` vs `2.21 GB`)**; rebuild wall `1.239x` (11 non-spike crates; `eval-gen` `1.339x`); whole-bin `.text` `+6.94 MB` across 10 `--lib` crates (`eval-gen` **`+3.48 MB`**).
- **Post-rebase reference card (`f0dee821`, `nightly-2026-12-19`, LLVM 23.1.8 — `history/2026-12-19-post-rebase-f0dee821.md`)**: fresh `target/ctime-deps`, `med/5` interleaved vs new stock nightly. Pre-rebase `8c34f688`/`8c670220` (`nightly-2026-10-22`) stays below as the historical mission record.
  - **macOS `aarch64`**: `ctime-v3` (14) **`CMP 0.890x (108)`** *(cold `r1` `1.500x`, `1.299x` ex-`kernels`)* · **⚠️ `MEM 1.201x (87)`** *(was `1.150x`, `syn` `644→826 MB`, `serde-derive` `613→756 MB`; `PLIRON_STEPCACHE=0` still `1.28x`/`1.38x`)* · **`SIZ 1.206x (87)`** (`aho-corasick 1.25→1.36x` is LLVM `−7.9%`). `appbench-ext` (5/5 OK): **`wall 1.205x · ins 1.144x · cyc 1.183x`** — `bigint_modpow` `0.975→1.664x` wall *(fixed by `3e787347` `PLIRON_CARRYCHAIN`: re-measured at `698a859d` macOS **`1.017x` wall / `1.065x` ins / `1.017x` cyc**)*; `P 20.3→33.5 ms` was pre-`3e787347`.
  - **`big-vps` x86-64 Linux**: `ctime-v3` (14) **`CMP 0.974x (102)`** *(cold `r1` `1.305x`)* · **⚠️ `MEM 1.462x (73)`** *(was `1.400x`, `regex-automata` `886→1,003 MB`, `num-bigint` `463→541 MB`)* · **`SIZ 1.228x (85)`**. `appbench-ext` (5/5 OK, `perf stat`): **`wall 1.310x · ins 1.328x · cyc 1.307x`** — **⚠️ `bigint_modpow` `1.329→1.612x` wall** (`P 44.6→54.1 ms`, `L 33.5→33.6 ms`, `ins 1.358→1.361x`); `fft_f64` `1.397→1.521x` wall (LLVM `32.5→30.9 ms`, pliron `1.937x` ins flat).
  - **Windows x86-64 MSVC (`DESKTOP-E1ABTHN`, NVMe `C:\pliron-win-post`)**: `ctime-v3` (13/14, `med/3` per-input; `futures-util` missing cached dep) **⚠️ `CMP 1.703x (62)`** *(dominated by `PLIRON_STEPCACHE=1` bimodal ~1.2 s NTFS stalls — `STEPCACHE=0` drops `unicode-norm` `1913→493 ms (0.96x)`, `kernels` `1944→1155 ms (1.63x)` — plus LLVM 23.1.8 got 18–32% faster; `PLIRON_STEPCACHE` now gated off by default on Windows via `#[cfg(not(windows))]`)* · **`MEM 1.241x (84)`** *(`syn` `1.52→1.72x`, `serde-derive` `1.71→1.87x`)* · **`SIZ 1.217x (86)`**. `appbench-ext` (5/5 OK, wall only): **`wall 1.453x`** (`fft_f64` `1.115→2.522x` is LLVM 23.1.8 `121.9→49.1 ms`, pliron `135.9→123.9 ms`; `bigint_modpow` flat `1.541→1.555x`).
- **End-of-mission capstone addendum (`8c34f688`, historical pre-rebase `nightly-2026-10-22` record — `history/2026-12-19-capstone-8c670220.md` §7)**: adds default-on `PLIRON_WIDE128_NARROW` (`c47a60a6`) and `PLIRON_XCGU_LEAF=256` (`8c34f688`). `appbench-ext`-only refresh (`med/5`, 5/5 OK; `ctime-v3` carried from `8c670220` below):
  - **macOS `aarch64`**: **`wall 1.099x · ins 1.126x · cyc 1.079x`** (`petgraph_alloc` **`1.354x -> 1.202x` ins**, `−11.2%`; `fft_f64` `1.061x` wall; `bigint_modpow` `0.975x` wall).
  - **`big-vps` x86-64 Linux**: **`wall 1.270x · ins 1.330x · cyc 1.265x`** (`petgraph_alloc` **`1.516x -> 1.320x` ins**, `−12.9%`; `fft_f64` `1.397x` wall, `1.937x` ins).
- **Capstone `8c670220` — 3-platform post-flip snapshot** (`history/2026-12-19-capstone-8c670220.md`, `harness/capstone.py`; includes default-on `PLIRON_STEPCACHE`, `VSHUF256_SPLIT`/`AVX1_YMM`/`VEC_FMA`, x64 `ADDRDIST`, AVX2 gathers, `03d5be10`, `f7bbf822`):
  - **macOS `aarch64` (`med/5`)**: `ctime-v3` (14) **`CMP 0.921x (106)`** *(warm stepcache; cold `r1` `1.158x`, `1.042x` ex-`kernels`)* · **`MEM 1.150x (90)`** · **`SIZ 1.200x (87)`** (`v2` `0.922/1.163/1.120`, `v1` `0.846/1.143/1.104`); `appbench-ext` (`med/5`, 5/5 OK) **`wall 1.109x · ins 1.155x · cyc 1.096x`** (`fft_f64` **`1.877x -> 1.083x` wall**).
  - **`big-vps` x86-64 Linux (`med/5`)**: `ctime-v3` (14) **`CMP 1.022x (98)`** *(cold `r1` `1.101x`)* · **`MEM 1.400x (76)`** · **`SIZ 1.231x (85)`** (`v2` `1.064/1.435/1.172`, `v1` `1.047/1.377/1.152`); `appbench-ext` (`perf stat`, `med/5`, 5/5 OK) **`wall 1.288x · ins 1.367x · cyc 1.287x`** (`fft_f64` **`29.866x -> 1.385x` wall**, `1,039.59 -> 46.30 ms`, `22.5×` faster!).
  - **Windows x86-64 MSVC (`DESKTOP-E1ABTHN`, NVMe SSD)**: `ctime-v3` (13/14, `med/3` per-input; `futures-util` missing cached dep) **`CMP 1.119x (92)`** *(cold `r1` `1.195x`)* · **`MEM 1.239x (85)`** · **`SIZ 1.230x (85)`** (`v2` `1.018/1.260/1.148`, `v1` `0.944/1.230/1.110`; `num-bigint` `2.44x -> 1.33x`); `appbench-ext` (`med/5`, 5/5 OK, wall only) **`wall 1.342x`** (`fft_f64` **`11.591x -> 1.115x` wall**, `1,439.69 -> 135.94 ms`, `10.6×` faster!).
- **Refreshed `d86627b3` pre-flip breadth baselines** (`history/2026-12-19-corpus-breadth-ctime-v3.md`):
  - **macOS `aarch64`**: `ctime-v3` (14, `med/3`) **`CMP 1.062x · MEM 1.168x · SIZ 1.200x`** (`v2` `1.000/1.187/1.120`, `v1` `0.925/1.173/1.105`); `appbench-ext` (`med/5`, 5/5 OK) **`wall 1.232x · ins 1.273x · cyc 1.205x`**.
  - **`big-vps` x86-64 Linux**: `ctime-v3` (14, `med/3`) **`CMP 1.220x · MEM 1.425x · SIZ 1.230x`** (`v2` `1.178/1.473/1.171`, `v1` `1.164/1.417/1.152`); `appbench-ext` (`perf stat`, `med/5`, 5/5 OK) **`wall 2.353x · ins 2.332x · cyc 2.328x`** — **`fft_f64` is `29.866x` slower (`27.981x` insns, `34.8` vs `1,039.6 ms`)**, 98.4% in 4 `rustfft` AVX `f64` butterfly/transpose routines!
  - **Windows x86-64 (`DESKTOP-E1ABTHN`, `d86627b3`, NVMe SSD `C:\pliron-win-fast`, `BelowNormal`)**: `ctime-v3` (13/14, `med/3` per-input; `futures-util` skipped — missing cached dep) **`CMP 1.114x · MEM 1.243x · SIZ 1.230x`** (`v2` `1.011/1.262/1.147`, `v1` `0.939/1.223/1.110`; `num-bigint` r2 med `2.438x` w/ `57–77%` spread, min `1.491x`); `appbench-ext` (5/5 OK, wall only) **`wall 1.622x`** (`fft_f64 11.591x`, `lz4_roundtrip 0.637x`, `petgraph_alloc 0.955x`, `bigint_modpow 1.553x`, `chacha_arx 1.026x`).
  - **`big-vps` tier-3 (`--deps stock`, 4/4 available apps green)**: **`prql-28bbf13c0482` `ok`** (`543/15` both, 0 pliron-only, `d86627b3`), **`rune-f67a45eac99e` `ok`** (`608/2` both, 0 pliron-only, w/ OpenSSL 3.5.9 dev, `d86627b3`), **`nushell-4c175fa99ad9` `ok`** (`3504/5` both, 0 pliron-only, w/ OpenSSL 3.5.9 dev, `d86627b3`), **`rapier-a306004de244` `ok` at `cca42808`** (`f7bbf822` implemented `llvm.x86.sse.{st,ld}mxcsr`; `rapier2d 16/0`, `rapier2d-f64 16/0`, `rapier3d 19/0`, `rapier3d-f64 15/0`, `rapier3d --doc 81/0` w/ 15 ignored, `collider_removal_before_step` & `PhysicsPipeline::step` green; regression wired in `tests/asm/x86_mxcsr.rs`). `rust-compression` (sightglass) also verified byte-exact green at `cca42808` (`03d5be10` RELOADFOLD/TWOADDR TAILDUP fix: `PLIRON_RC=0`, gzip `220 B` `320970fc…`, brotli `31 B` `49e1c2e4…`). `uiua`/`makepad` absent.

Earlier: as of 2026-12-19 Round 11 (`history/2026-12-19-round11-offset-linux-jearena-ctime-v2.md`),
`harness/ctime.py` defaulted to schema **`ctime-v2`** (8 inputs: keeps all 5 `v1` inputs
and adds `aho-corasick`, `regex-automata`, `gimli`; `--v1` replays the original 5).
Baseline `ctime-v2` (macOS `aarch64`, `bb0cd03a`, `--runs 3`): **`CMP 1.015 (99)`**,
**`MEM 1.188 (88)`**, **`SIZ 1.216 (86)`** (`86` incl. `wasmbench.wasm 1.136x`) —
exposing **`regex-automata`** (`1.344x` wall, `1.381x` RSS `+203M`, `1.455x` text `+233 KB`)
and `gimli` (`1.390x` text). Round 12 (`history/2026-12-19-round12-ra-gimli-linux-alloc.md`)
attributed all three: `gimli` is **81.5% (`19,174 B`) missing `SwitchToLookupTable`**
(`DwOp::static_string` `95.6x`, `register_name` `24–48x`); `regex-automata` is a
`PLIRON_INLINE` cascade (`btree::node::Handle::insert_recursing` `256 -> 9,904 B`!) plus
`TAILDUP` (`-21 KB`) and `MEMFAST_SMALLFN` (`-18 KB`), not dead generics; and Linux `rustc`
statically links unprefixed `tikv_jemalloc_sys` (`mallctl` not in `.dynsym`), confirming
`pliron-cfg/src/jearena.rs` is a silent no-op on `x86_64-linux`.
Round 13 (`history/2026-12-19-round13-lutcorr-linux-mmap-smallfn.md`):
- **`PLIRON_LUTCORR` fixed & enabled by default** (`12bf4821`, `0039f380`, gate 159/159 green):
  8/8 `ctime-v2` smaller — **`gimli` `1.390 -> 1.173x` (`-13,078 B`, `-15.58%`)**, `syn -1,584 B`,
  `regex-syntax -592 B`, `regex-automata -448 B`; **`v2` SIZ `1.216 -> 1.188x`**, **`v1` SIZ
  `1.128 -> 1.125x`**; `strwork` native `-2.177%` insns/op (`REAL win`), wasm `-1.3%`.
- **Linux x64 `mmap_slab` vs jemalloc** (`big-vps`): `Context` slabs are only ~10–15%
  (`-9..-28 MiB`, flat wall) of the `-88..-189 MiB` dirty-page retention across jemalloc's 32 arenas;
  `MALLOC_CONF=dirty_decay_ms:0` recovers it (`1.65-1.72x -> 1.16x`, `syn 1.41x`) at `+9..41%` wall
  (`llvm-d0` only drops `-2..-11 MiB`).
- **`btree::node` cascade resolved**: `PLIRON_INLINE_ONCE` (`single=true`) is net-smaller
  (`27,152` vs `36,896 B` at `FREEMAX=500`, `38,464 B` at `ONCE=0`); the real bloat is
  `PLIRON_MEMFAST_SMALLFN=1024`. Default-off `PLIRON_MEMFAST_SMALLFN_MAX=2` (`d77093ee`) leaves
  6/8 inputs `+0 B` and cuts `regex-automata -11,904 B` + `gimli -1,472 B`.
Round 14 (`history/2026-12-19-round14-lutcorr-trampoline-mfmax-linux-dirt.md`):
- **`lutcorr::copy_trampoline` landed** (`9e5802e3`, gate 159/159 green): folds `store -> copy_blk
  (load, store out, lifetime.end) -> join` (`DwOp::static_string`, `DwAte`/`DwEhPe`/`DwCfa::fmt`);
  **`gimli` `70,844 -> 65,836 B` (`1.390 -> 1.090x`, `-18,086 B` / `-21.55%` total)**;
  **`v2` SIZ `1.188 -> 1.177x`** (`v1 1.125x`, **`v2` MEM `1.195x`** is now the worst axis).
- **`PLIRON_MEMFAST_SMALLFN_MAX=2` NOT flipped**: `big-vps` 8-app PMU caught `serde_json +0.738%`
  and `hashbrown_100k +0.459%` exact instructions for only `-2,320 B`.
- **Linux dirty-page retention closed**: `tcache:false` is noise; even serial `par1-inf1` retains
  `108–191 MiB` (matching full-parallel `dirty_decay_ms:0`), proving single-arena 10 s decay rather
  than cross-thread fragmentation.
- **`PLIRON_TAILDUP_COLD=1` / `BUDGET` closed**: `cold1` saves only `-160 B` (`<1%`) on `regex-automata`.
Round 15 (`history/2026-12-19-round15-ra-spills-worker-mem-lutcorr-split.md`):
- **`PLIRON_LUTCORR_SPLIT` + unique LUT global names** (`024ff506`, `6806f92c`, gate 159/159 green):
  peels dense clusters (`len>=8`, `span<=4096`, density `>=25%`) from sparse `i16` switches and fixes
  pre-existing `__pliron_lut.<fn>.{tabs}` name collisions (`st.counter`). **`gimli` `65,836 -> 54,412 B`
  (`0.901x`, `-29,510 B` / `-35.2%` from R12)**, **`v2` SIZ `1.177 -> 1.149x` (90)**, exhaustive 8-enum
  oracle matches LLVM bit-for-bit.
- **`regex-automata` `1.454x` attributed**: across 803 matched fns (`+22,032` insns / `+88 KB`),
  **`mov_reg +29.0%` + `ld_sp +20.0%` + `st_sp +16.9%` = `65.9%` of the gap** (`PikeVM::search_imp`
  `5,040` vs `2,100` insns; `INLINE=0` still `2.8x`/`2.0x` LLVM spills), plus `PLIRON_MEMFAST_SMALL=loop`
  on inlined `btree::node::Handle::remove_kv` (`2,475`/`1,874` vs `298`/`277`; `MEMFAST=0` cuts `-14.5 KB`).
- **Per-worker MEM composition + `TLS_CLCTX`** (`024ff506`): `vmmap` shows `523.0M` dirty heap (`97.7%`),
  thread stacks only `3.8M` across 21 threads; `stepcache`/`pipecache`/`xcgu_share`/`CGU_INFLIGHT` ~0;
  unified duplicate `STEAL_CTX` + `Pending::Pool` `Context` per CGU thread (`with_tls_clctx`).
Round 16 (`history/2026-12-19-round16-cmp-v2-clctx-fnpool4-inline-pressure.md`, zero code edits):
- **`CMP 97` (`v2`) attributed**: `regex-automata` (`1.29–1.32x`) and `syn` (`1.04–1.08x`) have identical
  CLIF+compile sums (`10.28s`), but `regex-automata` has a skewed straggler (`cgu.01 1,704ms` vs `syn 1,012ms`);
  `*pipeline*` is `5.4x` `*compile*` across all crates (`jumpthread 741–884ms`, `regalloc 809–847ms`);
  `gimli` `vrp+vrp_late` is `125.6/421ms` (`48–51%` of `cgu.2/3`).
- **`Context` reset (`reset1`/`b500`) & `FNPOOL_CAP=4` rejected** (interleaved med-of-5): `reset1` saves
  only `0–14.9M` (worker RSS is active concurrent compile working sets, not persistent high-water);
  `cap4` overlaps `base` RSS (`-6.8..+8.1M`) at `+0.5..+3.2%` time.
- **`INLINE_CALLER_MAX` stopped**: `cmax4000` (`regex-automata -17.9 KB`) touches only `small_sort_network::<u64>`
  in `kernels` (`-176 B`), causing `sortw +2.866%` insns/op and `+2.68%` cycles/op (`REAL loss`).
Round 17 (`history/2026-12-19-round17-ranges-rc-jumpthread-cgu-skew.md`, 8/8 `ctime-v2` SHA256 byte-identical, gate 159/159 green):
- **`ranges.rs` `Rc` edge maps + `jumpthread.rs` constant-factor fixes**: eliminated per-idom-hop deep
  `HashMap`/`Vec` clones in `Ranges::{at_d,known_rel,diff_bounds}`, empty-env hash in `known()`, non-`Icmp`
  block work in `dominated_conds()`, `FxHashSet` + early exits in `remove_dead_params_bl()`, and per-edge
  `Vec` allocs in `NonNull::new_ext()`. `vrp+vrp_late` **`-24.5..-57.3%`** (`gimli 132.7->56.6ms`,
  `regex-automata 472.7->212.5ms`), `jumpthread` **`-4.6..-30.3%`**, `*pipeline*` **`-11.3..-27.4%`**;
  **`ctime-v2` `CMP` `1.039 -> 1.022` (`97 -> 98`, `v1 0.991 -> 0.965`)**. `regalloc` is only `4.3-10.1%`
  of backend `pipe+comp` CPU time (`~90-96%` is our own passes).
- **`regex-automata` `cgu.01` skew attributed**: rustc assigns `35.5-41.2k` raw ops to `cgu.01/02/03` vs
  `2.2-2.7k` to `cgu.05/12` (`15-19x`), and `cgu.01` runs `1.91x/op` vs `cgu.03` (`find_fwd`, `cache_next_state`, `PikeVM`).
Round 18 (`history/2026-12-19-round18-dse-proots-loadfwd-parity.md`, `19689078`, 8/8 `ctime-v2` SHA256 byte-identical, gate 159/159 green):
- **Byte-identical `dse`/`proots`/`loadfwd` speedups**: `dse::Demands::union` single `entry(r)` + linear
  sorted merge (`regex-automata` `dse -30.6%`, `dse3 -33.2%`), `proots::facts_cfg` `SecondaryMap` +
  `last_inst(b)` (`licm -24.2%`, `licm3 -14.8%`, `loadfwd2 -15.9%`), and `loadfwd::isolated_escapes_x`
  `SecondaryMap` + `int>=32b` skip (`loadfwd -8.9%`, `loadfwd2 -9.3%`, `syn dse3 -16.4%`). Cross-pass
  `CFG`/`DT`/`LA` recomputation is only `7.0%` of `*pipeline*` (`2.6%` of total) across 18+ callers.
- **Fresh `parity.py` checkpoint (`19689078`, `ctime-v2`)**: **`CMP 1.015 (99, v1 0.964)`**, `SPD 0.916 (106)`,
  `MEM 1.199 (87)`, `SIZ 1.148 (90)`, `STK 0.975 (102)`, Overall **`100`**.
Round 19 (`history/2026-12-19-round19-verification-x64-sync-endgame.md`, `7eda90ef`, zero compiler edits):
- **Fresh verification**: `crates.py --tier 1 --profile release` **20/20, 0 pliron-only** (`COR 100` fresh,
  `regex-automata` 723/0 in 107.7s vs stock 165.3s); `gate.py --only wasm` **passed in 36.3 s** (`wasm 23.6s`).
- **`big-vps` x86-64 sync** (`nice -n 10`): `ctime-v2` **`CMP 1.146x (87, v1 1.138x / 88)`**,
  `MEM 1.477x (68, v1 1.424x / 70)`, **`SIZ 1.196x (84, v1 1.172x / 85, gimli 1.043x, syn 0.841x)`**;
  8-app PMU **`cyc 0.979x`**, `ins 1.006x`, **`wall 0.983x`** (`.text` `-14.9 KB` vs Dec 16 `def`) —
  **caught `flate2_deflate +14.4%` exact-instruction regression** (`1.318B -> 1.508B`, `compress_inner
  0x1ee0 -> 0x1f28`) pinned between Dec 17 07:50 UTC and `7eda90ef`.
Round 20 (`history/2026-12-19-round20-flate2-safe-leaf-fix-final-board.md`, `e5d6bd47`, gate 159/159 green):
- **Fixed `instcombine::safe_leaf`** (`pliron-ir-opt/src/instcombine.rs:1202`): `if !seen.insert(a) ||
  seen.len() > 256 { return false; }` aborted the DFS on shared operands (`PLIRON_CONSTINTER=1` sharing
  `1` across `add(sub(x, 1), 1)`), dropping 3 folds in `compress_inner` and blocking `egraph`'s
  `load.i16` merge. Split to `continue` on revisit; added `safe_leaf_handles_shared_operand` (fails
  before fix, passes after); `PLIRON_CONSTINTER` stays ON.
- **Recovered x64 8-app PMU (`big-vps`)**: `flate2_deflate` **`1.138x -> 0.994x` LLVM insns**
  (`0.999x` vs Dec 16 `def`, `compress_inner 0x1f28 -> 0x1ee0`), geomean **`cyc 0.967x` / `ins 0.989x`
  / `wall 0.970x` LLVM** (`.text` `-14,962 B` vs Dec 16 `def`).
- **Final macOS `parity.py` board (`e5d6bd47`, `ctime-v2`)**: **`SPD 107 (0.902x)`**, `CMP 98 (1.026x,
  v1 0.975x)`, `MEM 87 (1.200x, syn 1.007x)`, `SIZ 90 (1.148x, gimli 0.901x, syn 0.815x)`, `STK 102`,
  `COR 100` (fresh), **Overall `100` (`99.91`)**.
Round 21 (`history/2026-12-19-round21-repart-prune-fref-nowrite-fast-closeout.md`, `58cc92af`..`7c797dd1`, gate 159/159 green):
- **`PLIRON_REPART_PRUNE_FREF`** (default-on): recomputes `foreign_ref` post-`cut_copies` and demotes
  single-foreign-copy (`<= 1`) `repart`-promoted `Hidden` roots back to `Internal` — **6/6 monotonic
  native `ctime-v2` win (`-5,232 B` total**: `kernels -288 B`, `regex-syntax -400 B`, `syn -64 B`,
  `aho-corasick -768 B`, `regex-automata -3,712 B`, `gimli +0 B`), zero MEM cost.
- **`PLIRON_NOWRITE_FAST`** (default-on): flat `Vec<bool>` reverse BFS replacing `nowrite`'s `WriteFx`
  `ascent!` run — 8/8 `ctime-v2` SHA256 `IDENT`, `regex-wasm` RSS **`300.2 -> 292.4 MiB` (`-7.8 MiB`)**.
- **Updated `ctime-v2` (`7c797dd1`)**: **`CMP 1.013 (99, v1 0.972)`**, **`MEM 1.194 (87, v1 1.171)`**,
  **`SIZ 1.146 (90, v1 1.123)`**, **Overall `100` (`100.09`)**.

What moved across Rounds 6-9 (`history/2026-12-19-round9-fnpool-constload-parity.md`):
- **MEM `1.276` (82) -> `1.169` (89), SIZ `1.157` (89) -> `1.130` (91),
  SPD `0.919` (106) -> `0.911` (107), Overall `100 -> 101`** across
  `concrete_op` removal (`6b59472b`), `PLIRON_LTO_STREAM` (`c0f57458`),
  `PLIRON_PUNROLL_KEXIT_WASM=2` (`745ba6f6`), `OpSpan` attributes
  (`5a544758`), compact `op_kind` (`cbf608a2`), boxed `BasicBlock::attributes`
  (`f2e4b1fb`), `PLIRON_FNPOOL_CAP=6` (`ea8282cd`), `PLIRON_CONSTLOAD_UNIFORM`
  (`ea8282cd`), and wasm std `--remap-path-prefix` (`80351cff`).
  `wasmbench.wasm` dropped `123,842 -> 110,686 B` (`1.271 -> 1.136x`,
  `-13,156 B`) and `syn` peak RSS reached **`1.002x` LLVM**.
  `PLIRON_CGU_INFLIGHT=8` strictly dominates `6/4/2` on `15*CMP+10*MEM`.

What moved since 2026-12-08 (`history/2026-12-19-memfast-nodrop-parity.md`):
- **MEM `1.400` (76) -> `1.276` (82), SIZ `1.337` (79) -> `1.157` (89),
  CMP `0.997` (100) -> `0.934` (105), STK `1.022` (98) -> `0.976` (102),
  Overall `98 -> 100`** across `PLIRON_CONSTINTER` (`c4b1f9cb`),
  `PLIRON_NOCAP_FAST` + `PLIRON_WASM_LOWCAP=32` (`058091d7`),
  `PLIRON_WASM_NOREALIGN` + `PLIRON_WASM_STKORDER` (`a4e72824`),
  `LTO_IR` dedup (`988d0d57`), `PLIRON_MEMFAST_NOCOLD` (`89c37027`),
  `PLIRON_LTO_Z=2` (`a529eaa0`), and `PLIRON_MEMFAST_NODROP` (`93db402c`,
  `regex-syntax -3,248 B`). The wasm bench module dropped `1.57 -> 1.27`
  (`149 -> 120 KiB` vs `95 KiB` LLVM).

What moved on 12-08 (`history/2026-12-08-repart-affinity.md`,
`history/2026-12-08-scorecard-and-fuzz-fixes.md`):
- **SIZ `1.514` (70) -> `1.337` (79), MEM `1.481` (72) -> `1.400` (76),
  CMP `1.007` (99) -> `0.997` (100), Overall `97 -> 98`** after
  `1c21e5bf` defaulted `PLIRON_REPART=affinity` on (backend-owned
  call-graph CGU repartitioning + private-root internalization +
  targeted cut-edge copies, replacing legacy `xcgu` on non-incremental
  optimized native multi-CGU builds). Native 3-input SIZ dropped from
  `1.492x` to `1.163x` LLVM on macOS (`kernels 1.271x`, `regex-syntax
  1.372x`, `syn 0.903x` LLVM — 10% smaller than LLVM) and `SIZ` jumped
  `1.672 -> 1.506` (`63 -> 70`) on x86-64 (`big-vps` gate 152/152
  green). The 3 wasm SIZ inputs (`1.50–1.57x`) remain untouched.
- **Earlier 12-08 (`c6d07c11`)**: `PLIRON_IRCOMPACT` moved MEM
  `1.523 -> 1.481` (`70 -> 72`), plus five fuzz/gate correctness fixes
  landed (`ae9869e8`..`c6d07c11`). The opt-in `PLIRON_CONSTINTER` and
  `PLIRON_XCGU_HOME_DATA` levers are still default-off.

How the 12-07 numbers were judged (`history/2026-12-07-quiet-parity.md`):
`harness/parity.py` ran twice between 04:20 and 04:47 on a machine with
60-76% of its CPU idle (three to four cores of Spotlight and browser
work, no other builds), and the 2026-11-16 backend was rebuilt and
measured in the same hour as a control.

- **CMP 0.930 -> 0.991 is a real regression.** The two runs gave 1.010
  and 0.991, an interleaved 7-round A/B 0.985, and the 11-16 backend
  still measures 0.926 on the same machine in the same hour. By input
  (12-07 / 11-16 backend, wall): syn 1.22 / 1.10, regex-syntax 1.12 /
  1.00, kernels-wasm 0.99 / 0.72, regex-wasm 0.92 / 0.89, kernels 0.75 /
  0.97. Not bisected.
- **wasm 0.922 -> 0.890**: both 12-07 runs 0.890 (12-08: 0.892 / 0.891),
  and an independent `--perturb=8` run at 01:20 gave 0.893. `matmul`
  0.731 -> 0.468 carries most of it; `parse_only` (0.888 -> 0.949) and
  `sieve` (0.967 -> 1.018) went the other way.
- **Native stays ~0.873.** The two 12-07 runs gave 0.887 and 0.864 (12-08:
  0.899 and 0.876), and the 11-16 backend measured 0.891 that hour: the
  lane repeats to about +-1.5% on the geomean and +-5% on a kernel, and
  today's backend is inside that. Individual kernels did move against the
  11-16 backend on both runs, so those rows of the table below are stale:
  `chars_ascii` now about 0.65 and `sortw` about 0.99 (regressions),
  `iterw` about 0.60, `arrayvec` about 0.87 and `varint_postcard` about
  0.80 (improvements).

Since the 2026-11-16 card: SIZ 1.580 -> 1.514 (wasm bench module 1.83 ->
1.57, 95 KiB LLVM vs 149 KiB pliron; five-input machine-code geomean
1.503), STK 1.259 -> 1.022, MEM 1.454 -> 1.523, CMP 0.930 -> 0.991, wasm
runtime 0.922 -> 0.890. The 12-06 full run happened under heavy load
(load 40-155) and its timing lanes were never used
(`history/2026-12-06-parity-card.md`).

**Native kernels** (benchfmt + benchstat, 2026-12-19 `93db402c` `parity.py` run):

| kernel | LLVM | pliron | pliron/LLVM |
|---|---|---|---|
| arrayvec | 3.950 ms | 3.710 ms | 0.939 ◄ faster |
| chars_alpha | 1.468 ms | 1.958 ms | 1.333 ▲ slower |
| chars_ascii | 1.559 ms | 0.841 ms | 0.539 ◄ faster |
| chars_mixed | 10.963 ms | 11.479 ms | 1.047 ▲ slower |
| contains_rng | 1.550 ms | 1.198 ms | 0.773 ◄ faster |
| eqbug | 0.080 ms | 0.093 ms | 1.158 ▲ slower |
| fib | 10.292 ms | 9.145 ms | 0.888 ◄ faster |
| hashmap | 38.632 ms | 40.355 ms | 1.045 ▲ slower |
| hmget | 8.227 ms | 7.172 ms | 0.872 ◄ faster |
| iterw | 14.142 ms | 8.522 ms | 0.603 ◄ faster |
| matmul | 6.080 ms | 6.124 ms | 1.007 |
| nbody | 82.270 ms | 69.338 ms | 0.843 ◄ faster |
| parse_only | 260.911 ms | 285.880 ms | 1.096 ▲ slower |
| sieve | 8.573 ms | 8.488 ms | 0.990 |
| sortw | 4.886 ms | 5.182 ms | 1.060 ▲ slower |
| strwork | 10.109 ms | 10.233 ms | 1.012 |
| tokenize | 4.157 ms | 3.230 ms | 0.777 ◄ faster |
| varint | 4.576 ms | 4.467 ms | 0.976 |
| varint_postcard | 4.166 ms | 2.622 ms | 0.629 ◄ faster |

2026-12-21, after this table: `parse_only` (1.121x in the morning run)
went to **0.925x** LLVM in instructions and about **0.885x** in cycles
(5841M → 4940M per 100M, LLVM 5340M). `PLIRON_CMPCANCEL_SUB`
(the end-pointer exit test) and `PLIRON_BUNROLL_UB` (full unroll of the
`len <= 8` digit loop, as LLVM's `-unroll-max-upperbound` does) are on
by default. `strwork` is -3.2% instructions (191.07M per op, LLVM
193.71M); the other kernels are within 0.1%. `chars_alpha` runs fewer
instructions than LLVM (0.89x) but 1.10x the cycles: the gap is IPC,
not work (`history/2026-12-21-parse-only-attrib.md`). Later the same
day `chars_alpha` went to **0.89x** LLVM's cycles (5.99M → 4.84M per op,
LLVM 5.43M). The loop was bound by conditional-branch throughput (two a
cycle on the M3), and `PLIRON_RANGEFOLD_EARLY` merges `a-z | A-Z` before
`ifconv2` can split it. `chars_mixed` stays at about 1.02x
(`history/2026-12-21-chars-alpha-attrib.md`).

Fresh scoreboard at `ce4f59a9`, the evening of 2026-12-21
(`history/2026-12-21-kernel-scoreboard-ce4f59a9.md`):
- Native, interleaved exact counts: geomean **0.897x** instructions and
  **0.797x** cycles over 19 kernels, **0.926x / 0.894x** without
  `chars_ascii`. Stock LLVM's `chars_ascii` went from 1.56 ms to 9.0 ms
  with the `nightly-2026-12-19` toolchain rebase.
- Slower than LLVM in cycles: eqbug 1.18x, sortw 1.09x, chars_mixed and
  sieve 1.05x, matmul 1.045x.
- wasm (`--perturb=8`): geomean **0.913**. Behind LLVM: strwork +7.6%
  and parse_only +9.7%; parse_only is bimodal over layouts, with a range of
  -4.4..+10.3%.
- Making our inlining into `dragon::format_exact` match LLVM's moves
  strwork by less than the noise
  (`history/2026-12-21-wasm-strwork-inline-closure.md`).

Later the same evening (`history/2026-12-21-sortw-reverse-vec.md`):
- **sortw** native went to **0.908x** LLVM's instructions (was 1.305x)
  and **0.941x** its cycles (was 1.094x). `slice::reverse` is now
  vectorized; three knobs are on by default: `PLIRON_COUNT_SWAP`,
  `PLIRON_BCHECK_FOLD_REVSUB`, `PLIRON_LOADPRE_LOOPGUARD`. Native sieve
  went 0.793x -> 0.747x instructions, and the 19-kernel geomean -1.0%.
- wasm (`--perturb=8`): geomean 0.902 -> **0.897**. sieve went -6.0% ->
  -12.3% and sortw +0.6% -> -1.3%. strwork went +7.4% -> +8.6%, an
  accepted trade: `mul_pow2`'s zero fill is now a `memory.fill`, as in
  LLVM's code.
- **wasm parse_only did not regress.** It is bimodal on the 4-byte pad
  (pad=0 -4%, pad=1 +10%, LLVM flat), and `93db402c`'s module splits the
  same way. The +9.7% was `run.mjs` taking the upper element of a 4/4
  split. The even-count median now averages the middle two: +2.3%.
  Explaining the alignment sensitivity is open.

Kernel chapter close, scoreboard at `0efaae88`
(`history/2026-12-21-kernel-scoreboard-0efaae88.md`):
- **Native**, interleaved exact counts: geomean **0.872x** instructions
  and **0.788x** cycles; **0.900x / 0.884x** without `chars_ascii`.
- **wasm** (`--perturb=8`, middle-two median): geomean **0.892**.
- **strwork on wasm**: +7.6% -> **+2.7%**. The gap was not limb memory;
  dynamic `i32.load`/`store` are within 0.7M of LLVM's per run. It was
  `div_2pow10`'s 113 `u64 / 10^9` a call, expanded into a ~60-op magic
  multiply where LLVM keeps `i64.div_u`. `PLIRON_WASM_DIV64` is now on
  (`history/2026-12-21-wasm-strwork-div64.md`).
- **Still behind LLVM**:
  - native cycles: eqbug 1.10x and chars_mixed 1.05x;
  - wasm: parse_only +4.0% (the pad=1 mode only), strwork +2.7%,
    chars_mixed +2.0% and nbody +1.2%.
- **wasm hashmap** (2026-12-22): +2.1% -> **0.0%** against LLVM
  (`--perturb=8`), with `PLIRON_INLINE_ONCE_DEVIRT` default on. The gap
  was hashbrown's resize, not the probe loop: `rehash_in_place(&dyn Fn)`
  stayed a call (wasm single-caller mode 3 refuses a looping callee in a
  looping caller), so the hasher closure lived in memory and the resize
  loop reloaded the `RandomState` keys per element. Executed wasm ops at 3
  rounds 16.50M -> 15.95M (LLVM 14.71M), module -1,279 B, no other kernel
  changes (`history/2026-12-22-wasm-hashmap-attrib.md`).

**wasm kernels** (node, single-layout `parity.py` run, 2026-12-19 `93db402c`):

| kernel | LLVM | pliron | pliron/LLVM |
|---|---|---|---|
| chars_alpha | 3.682 ms | 3.810 ms | 1.067 ▲ slower |
| chars_ascii | 1.672 ms | 1.676 ms | 1.000 |
| chars_mixed | 13.294 ms | 13.369 ms | 1.005 |
| contains_rng | 3.517 ms | 3.988 ms | 1.136 ▲ slower |
| eqbug | 0.099 ms | 0.097 ms | 0.991 |
| fib | 6.764 ms | 6.271 ms | 0.931 ◄ faster |
| hashmap | 48.108 ms | 49.581 ms | 1.037 ▲ slower |
| hmget | 8.194 ms | 8.212 ms | 0.989 |
| iterw | 46.965 ms | 36.443 ms | 0.775 ◄ faster |
| matmul | 21.759 ms | 10.379 ms | 0.478 ◄ faster |
| nbody | 60.133 ms | 60.462 ms | 1.006 |
| parse_only | 272.311 ms | 260.658 ms | 0.962 ◄ faster |
| sieve | 9.943 ms | 10.510 ms | 1.054 ▲ slower |
| sortw | 4.367 ms | 4.234 ms | 0.971 |
| strwork | 12.623 ms | 14.930 ms | 1.183 ▲ slower |
| tokenize | 5.476 ms | 3.715 ms | 0.679 ◄ faster |
<!-- SCOREBOARD:END -->

The wasm table above is the 2026-12-19 single-layout `parity.py` run
(`93db402c`). The numbers in this paragraph are older: on the 2026-11-16 commit the
layout-averaged `node bench/wasm/run.mjs llvm.wasm pliron.wasm
--layouts=3 --best` gave geomean 0.928 with strwork
+6.5%, hmget +6.0%, hashmap +2.8%, nbody +1.0%, sortw +0.6%, chars_mixed
+0.4% behind and the other ten ahead by 3 to 27%. Behind LLVM: strwork
(`dragon::format_exact`), hmget and hashmap (a few percent more moves
in V8's code for the same probe loop).
`docs/history/2026-11-16-wasm-night.md` has what moved and what was
tried.

### Held-out wasm program: dsa (not in the card)

`~/code/dsa`'s `literate-wasm` (wasm-bindgen cdylib: Loro CRDT page,
the Mimas compiler and bytecode interpreter, rapier2d soft bodies),
features `eval,squish,cad`, never tuned on before 2026-11-16.
`~/code/dsa/pliron-bench/build.sh {llvm,pliron} NAME` then `node
pliron-bench/bench.mjs --llvm=DIR --pliron=DIR` (results are
cross-checked; a mismatch is reported and left out of the geomean).
2026-11-16, main at `bbd0cc5`, pliron/LLVM, median of 9 rounds on a
quiet machine, both packages built from the same dsa HEAD; all 19
workloads return LLVM's results:

| workload | pliron/LLVM | | workload | pliron/LLVM |
|---|---|---|---|---|
| vm_loop | 1.08 | | compile_page | 1.02 |
| vm_fib_rec | 0.98 | | checks_page | 1.02 |
| vm_mandelbrot | 1.11 | | live_page | 1.02 |
| vm_physics | 0.99 | | dims_page | 1.25 |
| vm_sieve | 1.02 | | game_asteroids | 1.41 |
| vm_collections | 0.96 | | game_tetris | 0.97 * |
| vm_strings | 1.07 | | crdt_edits | 0.48 * |
| vm_match | 1.01 | | crdt_sync | 0.50 * |
| vm_closures | 1.00 | | ink_strokes | 0.35 * |
| hash_text | 0.99 ** | | | |

\* not like for like: a no-op export costs 11.4 us in the LLVM module
(rust-lld's export wrappers rerun every static constructor on each
call) and 9 ns in ours; that is 16% of LLVM's `game_tetris`, 30% of
`crdt_edits`, 22% of `crdt_sync` and 49% of `ink_strokes`
(`bench.mjs` measures it and marks the rows).
\*\* 63% of a call is JS; the row reads 1.18 for whichever module is
loaded third.
The fourteen like-for-like rows (vm, pages, asteroids) are geomean
**1.06**. (The morning's table had `game_tetris` at 0.78 and the
comparable rows at 1.03: its LLVM package was built from an older dsa
HEAD.)

Open on this program:
- **Single-caller inlining**, the largest known lever: with
  `PLIRON_INLINE_ONCE=1` the fourteen rows are **1.025** (pages 0.98 to
  0.99, `vm_collections` 0.88), but the wasm kernels `hmget` and
  `tokenize` lose 13 and 17 points. The restricted modes: `=2`
  (loop-free callees) keeps every kernel and gets 1.056; `=3` (one loop
  nest per function) keeps tokenize, loses hmget, and **its dsa build
  corrupts the heap** (being bisected). The root of the hmget loss is
  that a local whose address goes to calls is treated worse than the
  `noalias` out parameter it was before inlining.
- **Code size 45.2 MB against LLVM's 18.4 MB** (49.8 before the
  recursion rule `PLIRON_INLINE_RECX_WASM`, default since `bbd0cc5`;
  35,550 functions against 19,544). Largest single functions:
  `Compiler::compile` 305 KB (LLVM 74 KB), `Search::go_explore` 276 KB.
- `game_asteroids` (rapier2d's soft-FEM assembly and solve): the gap is
  `SoftFemSystem::assemble_operator` (3.2x LLVM's self time). nalgebra's
  small products (`gemm` -> `gemv` -> `axcpy`) stayed six loops each:
  `!beta.is_zero()` on a `beta` held in a stack slot keeps the early
  `unroll` from deciding the trip, and nothing folded `fcmp` of
  constants. `PLIRON_FCMPFOLD=1 PLIRON_FMUL1=1 PLIRON_UNROLL2=1`
  (opt-in, 2026-11-17) make them straight-line; on a rapier2d driver
  (`$TMPDIR/astdrv`, four squish-style Neo-Hookean FEM bodies, 60
  steps) pliron/LLVM goes 1.57 -> 1.37 (load 7, checksums equal), `assemble_operator` self time
  761 -> 328 ms against LLVM's 173. With the later hot/warm inlining
  the wasm driver is about 1.163x LLVM; exact-count attribution
  (`history/2026-12-06-asteroids-exact-memory-control.md`) says the
  remaining function delta is explicit memory/control/index work, not
  scalar fp and not primarily native regalloc. Blanket bunroll and
  slotprom cap eviction are measured negatives. The open lever is
  nested exact-trip straightening together with small-fixed-matrix
  scalarization, plus helper-boundary copy elision. A bounded closeout
  found no small landable transform: this needs a design-scale exact
  counted-nest straightener, so the thread is attribution-complete and
  fresh effort should go to the comparably sized dims_page residual.
  The dsa row is pending: the dsa tree did not build on 11-17.
- `dims_page` (1.18 on 11-17, `pkg-pliron-flip` vs `pkg-llvm-n9`): the
  gap is mostly small functions V8 inlines on LLVM's side and cannot on
  ours. V8 inlines a wasm callee only up to 500 body bytes
  (`--wasm-inlining-max-size`). 1,506 functions are at most 500 bytes in
  LLVM's module and over 500 in ours; on `dims_page` they carry 1,143 ms
  of our self time against 352 of LLVM's (+791 of the row's +1,253 ms;
  LLVM's share sits in the callers it was inlined into). Top rows:
  `memchr_aligned` 395 vs 4 ms (1,329 vs 294 bytes), `memcmp` 163 vs 16
  (602 vs 74), `drop_glue::<DecKind>` 108 vs 0 (523 vs 239: we inline
  `drop_glue::<Literal>` into it, LLVM calls it), `Parser::at` 53 vs 23
  (1,122 vs 208), `char::is_contained_in` 39 vs 0 (1,010 vs 193). Two
  causes: search loops that `looprot` and `punroll`'s peel copy eight
  times (memchr, memcmp, `CharSearcher`: `PLIRON_WASM_SMALLFN=120`,
  default on since 2026-11-30, keeps them rolled: 308 and 85 bytes in
  the dsa module, a string-search driver 1.33x -> 1.14x), and inlining
  into small callers (the drop glue,
  `Parser::at`: `PLIRON_INLINE_V8CAP=90`, opt-in, refuses an inline that
  takes a small caller with several call sites and few calls of its own
  past about 115 lean ops, V8's 500 bytes; the driver with both knobs
  1.109 -> 1.042, V8CAP alone 1.324 -> 1.343; kernels geomean 0.927 both
  ways; rapier2d's object: 15 functions drop under 500 bytes, 19 cross
  over, +2.5% bytes. The 2026-11-30 omission bench then showed the cap
  pair costing about 2 MiB of package for no game/dims win, so V8CAP
  stays opt-in).
  `~/code/dsa/pliron-bench/v8inl.py LLVM.wasm OURS.wasm
  [profiles]` lists the class. The dsa row is
  pending (the dsa tree did not build on 11-17).
- Compile memory: the default feature set with polars and typst needs
  5-7 GB per rustc and was not built.

The module built with `PLIRON_OPT_BISECT=0` returns LLVM's results too
since `5d703d0` (two bugs in stages that run with every pass off).
`docs/history/2026-11-16-wasm-night.md` has the five bugs this program
found and what moved the numbers.

### Popular crates runtime (not in the card)

**Current baseline: 2026-12-24, `6857fa0a`** (`bench/popular/run.py`,
macOS, 5 rounds, per iteration, pliron/LLVM; exact is callgrind,
aarch64-linux-musl, `irdiff.py --iters 1 --sub`; workloads and pins in
`bench/popular/README.md`). The end of the image arc: every image knob
named below through `PLIRON_SLP_ACC_INIT` is default on. The machine was
loaded (load average 14-21, other agents), so cycles are the noisier
column; instructions take the minimum over rounds.

| crate | instr | cycles | exact (callgrind) |
|---|---:|---:|---:|
| ripgrep | 1.032x (**0.963x**††) | 0.991x (**0.985x**††) | 1.093x (0.993x††, -3.05M‡‡, 0.9857x◩, **0.9856x**◫; x86-64: 1.0294x⊞ -> **1.0073x**◪) |
| rayon (1 worker) | 1.102x (1.071x☆, **0.981x**★☆) | 1.043x (**1.009x**★☆) | 1.103x (1.102x‡‡, 1.0705x☆, 0.9811x★☆, 0.9092x◩, **0.9086x**◫; x86-64: 0.9835x⊞ -> 0.9806x◪ -> **0.9743x**◫) |
| blake3 (`pure`) | 1.009x | 1.041x | 1.011x (**1.0102x**◫; x86-64: **1.0354x**◪) |
| ruzstd (zstd slot) | 1.127x (**0.965x**☆) | 1.076x (**0.960x**☆) | 1.137x (1.130x at `e3c71e43`, 1.125x♭, 1.121x♭, 1.123x♭, 1.123x‡‡, 0.9774x☆, 1.0397x◩, **0.9390x**◫; x86-64: 1.0277x⊞ -> 1.0357x -> **0.9859x**◪) |
| image (png) | 1.106x (1.033x\*, 1.000x\*\*, 0.986x\*\*\*, 0.982x\*\*\*\*, 0.979x†, 0.979x‡, 0.974x§, 0.949x¶, **0.920x**☆) | 1.182x (1.071x\*, 1.034x\*\*\*, 1.027x\*\*\*\*, 1.020x†, 0.976x‡, **0.943x**☆, see §, ¶) | **1.045x** (1.026x\*, 0.992x\*\*, 0.980x\*\*\*, 0.976x\*\*\*\*, 0.974x†, 0.972x‡, 0.968x§, 0.942x¶, 0.963x‖, 0.950x‡‡, 0.9171x☆, 0.9322x◪, **0.9312x**◫; x86-64: 1.1771x⊞ -> 1.1406x◫ -> **1.1324x**◬) |
| arrow (polars slot) | 1.355x (1.132x⋄, **1.058x**❖) | 1.010x (0.942x⋄, **0.905x**❖) | 1.311x (1.308x at `6e3202ec`, 1.300x♯, 1.298x♭, 1.267x‖, 1.175x⋄, 1.095x⋄, 1.091x‡‡, 1.0325x❖, 1.0318x◩, 1.0056x◪, **0.9901x**◫; x86-64: 1.0953x⊞ -> 1.0647x⊠ -> 1.0620x◪ -> 1.0322x⊠ -> 1.0300x◫ -> **1.0035x**◬) |
| csv | 1.093x | 0.984x | 1.097x (1.036x‡‡, 1.0276x◩, **1.0269x**◫; x86-64: 1.0296x◪ -> **1.0288x**◫) |
| sha2 | 1.511x (**1.013x**★) | 1.016x (1.021x★, wall **0.970x**★) | 1.250x (0.9849x★, **0.9864x**◫; x86-64: 0.9953x◪ -> **0.9940x**◫) |
| httparse | 1.173x (**1.016x**✦) | 0.943x (**0.768x**✦) | 1.187x (1.028x✦, 1.0161x◩, **1.0155x**◫; x86-64: 1.0114x◪ -> **1.0109x**◫) |
| tokio | 1.221x | 1.309x | 1.224x (1.218x at `af6ce1dc`, 1.196x♭, 1.185x♭, 1.186x♭, 1.174x♭, 1.1737x♭, 1.1113x♭, 1.0989x♭, 1.0896x♭, 1.0809x♭, 1.077x‡‡, 1.033x§§, 1.029x¶¶, 1.0015x◪, **1.0017x**◫; x86-64: 1.1436x⊞ -> 1.0644x▣ -> 1.0657x◫ -> **1.0657x**◬) |

◬ **x86-64 `image` / `arrow` / `tokio` residue check at `f23832f8` (2026-12-26, `big-vps`, exact callgrind `2x - 1x`, `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` matching board LLVM, 3/3 checksums exact; [`history/2026-12-26-x64-slp-acc-partial.md`](history/2026-12-26-x64-slp-acc-partial.md))**: **`arrow` closed at `1.0035x`** (`196,375,349` vs `195,691,488`, `+683,861`, down from `1.0300x` via `PLIRON_SLP_ACC_SEL_CMP64` + 2-op `sshr.i64x2(..., 63)`; remaining gap is deferred `arrow_string::length` sliding-window `loopvec` + un-hoisted `movdqu` mask load), **`tokio` closed at `1.0657x`** (`268,257,741` vs `251,717,455`, `+16.54M`; `267.09M / 1.0611x` with `debug=none`; diffuse `poll` boundary), **`image` at `1.1324x`** (`392,968,093` vs `347,036,288`, `+45.93M`, down `-2.87M` from `1.1406x` via `PLIRON_SLP_ACC_PARTIAL`; remaining gap structural). **Fixed (2026-12-27)**: `cargo build --release` default `debug=none` previously regressed x86-64 `image` by `+33.82M` (`446.75M` vs `412.93M` `x1`; LLVM invariant: `368.53M` vs `368.53M`). Root cause: `irunroll::run_fn_with` (`irunroll.rs:1854`) called `cleanup::clean_fn` (`cleanup.rs:119`), which returned early under `st.dbg.is_some()`; running `clean_fn` under `dbg=none` merged single-pred blocks in `image::horizontal_sample` ahead of `jtr0` (63 vs 64 blocks), duplicating `Option::next`'s select/iadd/icmp chain into loop entry and latch and suppressing `jtr1`..`ivstep_derived` (`+33.30M` in `horizontal_sample`, `+33.62M` total; skipping `clean_fn` in `irunroll` won across `popular-10` with only `sha2` `+0.21M` / `+0.19%`). Removed `clean_fn` from `irunroll::run_fn_with`, removed the stale `st.dbg.is_some()` early return in `cleanup::clean_fn`, removed `st.dbg.is_none() && notes.is_none()` from `inline::callee_tags`'s `movable` (with in-place `alloca_decls`/`dbg_notes` rewrite in `inline_call_impl`), documented `panicstub.rs:223`'s deliberate `srcloc` keying (`+200k` `image`, `-201k` `csv`, `+790k` `zstd`), and added `dbginv` to `test.sh`/`harness/gate.py`. Verified on x86-64 `popular-image`: `none` drops `446,753,955 -> 413,125,337` (`-33.63M`, `-7.53%`; `lt` `412,925,864`; with `PLIRON_PANICSTUB=0`: `412,923,479` vs `412,930,314`, `+0.0017%`). `tokio`/`zstd` multi-CGU `dbg=none` vs `lt` deltas (`+1.17M` / `+2.70M`) were `cargo` `-C metadata` SVH shuffling 16 CGUs (`encode_table`+`write_table` colocated in `cgu.06` vs split); at `cgu=1` with `PLIRON_PANICSTUB=0`, `zstd` has `0` changed non-`xd`/`asm` symbols.

◫ **Unified aarch64 Popular-10 collateral verification (`e1ce655e`) & `19322617` opt-in qualification (2026-12-26; [`history/2026-12-26-alpharange-qual-and-aarch64-board.md`](history/2026-12-26-alpharange-qual-and-aarch64-board.md))**: Re-measuring all 10 Popular crates on `aarch64-unknown-linux-musl` (`irdiff.py --iters 1 --sub`, 10/10 exact checksums) after `SWITCHADAPT`, `PLACE_OPT_JMP=2`, `DERIVED_LOOPPARAM`, `BOOL_NE_XOR`, `INLINE_TWOPASS_WARMLEAF`, `INLINE_TWOPASS_ZW_WARMOPS`, `LOADFWD3_GATE`, and `CGUCACHE_RLIB` drops **aarch64 Popular-10 geomean from `0.9806x` to `0.9788x`** (unweighted sum `2,276.20M / 2,309.75M = 0.9855x`, **`-33.55M` below LLVM**), with **zero regressions** (largest positive delta `tokio +0.02%`) and **6/10 crates strictly below 1.000x LLVM parity**: the sole `> 0.5%` mover is **`arrow` `1.0056x -> 0.9901x` (`-2.15M` / `-1.54%`)**, 100% attributed via ablation to `PLIRON_DERIVED_LOOPPARAM` + `PLIRON_BOOL_NE_XOR` (`3acf1c1d`). On x86-64, all three opt-in passes from `19322617` (`PLIRON_ALPHARANGE`, `PLIRON_DOM_STORE_DSE`, `PLIRON_SCALAR_UNROLL2`) remain default-off: a dominance/`s_egraph` ICE in `PLIRON_ALPHARANGE` on `lol_html::tag_name_state` was fixed with a regression test (`alpharange.rs`), but `alpharange` yields `+2,141` (`-16 B`) on `rust-html-rewriter` and `+0 B` on 16/17 other crates, while `domstore` (1 cold fire) and `scalarunroll2` (0 fires) measure `0.00%` across Heldout-7.

◪ **Cross-platform `memcpyopt` dst-marker refinement (`11969548`) & Popular-10 boards (2026-12-26, exact callgrind `2x - 1x`, 10/10 checksums exact on both platforms; [`history/2026-12-26-memcpyopt-dstmark-and-droplim.md`](history/2026-12-26-memcpyopt-dstmark-and-droplim.md))**: Byte-piece must-write coverage (`direct_tmp_write`, excluding phi-merged pointers and `sret` calls) + whole-slot `tmp` lifetime kills (`tmarks`) in `try_forward_sret` preserves the unconditional `syn` soundness fix (`11969548`) and loop-carried partial-write soundness while recovering **`zstd`** on both targets: **aarch64 `1.0397x -> 0.9390x` (`-29.36M`)** and **x86-64 `1.0357x -> 0.9859x` (`-16.45M`, `-4.66M` below LLVM)**. Combined with `ba6823e3` (`PLIRON_EXIT_OFFPARAM`, aarch64 `arrow -3.65M` to `1.0056x`), **aarch64 Popular-10 geomean reaches `0.9806x`** (unweighted sum `2,279.12M / 2,309.76M = 0.9867x`, **`-30.64M` below LLVM**), and **x86-64 Popular-10 geomean reaches `1.0304x`** (unweighted sum `2,617.78M / 2,525.51M = 1.0365x`, `+92.27M`, down from `1.0512x / +158.75M` at `5bd030fb`; 3/10 strictly below LLVM: `rayon 0.9806x`, `zstd 0.9859x`, `sha2 0.9953x`). Four-quadrant `PLIRON_INLINE_DROPLIM=256` vs `64` check: `256` wins 3/4 quadrants (`x86-64 tokio -4.81M`, `x86-64 image -0.61M`, `aarch64 tokio -2.82M`; only `aarch64 image +3.50M` still `0.9322x`).

◩ **Unified aarch64 Popular-10 verification (`dc318fd0`, 2026-12-26, exact callgrind `2x - 1x`, 10/10 checksums exact; [`history/2026-12-26-aarch64-board-verify.md`](history/2026-12-26-aarch64-board-verify.md))**: geomean **`0.9931x`** (unweighted 1-iter sum `2,311.97M / 2,309.75M` = `1.0010x`, `+2.22M`). Three major unrecorded collateral wins (`>0.5%`): **`rayon` `0.9811x -> 0.9092x`** (`-4.94M` / `-7.33%`: `PLIRON_PUNROLL_COUNTED_CARRY -4.57M`, Wave 3 `-0.25M`), **`tokio` `1.0286x -> 1.0016x`** (`-7.43M` / `-2.63%`: Wave 3 `-4.49M` led by `SLOT_SPLITBYTE -2.97M` & `SHRINKWRAP_PREHEAD -1.13M`, `DROPLIM=256 -2.80M`, `c3a1b5f6 -1.13M`), **`csv` `1.0361x -> 1.0276x`** (`-4.39M` / `-0.82%`: `CMPPARAM_RECONST+REDUCE_PUSH_ONEUSE -3.17M`, `SELORD_BSWAP+ICMPK_KEEP_SHARED -0.73M`, Wave 4 `-0.47M`). Two undetected regressions (`>0.5%`) flagged and attributed: (1) **`zstd` `0.9774x -> 1.0397x`** (`+18.16M` net = **`+29.36M` regression** from unconditional soundness commit `11969548` whose `'wcheck` backward walk wraps around `MatchGenerator::next_sequence`'s loop and drops `lifetime.start(dst)`, leaving `memcmp(p, q, 8)` live past `memcmpk2`, partially offset by Wave 4 `INLINE_COLDONCE_HOT` `-12.38M`; at `11969548~1`, `zstd` is **`0.9390x`**, putting the 10-crate geomean at **`0.9831x`** and sum `-27.14M`); (2) **`image` `0.9171x -> 0.9314x`** (`+3.47M` / `+1.56%`, `horizontal_sample +3.32M` from `PLIRON_INLINE_DROPLIM=256`, `221.92M / 0.9169x` at `=64`, cross-crate trade-off vs `tokio -2.80M`).

⊞ **Unified x86-64 Popular-10 board (`5bd030fb`, 2026-12-26, `big-vps`, exact callgrind `2x - 1x`, 10/10 checksums exact; [`history/2026-12-26-x64-board-refresh.md`](history/2026-12-26-x64-board-refresh.md))**: geomean **`1.0512x`** (unweighted sum `2,683.40M / 2,524.66M` = `1.0629x`, `+158.75M`; combined 18-workload x86-64 geomean with Heldout-8 `1.0035x` is **`1.0297x`**). Sub-parity: `rayon 0.9835x` (`-1.10M`), `sha2 0.9955x` (`-0.41M`); near-parity (`<1.04x`): `httparse 1.0114x`, `zstd 1.0277x` (`-37.15M` collateral since `tokio-wave2`), `ripgrep 1.0294x` (`-5.48M` from `LOADPRE`), `csv 1.0305x`, `blake3 1.0355x`; remaining `>1.05x` gaps ranked by excess Ir: `image` (`+61.45M`, `1.1771x`), `tokio` (`+36.01M`, `1.1436x` -> `+16.16M`, `1.0644x`▣), `arrow` (`+18.64M`, `1.0953x`, unattributed on x86-64).

▣ **`tokio` x86-64 Wave 3 (`2026-12-26`, `big-vps`, exact callgrind `2x - 1x`; [`history/2026-12-26-tokio-x64-wave3.md`](history/2026-12-26-tokio-x64-wave3.md))**: 9 general passes default-on (`PLIRON_UNINITCOPY_EARLY`, `PLIRON_SLOT_SPLITBYTE`, `PLIRON_EDGEARG_EQ`, `PLIRON_DSE_COV_MERGE`, `PLIRON_X64_CAS_FLAGS`, `PLIRON_X64_ATOMIC_SUB_IMM`, `PLIRON_X64_ATOMFREE`, `PLIRON_X64_ATOMIC_AMODE`, `PLIRON_SHRINKWRAP_PREHEAD`) drop `popular-tokio` from `286,401,168` (`1.1436x`) to **`267,021,169` (`1.0644x`, `-19.38M`, `-6.77%`)**, with collateral wins on `rayon` (`-0.30%`), `image` (`-0.07%`), `blake3`/`sha2`/`httparse`, and flat across the rest of popular-10 (max `+0.04%` on `csv`, 10/10 checksums exact; popular-10 x86-64 geomean `1.0512x` -> **`~1.043x`**).

⊠ **2026-12-26 `arrow` x86-64 greenfield attribution & fixes (Wave 1 [`history/2026-12-26-arrow-x64.md`](history/2026-12-26-arrow-x64.md), Wave 2 [`history/2026-12-26-arrow-x64-wave2.md`](history/2026-12-26-arrow-x64-wave2.md))**: Wave 1 (`PLIRON_ELABKEEP_EXACT` cross-target + `PLIRON_EXIT_OFFPARAM` + `PLIRON_X64_TWOADDR_DEFBLK`) cut `arrow` x86-64 by `-5.95M` (`214.31M -> 208.36M`, `1.0951x -> 1.0647x`), Popular-9 `-6.72M` (`ripgrep -5.69M`, `image -1.08M`), and Heldout-8 `-1.15M` (`0.9960x`). Wave 2 (`PLIRON_DERIVED_LOOPPARAM` + `PLIRON_X64_SELADD_IMM` + `PLIRON_BOOL_NE_XOR`) cut another **`-6.14M`** on `arrow` (`208.13M -> 201.99M`, **`1.0322x`** vs board LLVM; `quicksort -5.53M` tying LLVM 21-for-21, `small_sort_general`/`sort8_stable -357k`, `from_unary -262k`) plus `csv -202k` and Heldout-8 `-5.7k` (`-6.35M` total across paired 18/18 at `f8d3aaf5`, 0 regressions > `+0.003%`, 18/18 exact). Remaining `arrow` x86-64 gap is documented by genus (`from_unary` inliner + regalloc2 call-split boundary, `length_impl`/`min-max`/`cast`/`count_set_bits` structural vectorization boundaries, `searcher_kind_avx2` unrotated `jmp` handed to `helium-hd`).

Geomean instructions **1.165x** (1.199x at `81ff714a`), cycles **1.055x**
(1.082x), exact **1.142x** (1.177x). Only image's code moved (exact
1.394x -> 1.045x, macOS instructions 1.460x -> 1.106x, cycles 1.451x ->
1.182x); zstd's exact 1.146x -> 1.137x is `PLIRON_MEMCMPK_LATE`'s, which
landed after that table. image's cycles stay above its instruction ratio:
`resize` + `horizontal_sample` are 47% of our samples and 36% of LLVM's
(`harness/prof.py`), LLVM's tap loop being 8 wide over the weights with
`ld4`. That loop, fdeflate's `write_bits` inlining (the caller's growth
budget) and png's `chunks_exact` iteration are what is left in image.

†† 2026-12-26 (`docs/history/2026-12-26-ripgrep-sub-1x.md`): `ripgrep`
exact callgrind `1.0586x -> 0.9931x` (`594.16M -> 557.40M`, `-36.76M`),
macOS `run.py` instr `1.0244x -> 0.9625x`, cycles `1.0492x -> 0.9851x`,
with `PLIRON_VRP_ULE`, `PLIRON_AMODESHARE_ISHL`, `PLIRON_A64_POPCNT_VEC`,
`PLIRON_COLDSTORE_EARLY`, and `PLIRON_ALIGNFT=1` (all default on;
`image` `0.9504x -> 0.9454x`, `httparse` `1.1914x -> 1.1781x`, `tokio`
`1.0767x -> 1.0747x`, `appbench-ext` 5/5 lower insns and cycles
`1.036x -> 1.028x`).

§§ 2026-12-26 (`docs/history/2026-12-26-tokio-wave1.md`): `tokio` exact
callgrind `1.0747x -> 1.0334x` (`295.60M -> 284.24M`, `-11.36M`; zero-flag
on rebased main, all 10 popular crates flat or better: `ripgrep`
`0.9931x -> 0.9880x`, `csv` `-1.00M`, `zstd` `-0.10M`) with
`PLIRON_BAND_EQ_BIT`, `PLIRON_A64_STZERO_Q`, `PLIRON_A64_CAS_FLAGS`,
`PLIRON_DSE_PARTIAL`, and `PLIRON_UNINITCOPY` (all default on, `=0` off;
`gate.py` 200/200 passed).

¶¶ 2026-12-26 (`docs/history/2026-12-26-tokio-wave2.md`): `tokio` exact
callgrind `1.0334x -> 1.0286x` (`284.24M -> 282.91M`, `-1.33M`; `zstd`
`1.1222x -> 1.1212x`, `-0.28M`; `sha2` `-0.01M`, `image` `-0.01M`, 5 flat,
`ripgrep` `0.9825x -> 0.9826x`, `+0.03M`) with `PLIRON_A64_BIT_UBFX`,
`PLIRON_A64_BIT_TST`, `PLIRON_SHARE_UEXT`, and `PLIRON_LOADSINK_RET` (all
default on, `=0` off). `PLIRON_TAILCC_RET_UEXT` was reverted after
`gate.py` exposed that AArch64 `get_ext_mode` only honors `uext` on
`CallConv::AppleAarch64` (not `CallConv::Tail`/`SystemV`), while
`PLIRON_NARROWEXT` bit `2048` trusts it unconditionally. `PollFn`/`chan::Rx`
`sturb` round-trips remain open as overlap with `loadfwd`.

◈◈ 2026-12-26 (`docs/history/2026-12-26-tokio-x64.md`): `tokio` x86-64 exact
callgrind (`big-vps`, total summary) `1.1834x -> 1.1485x` (`296.87M -> 288.12M`,
`-8.75M` insns; `mfence` `309 -> 216` static, `-0.72M` dynamic; `.text`
`+4.2 KB`) with `PLIRON_X64_ATOMIC_ORDER`, `PLIRON_X64_BT_SYM`,
`PLIRON_MASK01_NICHE` (default on, `=0` off), and `PLIRON_INLINE_DROPLIM=256`
(`=64` restores prior cap). 10/10 popular crates flat or better (`-15.24M`
total, 40/40 checksums OK: `tokio -8.75M`, `image -4.23M`, `arrow -2.05M`,
`csv -0.13M`, `ripgrep -0.06M`, `zstd -0.02M`).

◈◈◈ 2026-12-26 (`docs/history/2026-12-26-tokio-x64-wave2.md`): `tokio` x86-64 exact
callgrind (`big-vps`, total summary) `1.1485x -> 1.1445x` (`288.12M -> 287.10M`,
`-1.02M`, `.text -1,044 B`) and `httparse` x86-64 `1.0181x -> 1.0152x`
(`127.26M -> 126.90M`, `-360.0k`) with `PLIRON_STOREMERGE`, `PLIRON_TLS_IE_BIN`,
and `PLIRON_X64_TLS_FS` (default on, `=0` off; `ElfGd` guarded). 10/10 popular
crates `-1.91M` total, `-23.6 KB` `.text`, 40/40 checksums exact (`arrow -262.2k`,
`ripgrep -235.3k`, `csv -36.9k`, `image +11.6k / +0.002%`).

◈◈◈◈ 2026-12-26 (`docs/history/2026-12-26-ripgrep-csv-x64.md`): `ripgrep` x86-64
exact callgrind (`big-vps`, total summary) `1.0415x -> 1.0385x`
(`630.08M -> 628.28M`, `-1.80M`, `.text -1,556 B`) and `csv` x86-64
`1.0482x -> 1.0357x` (`506.79M -> 500.75M`, `-6.04M`, `.text -48 B`) with
`PLIRON_X64_POPCNT_SSSE3` (`=0` off) and `PLIRON_REDUCE_PUSH_ONEUSE` (default
`iadd`; `=0` off, `=1` all ops, `=uextadd`). 10/10 popular crates clean,
checksums exact (`-7.84M` net).

★x64 2026-12-26 (`docs/history/2026-12-26-sha2-x64.md`): `sha2` x86-64 exact
callgrind (`big-vps`, `2x - 1x`) `1.1269x -> 0.9932x` (`102.73M -> 90.52M` vs
LLVM `91.14M`, `-12.22M`, **`-0.62M` below LLVM**; `sha256` at `1.0004x` and
`sha512::x86_avx2::compress` closed from `1.4206x` to below parity) with seven
general default-on transforms: `PLIRON_SIMD_VHALVES` (`x86_vconcat128` /
`x86_vextract128` incl. uniform-constant halves), `PLIRON_INLINE_LOOPENG_WARMLEAF`,
`PLIRON_EXTRACTLANE_LOAD`, `PLIRON_PUNROLL_ROT`, `PLIRON_X64_LOADSINK_USE`,
`PLIRON_SELKNOWN2`, and `PLIRON_VRP_COUPLED_IV` (all `=0` off; 9/9 x86-64
popular crates flat or better with `image -1.05M`, `zstd -0.85M`, `csv -0.60M`,
`ripgrep 1.0000x`, `rayon 1.0000x`, all checksums equal; `smoke`+`std` 8,581 fns
0 bad under `PLIRON_VERIFY=full`).

★ 2026-12-26 (`docs/history/2026-12-26-crypto-sha2-blake3.md`): `sha2` exact
callgrind `1.2601x -> 0.9849x` (`273.86M -> 214.04M` vs LLVM `217.33M`,
`-59.82M` insns, **`-3.29M` below LLVM**: `sha512::soft::unroll::compress`
`-3.44M` below LLVM and `sha256::aarch64_sha2::compress` `-0.44M` below LLVM),
and macOS Apple Silicon `run.py` `1.494x -> 1.0134x` (med `1.0099x`, `-32.1%`
insns; wall `0.970x`), with `PLIRON_SUBSUME_USES`, `PLIRON_BITMUX`,
`PLIRON_LOAD_INTERLEAVE`, `PLIRON_UNROLL_LATE_FOLD`, and `PLIRON_BURR_SCHED`
(all default on, `=0` off; 9/9 popular crates flat or better, checksums equal,
smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`). `blake3` re-measured at
`1.0114x` exact (`compress_in_place` at exact arithmetic parity `900` vs `899`
insns); 4-lane NEON DAG SLP cut insns `-48%` (`900 -> 470`) but regressed
Apple Silicon wall time `2.20x` (latency-bound 98-op serial chain) and was
reverted.

☆ 2026-12-26 (`docs/history/2026-12-26-zstd.md`): `zstd` (`ruzstd`) exact
callgrind `1.1219x -> 0.9774x` (`327.26M -> 285.10M` vs LLVM `291.70M`,
`-42.16M` insns, **`-6.60M` below LLVM**; macOS `run.py` `1.1211x -> 0.9645x`
instr, `1.0986x -> 0.9603x` cycles), `rayon` exact `1.0996x -> 1.0705x`
(`75.50M -> 73.51M`, `-1.99M`, `-29%` of gap), and `image` exact
`0.950x -> 0.9171x` (`221.95M` vs LLVM `242.02M`, **`-20.07M` below LLVM**;
macOS `0.9202x` instr, `0.9430x` cycles), with `PLIRON_INLINE_COLDONCE_LOOP`,
`PLIRON_SHIFT_NEG`, `PLIRON_A64_MASKBIC`, `PLIRON_UEXT32_ALU`,
`PLIRON_A64_DIV_NONZERO`, and `PLIRON_PREIDX` (all default on, `=0` off;
7/7 held-out benchmarks flat or better with `rust-html-rewriter` `-420k`,
10/10 popular crates flat or better, checksums equal, smoke+std 8,581 fns
0 bad under `PLIRON_VERIFY=full`).

★☆ 2026-12-26 (`docs/history/2026-12-26-rayon.md`): `rayon` exact callgrind
`1.0705x -> 0.9811x` (`147.01M -> 134.73M` per 2 iters vs LLVM `137.33M`,
`-12.28M`, **`-2.60M` below LLVM**; macOS `run.py` `1.0728x -> 0.9807x` instr,
`1.0581x -> 1.0087x` cycles; all 4 hot functions below LLVM: `sort::recurse`
`-136k`, `insertion_sort_shift_left` `-356k`, `FilterConsumer` `-1.18M`,
`SumConsumer<f64>` `-1.03M`), with `PLIRON_A64_TST_SHIFT`, `PLIRON_IVPTR_DEF`,
and `PLIRON_LOAD_OFFCANCEL` (all default on, `=0` off; 10/10 popular crates
flat or better with 10-crate macOS geomean `1.0053x` instr / `0.9557x` cycles,
checksums equal, smoke+std 8,581 fns 0 bad under `PLIRON_VERIFY=full`). All
10 aarch64 popular crates are now `<= 1.036x` exact (5 below `1.00x`).

\* 2026-12-25 (`docs/history/2026-12-25-image-nfold.md`): that tap loop
never runs 8 wide on this workload; ours was not counted (the
`Enumerate` `Option` niche). `PLIRON_NFOLD_EARLY_A64`,
`PLIRON_IVPTR_PARAM_A64`, `PLIRON_BCHECK_NESTONE` (default on): image
exact 1.0453x -> 1.0259x, macOS instructions 1.107x -> 1.033x, cycles
1.178x -> 1.071x; `resize` + `horizontal_sample` 140.29M against LLVM's
140.92M. Held-out html -0.157%, regex -0.035%, compression +0.042%
(accepted), the other popular crates flat. Left in image (+6.26M):
fdeflate `write_bits`/`write_data` +4.9M, png `filter_internal` +
`filter` +4.4M, crc32 pmull +1.0M; Paeth -5.2M ours.

\*\* 2026-12-25, later: `PLIRON_INLINE_SMALLSLOT=16` (default; small
`Result`/`Option` temporaries free in the inliner's lean walks): image
exact **0.9918x**, the first popular crate under LLVM (fdeflate
`write_bits` inlines, `ImageBuffer::new` goes into the samplers); macOS
instructions 1.000x. Held-out html -0.80%, json -0.87%, blind-sig
-0.42%, protobuf +0.27% (accepted); ripgrep Linux exact -1.9%, tokio
-0.3%, arrow -0.2% (macOS). A size purchase: ctime SIZ 1.063x -> 1.095x
(single run).

\*\*\* 2026-12-25, png's encoder `filter_internal`
(`docs/history/2026-12-25-png-filter-zip.md`): `PLIRON_REJOIN_MULTI`,
`PLIRON_TZCMP_A64`, `PLIRON_EDGESINK_NOBACK_A64`,
`PLIRON_TOPPAGE_LATE_A64` (default on) split its `chunks_exact(32)` zip
joins and make the chunk test a zero test: image exact 0.9918x ->
**0.9801x** (`filter_internal` 8.12M -> 5.67M, LLVM 4.69M), macOS 15
rounds instructions 0.986x, cycles 1.044x -> 1.034x; held-out within
0.002%. Left in `filter_internal`: the scalar remainders (LLVM's are
8 wide) and the `0..bpp` loop.

\*\*\*\* 2026-12-25, crc32fast's `calculate_pmull`
(`docs/history/2026-12-25-crc32-pmull.md`): `PLIRON_BITCAST_CHAIN`,
`PLIRON_A64_PMULL_LANE`, `PLIRON_UNROLL_SYMSEL_A64`,
`PLIRON_UNROLL_GUARD_A64`, `PLIRON_UNROLL_LOOPS_A64=32` (default on): the
fold step is `pmull; pmull2; eor; eor` with no lane traffic through general
registers, and the 16-stream loop unrolls. `calculate_pmull` 1,286k ->
299k exact (LLVM 298k); image exact 0.9801x -> **0.9760x**, macOS 15
rounds instructions 0.9873x -> 0.9818x, cycles 1.0327x -> 1.0268x;
held-out within 0.004%, the other popular crates unchanged; std static
+0.4% (core's integer `Display` digit loops unroll, weighted -0.04%).

† 2026-12-25 (`docs/history/2026-12-25-fdeflate-nbits.md`):
`PLIRON_LOADPRE_EXT=1` (default): load PRE answers the `uload8` of
fdeflate's `self.nbits` from the header parameter it gave the `load.i8`.
image exact 0.9760x -> **0.9735x** (`write_data` -0.75M), macOS 15 rounds
instructions 0.9787x, cycles 1.0226x -> 1.0201x (measured against a
1.0226x default in the same run); held-out blake3 -0.068%, the rest
within 0.03%.

‡ 2026-12-25 (`docs/history/2026-12-25-paeth-chain.md`):
`PLIRON_RECASSOC_A64` and the vendored `PLIRON_A64_UABDL` (default on):
png's Paeth unfilter reads the pixel it just wrote, and its carried chain
was 8 dependent vector ops (LLVM 7); the carried value now enters `pc`'s
add last (`uaddw`) and `|a - c|` is one `uabdl`, so 6. image exact 0.9735x
-> **0.9716x**, macOS 15 rounds instructions 0.9785x, cycles 1.0330x ->
**0.9764x**, wall 1.0352x -> 0.9922x (against the default in the same
run): the first image row under LLVM in cycles. Held-out exact, the
other popular crates and the std/clcg corpora unchanged.

§ 2026-12-25 (`docs/history/2026-12-25-fdeflate-narrowadd.md`): the
vendored `PLIRON_A64_NARROWADD` and `PLIRON_EDITPAIR_SORT` (default on,
aarch64): fdeflate's literal decode chains three table lookups through
`bits >> (n + entry as u8)`, and the narrow add no longer zero-extends its
operands first (`ldr; add; lsr; and; ldr`, as LLVM); spill and reload runs
are sorted by slot so adjacent slots pair. image exact 0.9716x ->
**0.9684x** (`read_compressed` 20.29M -> 19.54M, LLVM 19.24M), macOS
instructions 0.9768x -> 0.9736x; cycles 0.9975x -> 0.9916x and wall
0.9930x -> 0.9793x against the default in the same run, at load average
13-28 (the default read 0.990-0.998x there, 0.976x in the quiet ‡ run).
fdeflate repro cycles 977M -> 884M (LLVM 890M). zstd -0.17%, held-out
within 0.012% (blind-sig +0.06%, allocator noise), std corpus -72 and clcg
-707 static instructions.

¶ 2026-12-25 (`docs/history/2026-12-25-symrow-rotation.md`):
`PLIRON_LOOPROT_XPRED_A64`, `PLIRON_LOOPROT_SUCCSINK_A64`,
`PLIRON_JOINCMP_LATE_A64`, `PLIRON_COLDREMAT_A64` (default on): the
`take(n)` tap loop of `filter_symmetric_row` rotates around its two-test
header, and the panic's start index no longer keeps an `lsl` per tap in
the samplers. image exact 0.9684x -> **0.9420x** (`horizontal_sample`
-2.81M, `vertical_sample` -2.71M, `filter_symmetric_row` -0.70M), macOS
instructions 0.9751x -> 0.9486x, cycles 0.9850x -> **0.9736x**, wall
0.9839x -> 0.9701x (load average 22-25, the default in the same run).
Held-out compression -0.37%, pulldown -0.12%, blind-sig -0.09%, html
+0.10% (accepted); rayon -0.22%, httparse +0.37% after placement
(accepted), zstd +0.09%.

♯ 2026-12-25 (`docs/history/2026-12-25-arrow-flagdup.md`):
`PLIRON_A64_FLAGDUP` and `PLIRON_A64_NEGSHL` (vendored, aarch64, default
on): FLAGDUP's emit-time elision of a compare whose flags are still live
runs on aarch64 (it was x64-only), and `x + (-y << k)` lowers to `sub lsl`.
driftsort's `bidirectional_merge` loop 29 -> 23 instructions (LLVM's
count). arrow exact 1.3081x -> **1.3003x** (`small_sort_general` 10.56M ->
9.84M, LLVM 9.10M; `sort8_stable` -0.36M), csv -0.04%, rayon -0.12%;
held-out html -0.073%, regex -0.039%, blind-sig -0.17%, the rest better
or equal; image -2k. The sort rows were +7.4M at the 2026-12-23
attribution, about 1.0M now; arrow's gap is in `BooleanArray::from`,
`collect_bool`, memchr's NEON searcher and `apply_op` (history §1).

♭ 2026-12-25 (`docs/history/2026-12-25-tokio-undefmemset.md`):
`PLIRON_UNDEFMEMSET` (default on): rustc writes `[MaybeUninit::uninit();
N]` as a memset of `undef`, and we filled it (tokio's `WakeList::new()`,
512 bytes on every `add_permits_locked`). tokio exact 1.2179x ->
**1.1962x** (`memset` -5.50M); the other popular crates and held-out
programs within 5k. Then `PLIRON_PARTINLINE_SLOT` (default on): partinline
guards a slice's drop glue whose loop counter sits in its own alloca, so
tokio's empty `[Waker]` drops (225,602 calls) skip the call: **1.1847x**;
the other popular crates equal to the instruction, held-out regex -17.9k.
`PLIRON_INLINE_SLOTFLOW` (another lane, default on) then cost tokio +1.14M
(1.1889x), and `PLIRON_A64_TLSOUT` (default on: the TLSDESC result in a
free register, no `mov` out of x0) took 0.79M back: **1.1860x**. Then
`PLIRON_SHRINKWRAP_FRAME` (default `2`): shrink-wrapping moves the frame
record with the callee saves, and also places it in functions whose frame
is the record alone, so an early return is a bare `ret`
(`<RestoreOnPending as Drop>::drop` returns at once on 440k of 560k
calls): tokio **1.1741x** (-3.28M), zstd 1.1304x -> **1.1245x**; the
other six popular crates equal, held-out pulldown -0.115%, html -0.091%,
protobuf -0.092%, blind-sig -0.066%, none worse. `PLIRON_A64_ISB`
(default on): `spin_loop` is an inline `isb`, not a stub call: tokio
1.1737x, the rest byte-identical or equal. `PLIRON_A64_ATOMFREE`
(default on): the LL/SC atomic loops (no LSE on aarch64 Linux) take
allocated registers instead of the fixed callee-saved x24-x28, so a leaf
with one `fetch_sub` builds no frame: tokio **1.1113x** (-17.2M), the
other seven popular crates equal, held-out html -72.6k, the rest flat.
`PLIRON_REMAT_SADDR_IDX` (default on for aarch64): a frame address used
as an indexed base stays hoisted out of a loop that calls (zstd's
`compress_block` histogram rebuilt `sp + 0x4080` per byte): zstd
**1.1207x** (-1.12M), held-out compression -63.8k, blake3 +6.1k
(accepted), the rest flat. `PLIRON_INLINE_LEAN_A64=16` with
`PLIRON_INLINE_LEAN_WARM_A64` and `PLIRON_IDIOM_PASSTHRU_A64` (default on
for aarch64): wrapper callees (tokio's guard drops) inline, not at sites
that cannot return, and a `v[len..].fill(0)` that inlining exposes is a
`memset` as in LLVM: tokio **1.0989x** (-3.42M), csv -1.13M, arrow
**1.298x**, zstd **1.123x** (+0.54M: the memset is LLVM's count, accepted);
held-out protobuf -0.81%, html -0.33%, regex -0.25%, json -0.22%.
`PLIRON_PARTINLINE_SLOTGEP` (default on): `RestoreOnPending`'s drop glue
reads its budget tag through a `gep` of its own temp, and is a guard now
(451k calls, all returning at once): tokio 1.0896x (-2.57M), the rest
equal. `PLIRON_INLINE_LEAN_TP_A64=3` (default for aarch64): a lean wrapper
the two-pass rescore refused still inlines where its argument is a caller
slot of at most 16 bytes (`unwrap_or` dropping the coop default): tokio
**1.0809x** (-2.39M), the rest equal, held-out within noise. tokio was 1.242x at the 2026-12-22 attribution. **Converged at 1.081x**
(2026-12-25, coordinator's call: the rows left are each under ~1M with
mixed or even evidence): (1) `RestoreOnPending::drop` loads the payload
byte ahead of its branch (`PLIRON_LOADSINK=1`: tokio -0.79M, zstd +0.57M);
(2) its slow path saves x19/x20 because the cold `get_or_init_slow` call
shares the path (a regalloc split around a cold call, about 1M); (3)
`block_on`'s loop rebuilds `core` as `(core + 0x20) - 0x20` (a bump_hoist
pair, about 0.3M). Also: `ResetGuard`'s glue (`PLIRON_INLINE_CAPSAVE=1`
-3.84M for csv +0.40%), and the LL/SC atomics against LLVM's outline LSE
helpers (about even per operation). History
2026-12-25-tokio-undefmemset §18-19.

‖ 2026-12-25 (`docs/history/2026-12-25-arrow-attrib.md`): arrow
re-attributed at 1.2984x (+41.57M an iteration). Three genera are 78% of
it: (A) `collect_bool`'s 64-lane bit-pack, `packed |= (a[i] < k) as u64 <<
bit`, which LLVM loop-vectorizes as an OR reduction (`cmgt`, widen, `and`
with per-lane bit masks, `orr` tree: about 2.3 instructions an element
against our `punroll` x8 scalar 7.5), +12.0M (`is_lt` on `i64` +6.1M, on
`i32` +5.9M); (B) `aggregate_nullable_lanes<f64, Sum/Min/Max, 2>`, whose
two accumulators LLVM SLP-packs into one `v2f64` (`total_cmp` as vector
compares, the null mask from the bitmap, `bit`; `Min` 21 instructions a
step against our scalar 28, `Sum` scalar 15), +12.6M; (C) memchr's
Rabin-Karp loop, +7.5M. The rest is rows under 1.8M each (sort +1.8M,
`count_ones` +1.7M, filter +1.7M, `from_iter(Range)` +1.3M, the
`Int64 -> Float64` cast +1.05M). (C) is fixed:
`PLIRON_ELABKEEP_EXACT` (vendored elaborator, default on for an aarch64
build): `ELABKEEP`'s operand rule counted a value with more than three use
blocks as used in every loop, so the late egraph sank licm's hoisted
`self.hash_2pow` load and `end` pointer back into the loop; it now reads
the loops of the uses (outermost loops only: regex's one-trip varint loop
lost 6% with every loop). arrow exact 1.2984x -> **1.2667x**, the other
popular crates equal, held-out within 6k.

⋄ 2026-12-26 (`docs/history/2026-12-26-arrow-vec.md`): (A) and (B) closed.
(A) `PLIRON_VEC_BITPACK` + `PLIRON_VEC_XLCSSA` (default on): loopvec
vectorizes lane-index OR bit-packing reductions `acc |= (pred as T) << shift`
(any `i8..f64` lane into `i16/i32/i64` accumulator, LSB- or MSB-first,
aligned or wrapping unaligned start; skips `i64` when `!cmp64`), and
LCSSA-closes dedicated exits of exact-multiple constant-trip post-tested
loops so `XARGS` drops the scalar tail. arrow exact 1.2667x -> **1.1748x**
(-12.80M: `collect_bool<i64>` 8.27M -> 2.38M, `apply_op<i32>` 8.24M -> 1.34M,
-1.02M below LLVM); 10/10 popular crates flat or better. (B)
`PLIRON_SLP_ACC_SEL` (default on): `PLIRON_SLP_ACC` extends to select-based
loop-carried lane accumulators (`f64x2`/`f32x4`/`i64x2`/`i32x4`, `bitcast`
for `total_cmp`, narrowed bitmap tests, DAG column memo, cold exit-`brif`
trampolines, extra back-edge shadow slots; `!cmp64`-guarded on 64-bit
lanes). arrow exact 1.1748x -> **1.0952x** (-11.09M: `Min`/`Max` 14.88M ->
10.21M each, -0.97M below LLVM; `Sum` 9.27M -> 7.52M), macOS instructions
1.132x, cycles **0.942x** LLVM (wall 0.917x); 9/9 other popular crates 0
size-diff fns and 10/10 checksums equal; `smoke`+`std` 8,581 fns 0 bad under
`PLIRON_VERIFY=full`.

**Open, for a future lane** (remaining +13.26M in arrow is mostly
`Sum`'s unrolled 32-iter inner loop +3.5M, `memchr` Rabin-Karp +3.1M,
`take_native` +1.8M each, `count_ones` +1.7M, `cast i64->f64` +1.6M,
`filter_bits_compress` +1.4M; no single genus dominates).

❖ 2026-12-26 (`docs/history/2026-12-26-arrow-round2.md`): five general compiler
genera closed 64% of arrow's remaining exact gap (**1.0903x -> 1.0325x**,
151.84M -> 143.81M vs LLVM 139.27M; macOS **1.0583x** instr, **0.9051x** cycles,
**0.9724x** wall), all landed opt-in with must-fail-off tests then flipped
default-on: (1) `PLIRON_A64_ADDLSL1` — fold non-constant `x +/- (y + y)` (after
egraph canonicalizes `y << 1`) to `add`/`sub ..., lsl #1` (-1.05M in
`searcher_kind_neon`); (2) `PLIRON_A64_BITBIF` — emit `bit`/`bif` instead of
`bsl` for vector `bitselect` loop-accumulator updates and multi-use masks
(-1.65M across `Sum`/`Min`/`Max`); (3) `PLIRON_LATCH_EQ_INV` (`context.rs`) —
shift header pre-bump `icmp eq/ne(x, end)` against loop-invariant bounds
(dominating value, constant, or loop-invariant header param) when `x` dies at
`x +/- K`, unlocking post-index `ldr q, [x], #K` and dropping pointer `mov`s
(-3.35M: `Sum` 6.89M -> 5.67M, `Min`/`Max` 9.67M -> 8.60M each, **-2.57M below
LLVM**); (4) `PLIRON_SLP_WIDEN2` (`slp.rs`) — pack 32-byte widening store groups
(`16x i16`, `8x i32`, `4x i64`) from 128-bit narrow trees including
`popcnt.i8x16` + non-escaping stack-slot reachability (`UnalignedBitChunk::count_ones`
1.74M -> 74k, **-1.67M**, 23.6× faster; `image` -0.48M); (5)
`PLIRON_BAND_NEGBOOL` (`opts/pliron.isle`) — non-subsuming `x & -cond ->
select(cond, x, 0)` (-0.31M in `filter_bits_compress`). 9/9 popular crates flat
or better, checksums equal, `smoke`+`std` 8,581 fns 0 bad under
`PLIRON_VERIFY=full`. Remaining +4.53M is `searcher_kind_neon`'s `both_in`
back-edge (+1.39M, irreducible if rotated in IR), `Sum`'s unrolled 32-iter inner
loop (+1.64M), and `filter_bits_compress`'s 5-reg `mov` cycle (+0.77M).

✦ 2026-12-26 (`docs/history/2026-12-26-httparse.md`): five general compiler
genera closed 85.2% of httparse's exact gap (**1.1914x -> 1.0283x**, 119.62M ->
103.24M vs LLVM 100.40M; macOS **1.0163x** instr, **0.7680x** cycles,
**0.7818x** wall), all landed opt-in with must-fail-off tests then flipped
default-on: (1) `PLIRON_SELSET_NEG` — De Morgan dual in `selset` for negated
`select c, 0, rest` / `band` / `icmp ne` chains (-3.08M); (2)
`PLIRON_CLIF_CONSTLOAD_VEC` — fold 128-bit vector loads from constant globals
to `vconst` (-1.28M in `main`, sha2 -0.9%); (3) `PLIRON_ELABKEEP_VCONST`
(vendored egraph) — keep hoisted `vconst` out of call-free loops while stopping
at `call_loops` (-5.66M); (4) `PLIRON_BUMPHOIST_ADD` (vendored `bump_hoist`) —
fold constant-offset `iadd`/`isub` uses directly onto hoisted post-index bumps
(-1.92M); (5) `PLIRON_MERGETHREAD_BACKEDGE` — specialize constant-decided loop
back-edges through small storing merges without SSA repair and fold the
remaining exit merge's `brif` to `jump` (-4.44M). 10/10 popular crates flat or
better, checksums equal, `smoke`+`std` 8,581 fns 0 bad under
`PLIRON_VERIFY=full`. Remaining +2.84M is largely `TOKEN_MAP`/`HEADER_VALUE_MAP`
GOT loads deliberately capped by `PLIRON_ELABKEEP_SYMLIM=256`.

◈ 2026-12-26 (`docs/history/2026-12-26-httparse-x64.md`): `httparse` x86-64
exact callgrind (`big-vps`, self counts, setup excluded) **1.3643x -> 1.0181x**
(`170.54M -> 127.26M` vs LLVM `125.00M`, **-43.28M** / **-95.0%** of gap;
`avx2::match_header_value_vectored` now `-1.20M` below LLVM,
`avx2::match_uri_vectored` `-0.26M` below LLVM), via default-on
`PLIRON_I128_CONST_SHIFT` (-16.46M solo), `PLIRON_BUNROLL_REL` (-10.34M solo),
`PLIRON_I128_BAND_UEXT` (-6.52M combined), `PLIRON_X64_VPBROADCAST_CONST`
(-3.70M solo), `PLIRON_X64_VPANDN` (-2.12M solo), `PLIRON_X64_ZEXT_BITOPS`
(-0.68M solo), `PLIRON_X64_CONST_EDGE` (-3.16M combined), and
`PLIRON_REMATSINK` default off (-2.12M solo, -5.24M with `BUNROLL_REL`;
`=1` restores). 9/10 popular crates flat or better on x86-64 (`ripgrep`
`-0.41M`, `image` `-0.74M`, `tokio` `-0.16M`, `zstd` `0.00M`, `csv` `+0.04M`
= `+0.008%`), 60/60 checksums equal.

‡‡ 2026-12-26 (`docs/history/2026-12-26-csv-attrib.md`): csv attributed at
1.0982x (572.22M vs 521.05M, +51.18M; 75.8% in `<csv_core::reader::Reader>::read_record`).
Two default-on fixes closed 45.8% of the gap:
(1) `PLIRON_MEMOFF_HOIST` (`Target::amode_index_disp()`, `clifpeep::lcse_facts_target`):
on targets without `[base + idx + disp]` addressing (aarch64/wasm32),
`memoff_nest` keeps loop-invariant `base + k` hoisted out of `(base + k) + idx`
instead of destroying LICM's preheader hoist. csv 572.22M -> 561.35M (-10.87M),
ripgrep 594.16M -> 591.11M (-3.05M), rayon -0.09M, tokio -0.05M, arrow -0.01M;
x86-64 unchanged (byte-identical).
(2) `PLIRON_LOADFWD_EXTSRC` (`loadfwd.rs`): records unforwarded
`uloadN`/`sloadN` results under their memory width `mty` so later
`load.<mty>` / `uloadN` / `sloadN` reuse them (`ireduce` / `sextend` / exact
`Fwd::V`; wider loads never match). csv 561.35M -> **548.78M (1.0532x,
-23.45M total; `scan_and_copy` at 10-for-10 LLVM parity)**, zstd -0.29M,
image -0.14M, blake3 -0.01M; 10/10 popular crates equal checksums and flat or
better (prior to `c3093765`).
Round 2 (`08234677` baseline `548.51M`, `1.0527x`):
(3) `PLIRON_ELABKEEP_ADDR` (vendored aarch64 default, `=0` off): keeps
hoisted 64-bit `iadd`/`isub(base, iconst)` out of call-free loops across
`PLIRON_ELABPOP=1` (`v1+280`/`v1+354` in `read_record`). csv `548.51M ->
542.86M` (`-5.65M`), tokio `-0.54M`, zstd `-0.03M`, blake3 `-0.02M`.
(4) `PLIRON_INDUCT_AMODE_STEP` (`indvars.rs`, default on, `=0` off): skips
`evicts_base` override on `amode_scale` targets when a back-edge passes a
conditional IV (stops `emit_lin` from hoisting `ends + nend*8` onto both
back-edges). csv `542.86M ->` **539.84M (1.0361x, -8.67M round 2 / -32.38M
total; `read_record` 199.84M vs 193.15M)**; 10/10 popular crates flat or better.
`PLIRON_LOADFWD_LOADADD` stays opt-in (csv `-3.87M -> 535.97M`, `read_record`
`195.57M`, but ripgrep `+1.05M` and zstd `+0.53M`). Callgrind `memcpy` caller
counts show `Writer::field`'s real net gap is `+1.54M`, not `+4.31M`.

image at the same close: exact **0.9626x** (232.97M against 242.02M, the
same with `PLIRON_ELABKEEP_EXACT=0`). It was 0.942x at ¶ and 0.9511x after
`PLIRON_INLINE_SLOTFLOW`. **Bisected & fixed (2026-12-26,
[`docs/history/2026-12-26-image-drift.md`](history/2026-12-26-image-drift.md)):**
a 14-knob-off sweep attributed 100% of the drift beyond `SLOTFLOW` (`+2.21M`,
including `raw_vec/mod.rs:635` `+0.696M`) to `PLIRON_INLINE_LEAN_WARM_A64`
(`628ca727`), which blocked the lean waiver on `drop_glue::<ImageBuffer<...>>`
unwind edges in `horizontal_sample`, spilling 5 values inside the pixel loop.
Exempting `drop_glue`/`drop_in_place` from `lean_warm`
(`PLIRON_INLINE_LEAN_WARM_DROP`, default on, `=0` off) brings image to
**0.9504x** (`230.03M`, `-2.95M`), tokio `1.0824x -> 1.0766x` (`-1.61M`),
arrow `1.2667x -> 1.2621x` (`-0.64M`), and leaves `zstd` `compress_block`
flat (`109.50M -> 109.52M`; `csv` `+0.87M`).
Its cycles gap (the tap loop, see the paragraph under the table) is still
open.

The table at `81ff714a` (2026-12-23, the interleave flip):

| crate | instr | cycles | exact (callgrind) |
|---|---:|---:|---:|
| ripgrep | 1.033x | 1.016x | 1.093x |
| rayon (1 worker) | 1.104x | 1.050x | 1.103x |
| blake3 (`pure`) | 1.009x | 1.052x | 1.011x |
| ruzstd (zstd slot) | 1.140x | 1.093x | 1.146x |
| image (png) | 1.460x | 1.451x | 1.394x |
| arrow (polars slot) | 1.348x | 0.976x | 1.311x |
| csv | 1.092x | 0.984x | 1.097x |
| sha2 | 1.512x | 1.022x | 1.250x |
| httparse | 1.172x | 0.955x | 1.187x |
| tokio | 1.228x | 1.316x | 1.224x |

Geomean instructions 1.199x, cycles 1.082x.

The first baseline, `bench/popular/run.py` (2026-12-22, `de1b2aa0`,
macOS, per iteration, pliron/LLVM):

| crate | instr | cycles | exact (callgrind) |
|---|---:|---:|---:|
| ripgrep | 1.069x | 1.070x | 1.114x |
| rayon (1 worker) | 1.199x | 1.261x | 1.196x |
| blake3 (`pure`) | 1.010x | 1.034x | — |
| ruzstd (zstd slot) | 1.223x | 1.089x | 1.265x |
| image (png) | 2.551x | 2.515x | 2.433x |
| arrow (polars slot) | 1.395x | 1.001x | 1.350x |
| csv | 1.093x | 0.977x | 1.102x |
| sha2 | 5.826x | 2.450x | 1.745x |
| httparse | 1.603x | 1.259x | 1.621x |
| tokio | 1.245x | 1.302x | 1.242x |

Geomean instructions 1.533x, cycles 1.311x (without sha2 1.321x /
1.223x).
- The large ones are aarch64 intrinsics as stub calls: sha2's crypto
  ops, and `vqtbl1q_u8` in httparse and ripgrep's Teddy.
- image is byte loops LLVM vectorizes (png filters, pixel casts).
- The rest is loop shape (rayon's pdqsort, csv_core's DFA), a `#[cold]`
  callee inlined into its hot wrapper (ruzstd), and an undef array
  zeroed by `memset` (tokio).
Per-crate genus and fix candidates:
`docs/history/2026-12-22-popular-crates.md`.

After `PLIRON_A64_CRYPTO` and `PLIRON_A64_TBL` (both default on,
2026-12-22, `docs/history/2026-12-22-a64-crypto.md`): sha2 **1.511x**
instructions, **1.017x** cycles; httparse 1.480x / 1.155x; ripgrep
1.040x / 1.032x. sha2's rest is its SHA-512 round loop `for t in
(16..80).step_by(16)`, which LLVM unrolls (folding `rk(t)`'s bounds
checks); `PLIRON_UNROLL_PATHVAL=1` unrolls it too (1.20x instructions)
but spills (cycles 1.035..1.045x), so it is opt-in. Which aarch64
intrinsics still trap or call a stub: `docs/aarch64-intrinsics.md`.

image's png filters (default on since 2026-12-22,
`docs/history/2026-12-22-png-filter-vec.md`): `PLIRON_SELKNOWN_IMPL`,
`PLIRON_VEC_SHORTUNROLL` and `PLIRON_VEC_XARGS` vectorize the zipped
`chunks_exact(32)` Sub/Up arms: exact **2.428x -> 2.298x**
(`filter_internal` 100.2M -> 68.7M, LLVM 4.7M). Avg/Paeth and the
adaptive score widen through `u16`/`u64`, which loopvec does not take yet.

2026-12-23 (`docs/history/2026-12-23-image-httparse.md`; all default on):
that last sentence was wrong. png 0.18's Avg and Paeth are pure `u8`, and
`sum_buffer`'s widening sum was already a loopvec reduction; what refused
was a mask compare, a triangle at a forwarder join, `iabs` and a
`(p + 32) - p` trip. `PLIRON_VEC_MASKCMP`, `PLIRON_IFCONV_TRI`,
`PLIRON_VEC_IABS`, `PLIRON_VEC_TRIPLIN`: image exact **2.298x -> 1.961x**
(`png::filter::filter` +24.6M -> +0.9M against LLVM); macOS run.py
2.418x -> **1.965x** instructions, 2.433x -> **1.632x** cycles. What is
left: `horizontal_sample` (resize; LLVM inlines it, ~+105M net),
`cast_pixels_by_layout` (+61M, the mixed-width genus), fdeflate (+20M),
serial Paeth unfilter (+19M, LLVM SLPs over channels), `roundf` as a libm
call (+6M). `PLIRON_UNROLL_EXITS=8` + `PLIRON_UNROLL_SYM_NATIVE`
fully unroll httparse's `offsetnz` byte scan: exact **1.495x -> 1.409x**,
macOS 1.479x -> **1.394x** instructions, 1.142x -> **1.105x** cycles.
The other eight crates do not move. sha2's 1.51x instructions (1.02x
cycles) is real work in the software SHA-512 compress both sides run
(sha256 uses the crypto ops): per 128-byte block 3,100 instructions
against 2,417, of which +319 stack loads/stores (241+167 against 52+37),
+80 `ch` (`(e & f) ^ (!e & g)` comes out of the egraph as
`(e & f) ^ (e & g) ^ g`: no `bic`) and +187 adds where the crate's build
computes the message schedule in batches ahead of the rounds; a
standalone copy keeps the schedule interleaved and still spills 264
against 29 (register pressure in an 80-round straight line).

2026-12-23, later (`docs/history/2026-12-23-image-resize.md`; default on):
`horizontal_sample` was not an inlining gap. LLVM's win is vectorizing
the four channel accumulators (8 wide over the weights, the channels
SLP'd in its remainder loop). `PLIRON_SLP_ACC` packs loop-carried lane
accumulators into one vector header param, and `PLIRON_A64_FRINTA` makes
`f32::round` one `frinta`: image exact **1.842x -> 1.623x** at db19c6ff
(`horizontal_sample` 141.0M -> 105.0M, `filter_symmetric_row/column`
+12.1M -> +4.7M against LLVM, `roundf` gone). Held-out, the other nine
crates and the wasm bench module are unchanged. Left: LLVM's 8-wide
weight loop (+105M), `cast_pixels_by_layout` (+32M: Rgba -> Luma through
`f32` buffers, scalar where LLVM de-interleaves 16 pixels with `ld3`), fdeflate's `read_compressed` (+20M), the Paeth
unfilter (+19M). rayon's 1.20x is pdqsort loop shape, not a cold
callee. ruzstd's `#[cold] write_bits_64_cold`, inlined into its wrapper,
is one: `PLIRON_INLINE_COLDONCE=1` gives zstd **1.265x -> 1.113x**, but
costs protobuf +0.30% held-out, so it stays opt-in.

2026-12-23, evening (same note): `PLIRON_MEMCMPK_LATE` (default on) runs
`memcmpk` again after `loadfwd2`, where ruzstd's `mismatch_chunks::<8>`
length has become the constant 8 (a loop header parameter until
`ivrefold`): zstd exact **1.265x -> 1.160x**, the 18.2M of libc `memcmp`
gone; held-out, the other nine crates and the wasm bench module
unchanged. fdeflate does not share ruzstd's gap: its decompression is at
parity net (`read_compressed` +20M is LLVM's inlined `Decompressor::read`
-19M). `cast_pixels` is a stride-3 de-interleave (LLVM `ld3.4s`, 16
pixels an iteration), not a widening chain: our loop is unrolled and in
registers, scalar, with three cursor null tests per pixel.

2026-12-23, night (`docs/history/2026-12-23-arrow-tokio-sort.md`):
`PLIRON_CINC` (default on) fuses `x + (a cc b) as usize` into `cmp; cinc`
inside loops too. Its use test was transitive, so it never fired on a
counter that the back edge passes and the exit reads (core's
`partition_lomuto_branchless_cyclic`, under every `sort_unstable`). Exact:
rayon **1.196x -> 1.139x**, arrow **1.348x -> 1.321x**, csv 1.102x ->
1.096x, the rest and held-out unchanged. `PLIRON_NEGNOT` (`-(x + 1)` as
`~x`, rayon 1.113x, nothing else moves) and, on aarch64,
`PLIRON_EXITPOST` (exit reads through the incremented IV, rayon 1.118x,
both together 1.092x; httparse +0.66% is placement, +0.014% under three
place phases; held-out compression -0.32%) are default on since
2026-12-23. Opt-in and measured: `PLIRON_BUMPHOIST_CURSOR` (httparse
+1.3%). Genus of the two unattributed
crates: about half of arrow's gap is that sort (LLVM inlines the
partition; the pivot key is reloaded every trip), and the rest is bitmap
compare kernels (`collect_bool`, `BooleanArray::from`), null-aware
aggregates and memchr. tokio is inlining around poll: the `catch_unwind`
`do_call` closures, guard drop glue (`ResetGuard`, waker arrays) and the
runtime context TLS that LLVM inlines. The `cast_pixels` stride-3 work
is parked with a design note. The first blocker is loop shape: the
3-trip pixel loop is not unrolled before loopvec, and `i < n / 3` does
not discharge `3i + k < n`. The de-interleave comes second (loopvec's
lane gathers already take stride 3).

Second round, same note: core's partition now inlines and its pivot stays
in a register (`PLIRON_REPART_FNPTR`, `PLIRON_LICM_FROZEN_LOOP`, default
on). The repartitioner did not see `quicksort::partition`'s call through
a constant fn pointer, and licm ignored the inlined `&T` freeze whenever
its clobber scan flagged the loop's stores. arrow **1.321x -> 1.311x**
(its partition loop is LLVM's 19 instructions). rayon does not move: its
pdqsort is its own code. Held-out regex +0.05%. tokio's refusals, by
callee:

- `do_call` is `reject (eh)`: an EH callee at a catching invoke. That
  needs LLVM's clause merging, not a threshold.
- Guard drops are `reject (score)` against thresholds of 12 to 34: the
  `DROPLIM` cap and `TWOPASS_NOSAVE` both take the site's savings.
  `PLIRON_INLINE_CAPSAVE=1` (opt-in) gets tokio 1.242x -> 1.225x for csv
  +0.35% and regex +0.48% (real, not placement; stays opt-in).
- `Context` TLS is `reject (external)`.

2026-12-23, late (`docs/history/2026-12-23-paeth-ehcatch.md`): LLVM does
not break the serial Paeth chain. It SLP-vectorizes the channels of one
pixel and carries the left and upper-left pixels in vector registers (RGB:
two lanes vector, one scalar). `PLIRON_SLP_REC` (default on for aarch64)
packs all 3 to 8 lanes: image exact **1.6232x -> 1.5218x**, Paeth +19.4M ->
-5.2M against LLVM; held-out and the other crates unchanged. `PLIRON_INLINE_EHCATCH` (default on for aarch64) inlines `do_call` at its catching
invoke, the clone's invokes taking the catch action (clause merging is a
per-invoke flag here, one line): tokio **1.2418x -> 1.2236x**; tokio's
own 2310 tests pass under it. CAPSAVE's csv and regex costs are not
placement (equal at two place phases) and stay; the winning and losing
drop glue sites differ in what the site knows, not in shape.

2026-12-23, evening (`docs/history/2026-12-23-httparse-exitmerge.md`):
httparse exact **1.4187x -> 1.1865x**, under 1.2x. The fourth `clz` copy
of `offsetnz` refused to unroll because its found and exhausted exits
join before the iterator's carried byte is read; `PLIRON_UNROLL_EXITMERGE`
gives that merge a parameter (-16.8M). `PLIRON_TSTMASK` (aarch64) tests
each byte as `x & (0xff << 8k)` instead of `lsr; tst` (-3.2M), and
`PLIRON_VNOT` (aarch64) folds the NEON predicate's `vmvnq(vbicq(..))` into
one `orn`, five vector ops a block as LLVM's (-3.3M). No other popular
crate moves (exact); held-out html -0.046%, blind-sig -0.03%
(`TSTMASK`), the rest within 450 instructions. Left in httparse (+18.7M):
the `HEADER_VALUE_MAP`/`TOKEN_MAP` byte walks, `Bytes` cursor
bookkeeping, and the exit sequences out of the unrolled `clz`.

2026-12-23, night (`docs/history/2026-12-23-image-taploop.md`): image's
`horizontal_sample` tap loop is versioned under the opt-in
`PLIRON_NFOLD_EARLY` + `PLIRON_BCHECK_NARROW` (the `enumerate` loop made
counted, checks proven through `ireduce`/`uextend`): image exact 1.5218x
-> 1.5106x, not flipped (blind-sig +0.19%: a short outer loop versioned).
LLVM's loop is vectorized over taps (`ld4`), which is the real gap.
fdeflate's `read_compressed` row is an inlining offset (about 1M net).
tokio's guard drops: `ref_consts` cannot see the `None` a `take` stores
through a pointer, so "the site knows the variant" needs a field-level
walk.

2026-12-23, late (`docs/history/2026-12-23-interleave-vec.md`): interleaved
vectorization, phases 1 and 2, all opt-in. `PLIRON_SELKNOWN_VEC` (a
`zip(chunks(4), chunks_mut(3)).take(n)` loop reaches loopvec: exit selects
folded in lane loops, their dead webs dropped, `mintrip2`),
`PLIRON_VEC_NARROWLD` (`u8` loads widened into `f32` lanes) and
`PLIRON_VEC_ILV` (stride-2..4 load/store groups as wide loads plus
shuffles, not yet `ld3`/`ld4`). image exact **1.5218x -> 1.4225x**
(`cast_pixels_by_layout` 40.0M -> 20.1M, LLVM 7.6M); held-out blind-sig
-0.27%, pulldown -0.27%, regex -0.07%, compression +0.30% (register
placement in one brotli function after the web sweep). With
`PLIRON_UNROLL_NULLFOLD` and `PLIRON_LDFWD_PUN` (also opt-in) a luma
loop vectorizes in a repro (top-page null-test fold, punned store
forwarding, narrow `u8` stores, vector `frinta`): image exact
**1.4081x** (`cast_pixels_by_layout` 16.6M). Image's own luma loop stays
scalar (an `Option` null test, a loop-carried last-value param, and
loopvec's four conversions a function, taken by other layouts' arms).
`PLIRON_LOOPVEC_CONV=8` (opt-in) lifts the last: with the five knobs
**1.3944x** (`cast_pixels_from_subpixels` 3.9M -> 0.6M); alone it
changes nothing. Next: the last-value param, then `ld3`/`ld4`/`st3`
emission (the shuffle gather is 3 loads, 6 `tbl2`, about 12 `mov`s and 6
mask loads a group).

2026-12-23, flip (same note): the five interleave knobs are default on
and `PLIRON_LOOPVEC_CONV` defaults to 8. Held-out exact: blind-sig
-0.27%, pulldown -0.26%, regex -0.07%, rust-compression +0.31%
(accepted: one 38-element fill in `BrotliCreateHqZopfliBackwardReferences`
vectorizes and a callee-saved register goes to another value, so
`max_backward + gap` is reloaded per `ComputeDistanceShortcut`; an
unrelated `stack_addr` remat change gives the same reload). The popular
table re-measured at the flip (macOS `run.py` 5 rounds; exact is
callgrind, aarch64-linux-musl):

| crate | instr | cycles | exact |
|---|---:|---:|---:|
| ripgrep | 1.033x | 1.016x | 1.093x |
| rayon (1 worker) | 1.104x | 1.050x | 1.103x |
| blake3 (`pure`) | 1.009x | 1.052x | 1.011x |
| ruzstd (zstd slot) | 1.140x | 1.093x | 1.146x |
| image (png) | 1.460x | 1.451x | 1.394x (1.374x after `VEC_NNTHREAD`, 1.218x after `SLP_BYTES`, 1.108x after `SATCLAMP`/`ELABKEEP_FC`/`RANGECHK`, 1.094x after the png chunk knobs) |
| arrow (polars slot) | 1.348x | 0.976x | 1.311x |
| csv | 1.092x | 0.984x | 1.097x |
| sha2 | 1.512x | 1.022x | 1.250x |
| httparse | 1.172x | 0.955x | 1.187x |
| tokio | 1.228x | 1.316x | 1.224x |

Geomean instructions **1.199x** (was 1.533x on 2026-12-22), cycles
**1.082x** (was 1.311x).

2026-12-23, later that night (`docs/history/2026-12-23-interleave-vec.md`,
"Items 1-3"; default on): `PLIRON_VEC_NNTHREAD` (inside `unroll2`
`brthread` folds the zip join's dominated `i < n` re-test and `nfold2`
the `Option<&[f32; 3]>` null test; step `vecprep` forwards the closure's
coefficient slot, `slotpun.rs`) and `PLIRON_MEMCALL_PARAM`. image's luma
loop vectorizes: image exact **1.3944x -> 1.3741x**
(`cast_pixels_by_layout` 17.25M -> 11.63M, LLVM 7.58M). Held-out exact:
json -0.51%, regex -0.46%, pulldown -0.24%, blind-sig -0.05%, html
+0.04% (accepted), the rest within 0.015%.

2026-12-23, late (`docs/history/2026-12-23-image-resample.md`; default
on): `PLIRON_SLP_BYTES`. The resize residual was mostly `vertical_sample`
(+45M; LLVM SLP-vectorizes the four `u8` channels of one pixel word),
not `horizontal_sample` (+27M). slp now packs `fcvt_from_uint` of the
four bytes of one `i32` word: image exact **1.3741x -> 1.2177x**
(`resize` 105.3M -> 67.4M); held-out unchanged.

2026-12-23, late (same note; default on): `PLIRON_SATCLAMP` (the
`as u8` clamp that an `f < 256.0` edge already decides goes),
`PLIRON_ELABKEEP_FC` (vendored: a float constant costing two
instructions keeps its loop hoist) and `PLIRON_RANGECHK`
(`&v[s..s + K]`'s two checks are one `(s | K-1) >= len` for `s` a
multiple of `K`): image exact **1.2177x -> 1.1077x**
(`horizontal_sample` 105.0M -> 85.4M, `resize` 67.4M -> 62.7M); held-out
within noise. Left in image: the tap loops' cursor and row-index upkeep
(a strength reduction of a truncated induction variable), LLVM's 8-wide
`ld4` horizontal loop, `cast_pixels` `ld3` (at most about 4M),
fdeflate's `read_compressed` (+20M, parity net with LLVM's inlined
`Decompressor::read`).

2026-12-23, night (`docs/history/2026-12-23-png-chunk-vec.md`; default
on): png's `chunks_exact(32)` unfilter loops vectorize.
`PLIRON_SELKNOWN_PARAM` reads zip's `phi(0, 32)` chunk length as 32 where
the exit fact kills the `None` edge, `PLIRON_VEC_PHIROOT` proves the row
pointers disjoint through outer-loop header params (no alias check),
`PLIRON_VEC_ONETRIP` runs a one-group vector loop straight, and
`PLIRON_A64_UHADD` (vendored) is Avg's `uhadd`. Repro 724M -> 354M (LLVM
347M); image exact **1.1077x -> 1.0941x** (`filter_internal` 10.6M ->
7.5M, LLVM 4.7M); held-out flat.

2026-12-23/24, the end of the image arc
(`docs/history/2026-12-23-image-ldn.md`; all default on). `PLIRON_A64_LDN`
(three or four 16-byte loads of an interleave group are one `ld3`/`ld4`,
field stores one `st3`/`st4`: vendored CLIF ops with interpreter
semantics), `PLIRON_A64_NSTMERGE`, `PLIRON_SATCLAMP_VEC`,
`PLIRON_A64_FCVTAU`: image exact **1.0941x -> 1.0726x**
(`cast_pixels_by_layout` 11.42M -> 6.59M, LLVM 6.57M).
`PLIRON_NEON_ADDLP` (`uaddlp`/`uadalp` inline, not stub calls: simd-adler32)
-> 1.0679x; `PLIRON_VEC_LAST` (item 4: a loop value read only past the
loop is an ordered last-lane reduction) moves no image function, held-out
blind-sig -0.067%; `PLIRON_A64_UABD` (png's Paeth encoder, 15 instructions
per 16 bytes as LLVM's) -> 1.0648x; `PLIRON_A64_STMERGE` and
`PLIRON_SLP_ACC_INIT` (SLP_ACC's sums stored as one vector, its initial
vector a vector load times a splat) -> **1.0453x**. Held-out flat
throughout (blind-sig moves within its build noise). What is left of
image's +11.0M: `resize` + `horizontal_sample` +5.1M (LLVM's 8-wide `ld4`
tap loop), fdeflate's `write_bits`/`write_data` +4.9M (refused by the
caller's growth budget, not its score), png `filter_internal` + `filter`
+3.0M (the `chunks_exact` iteration: three length tests a trip),
`crc32fast`'s pmull +1.0M, fdeflate `read` +1.1M net, adler's
`reduce_add_blocks` +0.8M, the 1-D blur filters +1.2M; the Paeth unfilter
is -5.2M in our favour.

### Held-out runtime (not in the card)

SPD is measured on the kernels above, which the backend has been tuned
against for weeks. On real programs it was never tuned on, native code is
**1.006x slower** than LLVM (geomean of 8; 2026-11-29, 5 interleaved
rounds, `bench/heldout/run.py`, AC power, Low Power Mode on both sides —
**within noise of wall-clock parity** [0.999,1.012]; was 1.013x on 11-28,
1.054x on 11-13 and 1.076x on 11-11). Three programs are faster than
LLVM; exact counts are at or ahead of parity on five programs
(compression x1.001, regex x0.970, blind-sig x0.993, json x1.005 —
post-flip combined all-on measurements 2026-11-29, after the
vstpair/stepsink/invparam_profit+bbnn default-on flips; pulldown-cmark
moved x1.015 -> x1.019 on invparam_profit's musl exact counts, not
reproduced in native wall/instructions — see target/flip-report.md) — the
residual wall gap is front-end efficiency (branch density/IPC), not
instruction count:

| program (sightglass) | LLVM | pliron | pliron/LLVM |
|---|---|---|---|
| blake3-scalar | 4.10 ms | 4.30 ms | 1.048 |
| blind-sig | 1.86 ms | 1.89 ms | 1.016 |
| pulldown-cmark | 5.14 ms | 5.14 ms | 0.999 |
| regex | 3.75 ms | 3.71 ms | 0.988 |
| rust-compression | 3.19 ms | 3.36 ms | 1.055 (cycles 1.007 — see note) |
| rust-html-rewriter | 6.98 ms | 7.05 ms | 1.011 |
| rust-json | 4.27 ms | 4.05 ms | 0.948 |
| rust-protobuf | 7.53 ms | 6.94 ms | 0.922 |

`PLIRON_PLACEFIX` (default on, 48a09a65+9e81d291, 11-29) repaired
the vendored machine-block placement pass, which had been silently
inactive for exactly the hot multi-loop functions it matters for
(empty jump-only loop-chain heads emitted twice; the length-mismatch
fell back to raw lowering order). regex `next_state` taken redirects
-49% (now fewer than LLVM), regex wall ms x0.969 / cycles x0.961
interleaved-min-9, IPC 3.95->4.09 vs LLVM 4.08 — the regex IPC gap
is closed. See `history/2026-11-28-grind.md`.

**11-29 clean-window batch (wb-report.md): geomean x0.9974, bootstrap
95% CI [0.9907, 1.0021] — statistical parity, point estimate slightly
ahead.** 63 interleaved samples/side/program, repeated-min geomean
x1.0034. regex confirmed at parity: the earlier x0.969 table entry was
a placefix-on/off ratio misread, and the x1.059 row before it was a
stale pre-placefix binary. rust-compression's ms ratio (1.055) diverges
from its cycles ratio (1.007) — clock/power artifact suspected, the
compute gap is ~1%; its exact-count parity is x1.001. blake3 (1.048)
is the remaining real laggard: x1.010 instructions, small mixed
residual. chars_alpha kernel confirmed fixed: x0.98 cycles vs LLVM.

Since the 11-09 measurement `PLIRON_BJALIAS` (default on, afcc31b) removed ~600 dead
`b .+4` fallthrough branches per binary — eager aliasing of bare-jump
edge-block labels so MachBuffer's purgatory sees the real target;
held-out A/B `bja/pliron` geomean 0.985
(`history/2026-11-09-bjalias-dead-branches.md`). A `PLIRON_BFUSE`
`imms`-encoding miscompile (`band (ishl x,k), m` emitted `ubfx`
where `ubfiz` was meant — fuzz seed 6279) is fixed in 02baa35;
narrowext bit 32 (`ushr`-of-clean + narrow logical `lsr` fusion) is
default-on in c1fc7d8. `PLIRON_CCMP` aarch64 compare-chain fusion is
default-on (4144dde). `PLIRON_LOOPDEL` post-rotation dead-loop
deletion is default-on (64ca6c2 + d205f29): `st(f(iv))` countdown
loops fold to one closed-form store (`montgomery` 858→816 insns);
held-out A/B `loopdel/pliron` geomean 0.994 [0.977,1.015],
html-rewriter 0.978* — `history/2026-11-11-loopdel-countdown.md`.
`loopvec` now classes mask/data `band`/`bor`/`bxor` as lane-exact, so
`to_ascii_lowercase`'s `b | ((upper&1) << 5)` collect loops vectorize
(NEON `sub`/`cmhi`/`and`/`shl`/`orr.16b`); held-out A/B geomean
1.010 [0.993,1.042] toward faster —
`history/2026-11-11-loopvec-mixed-band.md`.
`PLIRON_INLINE_WARMCALLS=3` is default-on (b1b9413 + dc32cd2): a
warm-call-sparse call-carrier earns the loop bonus when its warm body
alone fits the base limit and its total growth passes the `fanin`
bound. That inlines brotli's `EvaluateNode` (18 calls, 17 of them cold
`panic_bounds_check` scaffolding, 3 callers — LLVM inlines it, we kept
it out-of-line at ~6% self-time) while regex-syntax's `bump`/`char`/
`peek` stay out. Held-out A/B `w3/pliron`: rust-compression 0.944
[0.935,0.958], geomean 0.998 [0.974,1.008]; binary sizes neutral
except the `regex` crate +0.8%.
`PLIRON_LOADFWD_SRCCOPY` is default-on (2d2b8a2): a load covered by
`store (load s)` re-reads `s` (LLVM's memcpy-forwarding) — brotli's
`sub_match!` buffers collapse to direct slice loads once `bunroll`
exposes the copy (`PLIRON_BUNROLL_BODY`, default 48, stays a knob).
Held-out A/B `sc/pliron`: geomean 1.001 neutral, rust-compression
0.984 — `history/2026-11-11-srccopy-memcap-narrowext-ret.md` (which
also covers the `PLIRON_CGU_MEMCAP` memory throttle and the
narrowext ret-arg ireduce sink).
`nocap` call operands now carry byte extents and `slotprom` syncs
only the covered fields (bc8e581; `PLIRON_SLOTPROM_EXT=0` reverts).
The two extra mechanisms it enabled — sret out-pointer boundedness
(`PLIRON_SRETNC`) and `MAX_FIELDS` partial eviction
(`PLIRON_SLOTPROM_EVICT`) — measured +3.1% `.text` on regex-syntax
for no runtime gain and are opt-in
(`history/2026-11-11-nocap-extents-sret-evict.md`).

Two more `narrowext` users are default-on: bit 512 skips the call-arg
`uxtb`/`uxth` when the source register is already narrow-clean
(353ec61; −172 extends on regex-syntax, −25 on lol_html — most
residual `uxtb`s were compare materialisation, not ABI work), and bit
1024 folds a narrow `icmp` of `iadd`/`isub`-by-constant against a
constant (f24bc1a): eq/ne rolls the constant (`(c∓j) mod W == k` is
`c == (k±j) mod W`, one `cmp` on `c`, the arithmetic goes dead) and
the unsigned relations compare the unmasked 32-bit `sub c, j`/`sub c,
W-j` when the wrapped and unwrapped orderings provably agree
(`j + k' ≤ W` / `k' ≤ j`); a dirty operand is still widened first, so
no cleanliness proof is needed. −886 `uxtb`/`uxth` and −1,510
instructions on rust-html-rewriter's benchmark binary (`__text`
−6,144 B); residual `uxtb→cmp` sites 1,462 → 632. The narrow-clean
oracle gained an `ishl` arm (`bool << k` — lowercase-style idioms —
is clean when the source's bits at/above `width-k` are known zero) and
the narrow-`icmp`-vs-imm path now consults it (c13494c; −297 more
extends on the same binary). Bit 1024 also folds the `br_table`
bounds check on a narrow `(c−s) mod W` index — `uextend (iadd c, -s)`
becomes `sub c, s; cmp c-s, N` when `s + N ≤ W` since wrap-around
indices land ≥N either way (84c22f2; 26 masked-bound sites folded on
the benchmark CGUs). Bit 8's `is_nonzero` rules 5/6 turn a single-use
narrow `ireduce`/`band (ireduce y), k` brif into `tst` on the
unmasked source (383eba0; −118 extends on lol_html, `cbz`/`cbnz` −158
↔ `tst`+cond-br +158, net ≈ −67 insns). Bit 2048 then extends the
cleanliness oracle itself (a70194d): blockparams whose every incoming
blockcall arg is clean — a per-function greatest-fixpoint sweep,
coinductively sound so loop-carried `phi(clean, band(y, k))` phis
qualify — and call results whose signature return declares `uext`
(−315 extends, −2,112 B `__text` on rust-html-rewriter's benchmark;
885 standalone `uxtb`/`uxth` remain vs LLVM's 0 — dirty-producer
extends LLVM's demanded-bits avoids, a structural gap). Counted with
LLVM's `and w, w, #0xff`/`#0xffff` (its spelling of the same
extension) the linux-musl build's gap is 854 against 521, most of ours
in front of compares, `madd`, `lsr` and `ucvtf`, where LLVM has its
`and`. `PLIRON_DEMANDED` (default on, with `PLIRON_LUCARRY`; `=0` off) takes the
part demanded bits can: html 637 -> 542 `uxtb`/`uxth`, rust-compression
1,805 -> 1,497; exact counts better on all eight programs (regex
-0.34%, pulldown-cmark -0.22%, html -0.12%, blind-sig -0.78% mostly
from `LUCARRY`), wasm kernel module -444 B —
`history/2026-11-17-demanded-bits.md`.

`rust-compression` got its own deep-dive
(`history/2026-11-08-amode-crc-brotli.md`,
`history/2026-11-09-copypair-scalar-merge.md`): `compress_inner` is at
parity after aarch64 scaled-amode fixes and Apple `crc` feature tiers;
the brotli hot function's 32-byte swap now emits `ldp q`/`stp q` under
the opt-in `PLIRON_COPYPAIR`+`PLIRON_AMODESHARE`, and its self-time is
near parity. The walk-loop `[sp]` fill traffic was pinned chains, not
pressure: `PLIRON_RA2_NOPINMERGE` (now default on) stops a try_call-ret
`FixedReg` from spreading through blockparam merges — 527→454 stack
accesses in `BrotliCreateHqZopfliBackwardReferences`
(`history/2026-11-09-hqzopfli-insn-bloat.md`). Treat the kernel geomean as "parity on code shapes we have
worked on", not as generated-code speed in general. `blind-sig`'s 2.148 was a licm
miscompile livelock (`history/2026-11-06-licm-frozen-clobber.md`), and
most of `blake3-scalar`'s 3.149 fell to the intervening optimisation
work — what remains is an honest ~10% spread.
[`history/2026-10-31-heldout.md`](history/2026-10-31-heldout.md).

## Known gaps by axis

Each entry names the mechanism and where to look. Numbers for these live
in the scoreboard and in the linked history files.

### Runtime speed

- **Register allocation (2026-11-17, `docs/regalloc.md`).** Executed
  regalloc overhead (spill stores, reloads, register moves, callee-save
  saves/restores; `harness/rastat.py dyn`) is 1.22x-1.99x LLVM's on the
  eight held-out programs and 15-51% of each program's instruction gap
  (moves the largest excess class in five). `PLIRON_RA2_POSTOPT=15` and
  `PLIRON_RA2_SRCVREG` are default on: seven programs fewer executed
  instructions (pulldown -202k, html -90k, protobuf -81k, blind-sig
  -74k), blake3 +2. `PLIRON_RA2_REGION` + `SPILLHOIST` default on
  2026-11-18; `PLIRON_X17` default on the same night (blind-sig -0.16%,
  pulldown -0.10%). Open: `X30` (blake3 wants it with X17; pulldown /
  blind-sig disagree on `=1` vs `=2`), `WIDE128` (pulldown flat after the
  use gate, but blind-sig `montgomery` +2.9%), narrower `REMATW`.
  Fuzzing: `harness/rafuzz.py`. Move kinds (2026-11-24): the excess is
  almost all *edge* moves — block-param/edge-split copies at block
  boundaries, 4x-300x LLVM's per program (66 vs 19.8k on blake3, 40k vs
  1.1M on compression). Structural, not a tuning delta: LLVM keeps
  edge-consistent colors where ra2 inserts one move per differently
  colored value crossing an edge. Measured and flat/worse:
  `PLIRON_RA2_COPYHINT=1|2` (+1.1-1.5% instr — hint-following evicts
  and cascades), `PLIRON_EQEDGE` (const-arg substitution, wash vs
  REMAT), `RA2_POSTOPT=15` (flat). The remaining lever is LLVM's
  `tryHintsRecoloring` — recoloring the *occupier* to satisfy a copy
  preference — a substantial ra2 feature.

- **Held-out programs: 1.08x** (was 1.57x on 2026-10-31). The livelock
  behind blind-sig's 2.1x is fixed
  (`history/2026-11-06-licm-frozen-clobber.md`); the remaining spread is
  0.99-1.14x across compressors and parsers — rust-protobuf is the first
  program faster than LLVM. pulldown's gap decomposes in
  `history/2026-11-09-mcp-sibling-pulldown.md`: the top mechanism is
  early-exit search-loop vectorisation (`iter().any`/`memchr` shapes →
  `cmeq`+reduce) plus per-copy end-test cost in peeled scans. Since
  2026-11-17 `loopvec` also takes `take_while(a || b)` and
  `zip(..).take_while(..)` (opt-in `PLIRON_JTVEC`, `PLIRON_SELKNOWN_COND`,
  `PLIRON_VEC_EXACT`, `PLIRON_VTRUEBR`): a 4 KiB `take_ws` scan 41,073 ->
  1,438 instructions (LLVM 28,752), a hit at byte 0 15 -> 85
  (`history/2026-11-17-search-vec.md`; open: a scalar prologue, countdown
  scans).
- **wasm local traffic.** CLIF SSA values become wasm locals; waffle's
  relooper passes block params through scratch locals at `if`/`else`
  boundaries, and we emit structured `if` diamonds where LLVM emits
  `block` + `br_if` and keeps values on the operand stack. TurboFan
  removes much of it, but not all (`hashmap`, `hmget`, `tokenize`,
  `chars_*`). Code: `src/wasm.rs` (`clif_emit`, `wpeep`).
  History: `history/2026-10-21-wasm-runtime.md`,
  `history/2026-10-20-wasm-open.md`.
- **`strwork` on wasm.** Native is at parity; wasm loses in
  `format_exact` and the bignum helpers: more surviving bounds checks
  than LLVM (`bignum.rs` `i < 40` checks) and more inlined `push_str` /
  `extend` / fmt wrappers that LLVM keeps as calls (inline policy in
  `pliron-ir-opt/src/inline.rs`).
- **`parse_only` on wasm.** ~1.45× LLVM (2026-11-14). Cold edges /
  `ERRCOLD` / `COLDBR` / `WBRIF` are neutral. Residual is **digit
  `from_str` shape**: hot TF 517 vs 229 insns (`madd` 50 vs 7); wasm
  `i32.mul` 45 vs 7. Cause: `ifconv` speculates several length/sign
  arms' digit unrolls into selects (all paths' muls run); `IFCONV=0`
  drops to 3 muls / loop form and is *slower* (~1.54×). LLVM keeps one
  unroll behind `br_table`. Landed toward that: SwitchOp on wasm,
  no `small_switch` on wasm, no `br_table`→select ifconv on wasm
  (module `br_table` 0→19) — parse's hot fn has 0 tables / 45 muls.
  `PLIRON_SWITCH_GCC=1` (opt-in)
  adds GCC-style clustering (xoranth.net/gcc-switch): bit-test packs,
  density jump tables with outlier peel, balanced decision tree of
  leftover ranges (`pliron-clif-lower/src/switch_gcc.rs`). Wasm A/B:
  parse_only ~1.46× → ~1.23× (win is bit tests elsewhere). Digit-shape
  bisect (CLIF dumps of `k_parse_only`): **not** `ifconv2`
  (stays at 2 imuls). Peel/punroll → ~10; late **`egraph2` remats
  the shared Horner `*10` into every `len==k` early-exit** →
  15→45 static muls. Skipping `egraph2` leaves 17 muls but is
  *slower* on V8 (~1.52× vs ~1.46×): specialized straight-line
  length arms beat the shared branched unroll. `SWITCH_GCC=1` is
  the measured win (~1.23×) via bit tests, not the digit shape.
  LLVM `k_parse_only`: **7 mul / 2 br_table / 335 ins** (br_tables
  are sign/mode dispatch, not length; digit path is a 7-mul
  shared unroll with `len==k` br_ifs). Ours: 45 mul / 0 br_table /
  ~826 ins. Clean ≤8 digit peel pinned in
  `pliron-clif-opt/tests/parse_digit_llvm_shape.rs`. Still open:
  emit LLVM's compact shared unroll (not the egraph2-rematted
  arms). `SWITCH_GCC` is the wasm default; see the card below.
  V8 profile loop (2026-11-15, `hotw`/`mcode`/`run.mjs --layouts=3`):
  both sides are `load8_u`-bound; tick ratio ≈ wall time. TF `madd`
  50 vs LLVM 7 / `ldrb` 26 vs 14 — rematted Horner, not mul latency.
  LLVM `k_parse_only`: flat `br_if`/`br_table` (0 `if`, 2 `br_table`,
  7 mul, 335 ins); ours: ~34 nested `if`/`else`, 0 `br_table`, 45 mul.
  Before the `divconst` order fix, `SWITCH_GCC`+`WBRIF` was parse
  ~1.21× and geomean 0.940 (the win was `if`→`br_if`, not fewer
  muls). Progressive
  peel (`EGRAPH2=0` / `PLIRON_EGRAPH_IMULCAP=1`) stays slower on parse
  under V8 even with WBRIF. `PLIRON_PEEL_DIGIT=1` (opt-in) peels a
  `* 10` loop 8 copies instead of 4 when the body exceeds the 12-inst
  cap; with GCC+WBRIF, parse_only went ~1.21× → ~1.23×, so it stays
  off. Flattening a nest of `if { br } else` (`PLIRON_WASM_BRI_NEST=1`,
  opt-in; one pass only folds the outermost if, and a `Nop` from a
  dead `get t; set t` used to hide the inner `br`) on the rematted
  arms: parse ~1.23×, geomean 0.963 vs WBRIF’s 0.944, and it drops
  chars_ascii’s −25%. The same flatten on the 17-mul progressive
  chain (`IMULCAP` + `BRI_NEST`): parse ~1.28×, geomean 0.951.
  LLVM’s short path is one `cmp remaining, #9; b.lo` into a single
  w32 `madd` chain (no `0x19999999` overflow check — len≤8 cannot
  overflow); the i64 `mul` loop is only len≥9.
  The remaining gap was not that chain. TurboFan’s hot loop spent
  ~20 instructions on `i % 5` because the egraph rewrote `urem.i64`
  to a 64-bit magic multiply before `divconst` could narrow a
  dividend proved `< 2^32` (the `0..1e8` counter) to `umulhi.i32`.
  `s_egraph` now runs `divconst` first on wasm. That alone is
  parse_only **1.09×** (294 vs 270 ms), wasm geomean 0.943.
  `SWITCH_GCC` (wasm default; `PLIRON_SWITCH_GCC=0` off, `=1`
  forces it on native too) plus `WBRIF` (default on, `=0` off):
  parse_only **0.986×** (265 vs 270 ms), geomean **0.932**, every
  kernel result matches LLVM. Module ~171 KB vs LLVM 98 KB.
  WBRIF alone was the best card (parse 1.057×, geomean 0.922,
  tokenize −18%) but does not get parse to 1×. GCC alone does
  not move parse. Native stays off `SWITCH_GCC`: the tree stores
  a searcher cursor on every byte of `split_whitespace`.
  Knob split after that fix (`--layouts=3`, same llvm.wasm):
  WBRIF alone is the best card — parse **1.057×**, geomean
  **0.922**, tokenize −18%, `chars_ascii` −25%. GCC alone does
  not move parse (~1.086×) and gives tokenize back (+1.8%,
  geomean 0.956). GCC+WBRIF is the only ≤1× parse config and
  costs tokenize (+3%, geomean 0.932). The parse win is one
  `byte < '+'+1` split so the digit path skips the sign
  `select`s; the len==1 bit-test is cold for this bench.
  `PLIRON_SWITCH_JT_MIN=1000000` (bit tests, no jump tables) is
  byte-identical to full GCC+WBRIF. Raising the wide-span bail
  so Cranelift keeps huge switches kept the parse win (−1.4%)
  and did not save tokenize (still ~+2%, geomean 0.936) — the
  ASCII whitespace switch is narrow, so it still clusters.
  `hotw` on `tokenize::run`: WBRIF's ticks are `load8`/`load`;
  GCC's are a per-character `i32.store` of the searcher cursor
  in front of the whitespace test (~60% of ticks). Dropping the
  bit-test (`PLIRON_SWITCH_NOBIT` plus `PLIRON_BITTAB=0`, which
  rebuilds the same `mask >> c` from the compare tree) removes
  the shift and leaves the store. Not landed.
  Both knobs are the wasm default (native `SWITCH_GCC` stays
  opt-in). The store is not the ASCII bit-test: it is the
  4-case `c >> 8` bucket switch in
  `CharPredicateSearcher<IsWhitespace>::next_match` (cases
  0/22/32/48). `PLIRON_SWITCH_GCC_MAX` (default 2, `=0` no cap)
  clusters only the 2-case `'+'`/`'-'` split. `--layouts=3`:
  parse_only **0.994×** (274 vs 276 ms), tokenize **−17%**
  (the no-cap tree was +3%), geomean **0.921**. The other
  kernels match clustering-off; `strwork` improves 10.0% → 8.6%.
  Profile: `harness/v8/{cpuprof,hotw,mcode}.sh`.
  **`sortw`:** the hot path is `ipnsort`'s descending-run scan
  (`v[i]` vs `v[i-1]` over the reversed 200k array). `ldrot`
  already knew that pair. Native now rotates it too
  (`PLIRON_LDROT_PAIRN`, default on since 2026-11-30, `=0` off):
  the earlier "~17% loss hiding the pair from `loopvec`" note
  does not reproduce — the scan is scalar with or without the
  rotation, and the carried pair takes sortw ~10% off wall on
  x86-64 Windows (standalone runner 6.86→5.83 ms; bench kernel
  ~7.05→~6.5 ms), LLVM-side parity. `PLIRON_LDROT_PAIR` (`=0`
  off) still rotates i64 pairs and ignores an isolated stack
  store; it is now the shared killswitch for both targets.
  Exact-I/op re-measure on Linux is open (was x1.149).
  Wasm `--layouts=3`: sortw **1.007×** (6.147 vs 6.091 ms; was
  1.29×, then 1.11× after i64 `ldrot`). Only i64 pairs: the
  dumped ipnsort body had no vector compare, and that is the
  pair the wall time moved. A wasm build that rotated every
  width also had `PLIRON_ASSUME_RANGE=1` and lost chars_ascii's
  −25%; those two were not split, so narrower pairs are left
  alone. With i64-only and assume-range off, chars_ascii stayed
  −25%, tokenize −17%, strwork flat, parse_only ≤1×.
  The scan is now a carried pointer (`local.get p; i64.load;
  p += 8`). Two wasm-only indvars changes, neither re-timed on
  native: `ivrefold` keeps a ratio-1 pointer whose base is not
  a constant (a constant base still folds into the load
  offset; native `amode_scale` still refolds every ratio), and
  a bare `load (base + iv)` becomes a stepped pointer even
  when `base` stays live, following the block param the latch
  passes into the load. The same pass steps
  `base + ((A - iv) << k)` by `-k` per iv step, so the reverse
  or swap loop stops recomputing `index << 3` on the other
  address. Native keeps that index form for scaled addressing;
  it was not timed. Same-run `--layouts=3` against the
  forward-pointer binary: sortw 0.7% [0.5..1.1] vs 6.4%
  [5.5..6.5]. chars_ascii −24.9%, chars_alpha −11%, strwork
  still ~1.10×. `chars_mixed` is **1.10×** with
  `PLIRON_HALFUNROLL=1` (opt-in, wasm only, not timed on
  native): the 54-entry probe chain unrolls; the byte scan
  does not. Folding the probe table into the memarg
  (`PLIRON_WASM_ADDROFF=1`, opt-in) made chars_mixed about 1
  point slower and left ascii at −25%, so it stays off.
  `PLIRON_ASSUME_RANGE` (`=1`, and ignored on native, which
  was not timed) turns `assume(i < n)` into a branch. It
  stays off; it was only timed in that confounded wasm binary.
- **`varint_postcard` native.** Fixed by `bunroll`'s LCSSA
  exit-cone repair (`95cab3a`, default-on `3f6a2ff`): the
  `0..varint_max` decode loops now fully unroll to the
  ldrb + const-shift `orr` + `tbz` shape LLVM emits (the `done`
  exit's `i == max` check used to fail the free-var cone check).
  Same-state A/B −16%.
  History: `history/2026-11-05-bunroll-lcssa-varint.md`.
- **`eqbug` native.** 1.175x -> 1.114x (`bench/run.sh`, 2026-12-21; wasm
  1.183x -> 1.035x in node) with `PLIRON_SELEQ_EXT` and
  `PLIRON_SELCHAIN_EARLY`. The 1.07 -> 1.19 jump of
  2026-11-04..07 was the mid-pipeline egraph's default flip (`31d01f58`), not
  a size knob: it reassociates `acc + (a + 4)` and shares `acc + a` between the
  two arms jumpthread built, so the late `SELCHAIN` fold no longer matched and
  the accumulator paid `add #4; csel` every trip. The two knobs restore the
  pre-flip code exactly (6.315G instructions in the standalone, as with
  `PLIRON_EGRAPH=0`). What is left is the old cause: five `uxtb`/`uxth` from
  the narrow `black_box` results (42 ALU ops a trip against LLVM's 38 plus
  11 loads and stores); LLVM gets them free from its `strb`/`ldrb` barrier.
  History: `history/2026-12-21-eqbug-selchain.md`,
  `history/2026-10-27-slow-kernels.md`.
- **Register pressure from loop-invariant hoists.** `PLIRON_ELABLOOPS=1`
  (vendored Cranelift egraph elaboration) hoists correctly and helps
  `parse_only`, but costs `strwork` spills. It stays opt-in until the
  hoist is pressure-aware.
- **`nonnull` lost through stack slots.** Iterator pointers spilled and
  reloaded across calls lose `!nonnull`, which blocks `Option`-niche
  `eqz` folds after the reload (`tokenize`'s `Split`). Needs nonnull
  facts carried through our own slot demotion.
- **Layout noise.** Identical code at a different address swings tight
  kernels (`sieve`, `nbody`) by up to ±10% native and ±25% under V8.
  Check deltas with `bench/layout.sh` and `run.mjs --layouts=N` before
  acting on them.
- **x86-64** was re-measured 2026-11 on Windows (i7, msvc): native
  geomean ~1.09 (`tokenize` ~1.77, `fib` 1.35, `iterw` 1.37 worst),
  wasm ~1.01, STK **1.218** after the Tail-conv Windows ABI fixes
  (`PLIRON_X64_TAILXMM` xmm callee-saves + `PLIRON_X64_TAILARGS`
  fastcall-lane args; was 1.556 after honest `__chkstk`/probe
  accounting). Session log: `history/x64-notes.md` "Windows x64
  session".
  **2026-11-29 full-suite re-run on the same box** (backend
  `3a6ddb89`): card **93** (no COR leg) — SPD 104 (native geomean
  **0.991** over 19 kernels, wasm **0.891** over 16), CMP 110 (0.874),
  MEM 65 (1.626), SIZ 62 (1.693; wasm module 1.60 = 152 vs 95 KiB),
  STK **1.106** (1.218 →). Native worst: `tokenize` 1.12, `hashmap`
  1.15, `chars_ascii` 1.21; best `contains_rng` 0.66. Wasm `iterw`
  0.51 / `matmul` 0.49 / `parse_only` 0.76 (V8 inlining-shape wins).
  The run first needed the x64 emit `flag_kind` fix: TAILDUP's
  pre-pass scans the still-vreg stream and `to_real_reg()` unwrapped
  on every cmp/test — a panic aarch64 never saw (`flag_kind` defaults
  to `Other` there). Notes: `history/x64-notes.md` "2026-11-29".
  **2026-12-08/09 UTC x86-64 Linux (`big-vps`, `c6d07c11`)**: card **91**
  — SPD **106** (native geomean **0.965** over 19 kernels, wasm **0.880**
  over 16), CMP **84** (1.255), MEM **65** (1.625), SIZ **63** (1.672;
  wasm module 1.58 = 150 vs 95 KiB), STK **94** (1.079), COR **100**
  (20/20 tier-1 crates, 0 pliron-only). Native outliers: `chars_ascii`
  1.998, `nbody` 1.108, `sieve` 1.097; wins: `iterw` 0.421, `eqbug`
  0.803, `chars_alpha` 0.806, `contains_rng` 0.820. Notes:
  `history/2026-12-08-scorecard-and-fuzz-fixes.md`.
  2026-12 follow-ups on the same box: `tokenize` ~**0.91** (faster
  than LLVM — `ASSUMENN` seeds the cursor's nonnull through
  `assume(!ptr.is_null())`'s `xor`-peeled form, killing the
  `Option<&u8>` niche `testq/je` per byte; plus `bt` lowering for the
  whitespace table probe through `ireduce`/`band-63` index masks);
  `tokenize` re-measured ~1.4x before `EDGESEL` (the earlier ~0.91
  build predates later churn — measured on this box's exact kernel:
  `split_whitespace().count()` ×10 over a 400 KB string), then
  ~**0.93** (faster than LLVM — `EDGESEL` folds
  `select c`/`brif c` under the edge condition that pins it: chars'
  `next().unwrap_or(0)` clamps emitted a dup `cmp` + 2 `cmov` per
  ASCII byte, ~3.8 → ~2.5 ms vs LLVM ~2.7);
  `fib` ~**1.05** with the exact LLVM loop shape (`ARGDIRECT`: a
  call-arg copy died once `arg_detach` stopped firing on transitive
  `Multiple`); `iterw` ~**1.0** (`CHAINJOIN` places a diamond's arm
  before its join — `filter`'s keep-block was out-of-line at 2 taken
  branches/kept element, ~1.40x); `contains_rng` ~**0.65** (faster
  than LLVM — `VRANGE` fuses the `(lo..=hi).contains` keep mask into
  `~((x<lo)|(x>hi))` with one shared sign flip and invariant bound
  flips, ~6 insts/lane group vs ~12 with per-bound remats; ~3.0 →
  ~1.6 ms vs LLVM ~2.5); `parse_only` ~283 → ~270 ms vs LLVM ~280
  (`IMULEA`: `x·d`/`x·d·2^k` → `lea` + consumer-amode `ishl` fold —
  `acc·10+d` is two `leal`s — plus opt-in `SUAMODE`: `to_amode_add`
  only folds `iadd x,K` into the displacement when the sum has ≤1
  direct use, so `digit = char-0x30` materializes once for its
  range-check + accumulator uses and `char`'s live range dies —
  LLVM's exact digit-loop shape; now default-on). Later re-survey
  on the same box (standalone min-of-N mains): `strwork` ~1.04,
  `chars_mixed` ~1.05, `hashmap` ~1.05–1.1, `hmget` ~1.09,
  `nbody` ~1.0, `sieve` ~1.03, `matmul` ~0.97, `sortw` ~0.87,
  `chars_ascii` ~0.66 — all at parity or faster. `fib` resolved:
  same-process A/B (both backends' fib linked into one binary)
  proved the ~1.4x was block *layout*, not instructions — our
  placement inlined the leaf arm and forced a taken `jae` per
  non-leaf call, a front-end redirect bubble; LLVM puts the loop
  arm on the fall-through path. `LOOPFT` (default-on,
  `PLIRON_LOOPFT=0` off) prefers a successor that can reach a
  back-edge latch on placement ties — reverse BFS from latch blocks
  in both `BCHAIN`'s chain pick and `PLACE`'s edge-weight key —
  and fib now measures ~1.0x standalone (5.9 ms both). `stubhoist`
  (default-on, `PLIRON_STUBHOIST=0` off) then closed the residual
  bench gap: single-pred stubs that compute their `jump` args in-block
  (`uext n; jump ret(v)`) fold into the pred's edge, so fib's leaf
  arm `jb`s straight into the shared return — fib(28) ~0.49 ms vs
  LLVM ~0.55 ms. `tailrec`
  relaxed (e076991): the accumulate may now sit anywhere between
  the self-call and the return with only speculatable insts
  between, so `sum(n-1)+(n&7)` rotates — 50 M-deep recursion runs
  in O(1) stack and `loopvec` vectorizes it. The vector loop now
  carries affine lane values (`coeff*iv + off`, |coeff| = 1) as
  vector-header params stepped once per group (`PLIRON_VECIV`,
  default-on) — LLVM's vector-IV form; `sum(50M)` measures
  ~5.4 ms vs LLVM ~6.8 ms (was ~11.7 ms with per-group
  splat+iota+psubq).
  2026-11-30 Linux/Rosetta exact-callgrind follow-up: extending
  `SUAMODE` to an outermost address sum that already materializes for
  a non-address use removes the arrayvec stepped-cursor copy; arrayvec
  improved x1.214 → **x1.206** exact I/op (x1.286 before the earlier
  x64 `bump_hoist` gating). The same x64 change is a broad exact-count
  win: tokenize x1.134 → **x1.047**, sieve x0.980 → **x0.873**,
  strwork x1.040 → **x1.024**; sortw/chars_ascii are unchanged and
  hashmap pays a small x1.041 → x1.043 regression. Residual arrayvec
  item (c) is closed; item (b) (len scaled to bytes for the unrolled
  compare cascade) and item (d) (LLVM exploits the ≤8 trip bound to
  delete the residual loop) remain.
  Follow-up the same day: `ovkill2` folds the constant branches it
  creates, and multi-latch `looprot` admits a constant-step cursor
  recurrence while still refusing arbitrary header liveouts. The UTF-8
  scan loop in `chars_ascii` rotates: exact x64 I/op **x1.250 →
  x1.125** (LLVM 24.002M, pliron 27.002M). Exact-count controls are
  unchanged (hashmap x1.041, sortw x1.149, tokenize x1.047, sieve
  x0.873, strwork x1.024, chars_alpha x0.952, fib x0.993). The
  remaining chars_ascii gap is the shared increment: x64 emits
  `lea`+`mov` where LLVM uses destructive `inc`, because the UTF-8
  slow path also reads the stepped cursor.
  Later the same day: **sortw is at parity on x64** — exact x0.997
  I/op (96.16M vs LLVM 96.45M). The x1.149 control above is stale:
  one-knob bisects prove `ldrot` adjacent-pair rotation (default-on
  native) is what fixed it (`PLIRON_LDROT_PAIRN=0 PLIRON_LDROT_PAIR=0`
  reproduces x1.149 exactly; `PLIRON_BUNROLL=0` and
  `PLIRON_TAILDUP_LATCH=0` change nothing) — insertion-sort shift
  loops are adjacent load/store pair copies. The queued bump-fold
  follow-up measured a documented no-op: the fold is architecturally
  downstream of the hoist (no header bump copy exists without it, even
  in the unrotated shape), so the per-phase knobs
  (`PLIRON_BUMPHOIST_HOIST/_FOLD/_REMAT`) landed behavior-preserving
  with x64 all-off (`target/x64misc-report.md`). Remaining exact-count
  x64 laggards: arrayvec x1.206 (items (b) and (d) above), tokenize
  x1.047, chars_ascii x1.125.
  2026-11-30 arrayvec follow-up:
  exact power-of-two-step trips delete the dead residual scan, cmpcancel's
  descale experiment compares the `i32` len directly instead of its
  zero-extended byte count, and looprot's edge-local experiment rotates
  the multi-latch object scan whose header len load dies in the successor
  blocks. Exact x64 I/op moves arrayvec x1.206 → **x1.117** (LLVM
  24.130M, pliron 26.961M); the rotation-selectivity control is x1.169.
  Collateral is unchanged on fib/hashmap/tokenize/sieve/chars_alpha and
  sortw improves x1.149 → **x0.997** from the tripmax/descale side.
  2026-12-01: magic-expanded unsigned remainders recover their small
  ceiling, rotated mid-chain counting tests are visible to peel, and an
  exact ≤8-trip counted loop peels its whole bound. arrayvec exact x64
  I/op moves x1.117 → **x0.929** (LLVM 24,127,501; pliron 26,961,343 →
  22,409,370). The whole delta is push_iter (17,289,706 → 12,737,783);
  sum_all/find_all exact counts are unchanged. The same-build
  exactfull-off control is 23,143,791 (x0.959), so the full peel adds
  the last 734,421 I/op of the win. Kernel collateral is small exact-count
  noise (mostly ±0.2%; deterministic x64 strwork callgrind +0.001%).
- **CubeCL kernels** (2026-12-27 quiet-box re-measurement, [`history/2026-12-27-eh-gate-and-a64-leaf-nofp.md`](history/2026-12-27-eh-gate-and-a64-leaf-nofp.md)):
  AArch64 card **114 overall** (**SPD 103** at **`0.955x`**, **CMP 150** at
  **`0.226x`** = 4.42× faster across 348 kernels with `0/348` slower, **COR 100**
  with `cubecl-cpu` 1,068/1,068 in `19 s` vs LLVM `35 s`, **MEM 100** at
  **`0.996x`**); object size dropped `1.68x → 1.326x → 1.058x`
  (`lower_to_jit_object`) **`→ 1.044x`** (`PLIRON_A64_LEAF_NOFP` + `a0e06508`,
  `165/348` kernels `<=` LLVM); x86-64 cross-compile tail closed (Haswell
  `-15.3%`, SSE2 `-42.9%` / `0` `fmaf` libcalls).
  [`cubecl-burn.md`](cubecl-burn.md#the-card).

### Compile time

- **Per-instruction pass cost on giant functions.** Functions over ~5k
  instructions carry most of the CLIF pipeline time, and they are hot, so
  a size cap costs runtime. The top steps (jumpthread, ifconv2, slp,
  loadfwd, the mergechain/webmerge family, dse) are already linear; the
  remaining cost is per-access weight (`RefCell` arena access, analysis
  rebuilds across mutation boundaries). LLVM also starts from MIR that
  rustc already cleaned; we redo some of that work at CLIF.
- **IR-opt**: about a quarter of samples (inliner cloning, sroa,
  nocapture). Live `xcgu` copies rerun the pliron-IR passes in every CGU
  that holds them; the CLIF side shares results through the in-process
  pipeline cache (`PLIRON_MEMCACHE`, default on), the pliron-IR side does
  not. Skipping copy optimization was measured worse: the result must be
  shared, not skipped.
- **Serial parts.** The front half (MIR → pliron `define`s) runs on the
  main thread. A CGU's stage B waits until the CGUs that own its bodiless
  declarations have published facts, so the biggest CGU's IR-opt gates
  the wall on regex-syntax; reordering CGUs changes output, so this is
  not reachable byte-identically (`src/cgupool.rs`, `docs/determinism.md`).
- **wasm** adds CLIF → waffle translation, the waffle inliner and `wpeep`
  on top of the same pipeline. The small `kernels-wasm` input is
  dominated by fixed rustc latency.
- **Incremental round trips** (edit a leaf binary over a 281-crate
  egui/wgpu/winit tree, dev profile): at parity on both targets —
  thin leaf ~0.51 s native and ~0.65 s wasm, large leaf ~0.88 s, cold
  tree ~23 s, all ≈ stock. rustc-side the thin rebuild is ~36% faster
  than stock (incremental CGU reuse skips LLVM's re-emission); the
  end-to-end floor is the system link (~0.2 s, Apple ld beats ld64.lld
  2:1 here) plus cargo bookkeeping (~0.2 s). `tools/pliron-wasm-ld`
  went 1.01 → 0.40 s on the same link (FxHash, O(n²) dedup loops,
  fused type-scan) which moved the wasm round trip from 2.1× slower
  to parity.
- `tools/pliron-inc-ld` (drop-in `-Clinker`, splices only changed
  leaf objects into the previous image) now lifts the link floor on
  native: thin leaf 0.409 s stock → **0.238 s** (0.58×), large leaf
  0.670 s → 0.627 s, both ASLR-safe via rebase-blob extension and a
  writable `__DATA` pad. `history/2026-11-06-inc-ld.md`.
- **Regression since the 2026-11-16 card (measured 2026-12-07, not
  bisected).** `ctime` geomean 0.930 -> 0.99, CPU time 1.50x -> 1.77x
  LLVM; the 11-16 backend rebuilt and timed interleaved in the same hour
  still gives 0.926. syn +11% wall and +39% CPU, regex-syntax +12% and
  +32%, `kernels-wasm` +38% wall for +11% CPU (a serial phase),
  regex-wasm +3%; the native kernels crate is 23% faster. About 1,750
  commits lie between, among them `PLIRON_IVSR=2`'s scratch compiles and
  the regalloc post-passes. `history/2026-12-07-quiet-parity.md`.
- History: `history/2026-10-20-compile-time-worklist.md`,
  `history/2026-10-27-ctime.md`,
  `history/2026-11-06-round-trip-parity.md`,
  `history/2026-11-06-inc-ld.md`.

### Compile memory

- The default-on memory set (`PLIRON_LOWERFREE`, `PLIRON_JEARENA`,
  `PLIRON_CGU_ACAP=8`, `PLIRON_CGU_INFLIGHT=8`, `PLIRON_DEADFREE`,
  `PLIRON_LTUNDEF`; see `pliron-cfg/src/lib.rs`
  `DEFAULT_ON`/`DEFAULT_VALUES`) closed most of the first gap.
  `CGU_INFLIGHT` (default-on since 2026-11-06) bounds the
  submitted-and-unfinished set — the main thread parks in
  `submit` instead of queueing more unoptimized `Context`s ahead of the
  workers — and cut syn's peak 1.07→0.75 GB (1.70→1.22× LLVM) and
  regex-syntax's 0.55→0.47 GB. The cap was 4 until 2026-11-29, when
  interleaved A/Bs showed it starved the worker pool (backend average
  2.88 of 14 cores; `codegen_to_LLVM_IR` was mostly submit
  backpressure): the default is now 8, which captures ~all of the
  uncapped wall win (syn −0.4s, regex-syntax −0.2s by repeated
  minimums) at ~90 MB below the uncapped peak (syn 864 vs 952 MB).
  Remaining levers: the wasm phase-(A) hump (the whole
  CGU's optimized CLIF is held until waffle translation; translating each
  function inside its pipeline job would release it earlier), and fewer
  ops after inlining. History: `history/2026-10-26-memory.md`,
  `history/2026-10-27-memory2.md`, `history/2026-10-27-memory3.md`,
  `history/2026-11-06-inflight-cap.md`.
  The remaining peak is live data, not allocator retention: CGU
  `Context`s parked at stage B hold their post-inline form (~2× ops,
  ~55 MB each on syn; `history/2026-11-06-siz-mem-attribution.md`).
  Fresh attribution 2026-12-06 (`history/2026-12-06-compile-memory.md`):
  ctime reproduces at geomean 1.519 (regex-wasm 1.759, regex-syntax
  1.628, syn 1.431 / 255 MiB absolute). With both opt-in representation
  levers the fresh five-input
  ctime geomean was 1.412; syn was 1.275 / 163 MiB absolute.
  `PLIRON_IRCOMPACT` is now default-on (2026-12-07) after exact output
  identity evidence; **`PLIRON_CONSTINTER` is now default-on
  (2026-12-18, `c4b1f9cb`)** after fixing the wasm `matmul` blocker in
  `indvars::run_loop` (`27961102`: `self_incs` + deterministic target
  order; `history/2026-12-18-constinter-indvars.md`). xfacts keys
  and `MEMCACHE` are
  not the gap; parallel live CGU IR inventory is. `INFLIGHT=4` proves
  the inventory term (-196 MiB on syn) but costs too much wall;
  stage-B-first scheduling and `MEMCAP=700` were measured and rejected.
  The largest reducible representation term is orphaned append-only
  span-pool entries plus slot-arena high water inside each post-inline
  `Context`. `PLIRON_IRCOMPACT` is the default-on boundary compactor
  (opt-in until 2026-12-07): on syn it drops 3.70M orphaned pool entries (69%) and is
  byte-identical, but median peak RSS falls only 26.7 MiB (853.0 ->
  826.3) with a possible small wall cost, because much of the peak is
  stage-A high water before the boundary and the untouched op/block slot
  arenas now dominate. The larger follow-on is `PLIRON_CONSTINTER`
  (now default-on): syn had 378,480 constant undef shells at publish but
  only 27,764 distinct constants; interning removes 349,516 live shell
  ops (-36.1% of arena ops) and cuts fresh `harness/ctime.py --runs 3`
  peak RSS geomean **1.386x (76) -> 1.326x (80)** (`syn` 784.0 -> 726.7
  MiB, `regex-syntax` 437.9 -> 413.9, `regex-wasm` 372.6 -> 349.4) and
  CMP wall geomean **0.957x (103) -> 0.923x (106)**, with SIZ neutral
  (1.145x; linked wasm bench module 124,495 -> 124,217 B). On wasm,
  fixing `indvars::run_loop` dropped the bench module 125,096 ->
  124,495 B even before `CONSTINTER`, turned `matmul` under
  `CONSTINTER` from +13.3% to -0.2% [-0.2%..0.1%], and left 176/180
  bench functions instruction-identical (all 16 wasm kernels flat,
  geomean 1.002). Post-`CONSTINTER` `PLIRON_MEM_MARK=1` (with
  `peak_footprint_mib()` added in `9a4d7c8d`) put the next two peaks on
  `regex-wasm` at the `nocapture` `ascent!` Datalog runs (`269 MiB`
  peak) and `wasm-pA` (`275 MiB` peak queuing lowered CLIF `FnJob`s
  while the 78 MB `Context` is still live). Both are now closed
  default-on (`058091d7`, `history/2026-12-18-nocap-fast-lowcap.md`):
  **`PLIRON_NOCAP_FAST`** replaces `Capture` and depth-0 `CapNode::wf`
  `ascent!` runs with a flat CSR `u64` bitmask worklist solver (`nocap2`
  peak `269 -> 246 MiB`, exact match), and **`PLIRON_WASM_LOWCAP=32`**
  streams finished CLIF jobs in declaration order into waffle during
  phase (A) (`regex-wasm` RSS `349.4 -> 332.5 MiB`, `ctime.py --runs 3`
  MEM **1.306x (81) -> 1.288x (82)**, CMP **0.929x (105) -> 0.920x
  (106)**; byte-identical on all five inputs). Re-attributing
  `regex-syntax` (`1.443x`,
  `history/2026-12-18-lto-ir-dedup-memfast-nocold.md`) showed span pools
  are `<1 MB`/CGU post-`ircompact` (`ops=67 MB` summed dominates), while
  `cgupool::finish_pre` duplicated uncompressed `LTO_IR` across
  `st.lto_payload`, `job.lto_ir`, and `LtoPayload::encode()`. Moving
  `encoded` into `st.lto_payload` when `!cfg.fat_lto` and writing via
  `postcard::to_extend` (`988d0d57`) cut ~70% of `regex-syntax`'s
  `LTO_IR` overhead (`-17.8M/-19.7M` -> `-5.8M/-5.3M` vs
  `PLIRON_LTO_IR=0`) and ~`18 MiB` peak footprint on `syn`. Together with
  default-on `PLIRON_MEMFAST_NOCOLD` (`89c37027`: `regex-syntax -1,824 B`,
  `kernels -328 B`, `syn -96 B`) and **`PLIRON_LTO_Z=2`**
  (`c07a5d75`/`a529eaa0`, `miniz_oxide` level-2 raw deflate with
  `MAGIC_Z`: `libsyn.rlib` `35.20 -> 7.56 MB`, `libregex_syntax.rlib`
  `11.65 -> 3.37 MB`, `syn` RSS `701.8 -> 682.8M`,
  `history/2026-12-18-lto-z-inline-attr.md`), `ctime.py --runs 3` sits at
  **MEM 1.271x (79)** (`kernels` `1.242x`, `regex-syntax` `1.393x`,
  `syn` `1.143x`), **SIZ 1.139x (88)**, **CMP 0.950x (105)**. Global
  inline tightening (`PLIRON_INLINE=200/240`, `PLIRON_INLINE_ITER=0`)
  was measured under `placement.py` and rejected (`hashmap +7..18%`,
  `hmget +45.5%`, `sortw +1.2..2.1%` insns; other 16 kernels flat).
  Dead-shell sweeping was measured as only
  single-digit MiB upside and rejected; slot-arena compaction needs a
  global operation/value identity remap or a stable value-id
  representation. Round 6 (`history/2026-12-19-concrete-op-lto-stream-kexit2.md`)
  landed two in-tree MEM wins: (1) removing duplicated `concrete_op`
  from `vendor/pliron`'s `Operation` (`6b59472b`, `24 B`/slot; `syn`
  `ops 199 -> 165 MB` `-17.1%`, `regex-syntax` `ops 67 -> 55 MB`
  `-17.9%`), and (2) **`PLIRON_LTO_STREAM`** (`c0f57458`, default-on),
  streaming `SerFunc` records straight into
  `miniz_oxide::deflate::core::compress_to_output` without allocating
  `Vec<SerFunc>`, the full uncompressed `ir: Vec<u8>`, or
  `compress_to_vec`'s `ir.len()/2` pre-allocation (`regex-syntax`
  `397.9/294.7 -> 391.7/286.9 MiB`, 54% of remaining `LTO_IR` gap;
  `syn` `673.2/600.9 -> 668.8/596.4 MiB`, flat wall). Round 7
  (`history/2026-12-19-opspan-attrs-opkind.md`) moved
  `Operation::attributes` from inline `SmallMap<Identifier, AttrInstId, 1>`
  (`48 B`, `62,137` heap `Vec` spills on `regex-syntax`) to an `8 B`
  `OpSpan` into `Context::op_attr_pool: Vec<(u32, AttrInstId)>`
  (`5a544758`, `pliron-ir-opt` `163/163` ok) and compacted
  `Context::op_kind` from `32 B` to `10 B`/slot (`cbf608a2`):
  `syn` `ops` **`165 -> 114 MB` (`-30.9%`)** and `op_kind`
  **`36 -> 4 MB` (`-88.9%`)**, `regex-syntax` `ops`
  **`55 -> 35 MB` (`-36.4%`)** and `op_kind` **`8 -> 0 MB`**, all 5
  outputs byte-identical. Stacked `ctime.py --runs 3` on `cbf608a2`:
  **MEM 1.230x (85)** (`kernels` `1.294x`, `kernels-wasm` `1.261x`,
  `regex-syntax` **`1.335x`** `389.2/291.5M`, `regex-wasm` **`1.225x`**
  `310.5/253.5M`, `syn` **`1.056x`** `641.9/608.0M`), up **+9 pts**
  from Round 1's `76`. Endgame queue: `use_links` (`54M` `syn`),
  `blocks` (`42M` `syn`, inline `AttributeDict`), remaining `ops`
  (`114M` `syn`, 42% dead high-water slots), `op_links` (`25M` `syn`),
  and `LTO_IR` residual (`+5.2M` `regex-syntax`, `+10.9M` `syn`).
  Round 8 (`history/2026-12-19-block-attrs-and-mem-floor.md`) boxed
  `BasicBlock::attributes` (`f2e4b1fb`, `Option<Box<AttributeDict>>`,
  `48 -> 8 B/slot`, `pliron-ir-opt` `163/163` ok): `syn` `blocks
  42 -> 30 MB` (`-28.6%`, `fp 579.0 -> 546.6 MiB`), `regex-syntax`
  `blocks 7 -> 3 MB` (`-57.1%`, RSS `389.2 -> 382.5 MiB`). Stacked
  `ctime.py --runs 3` on `f2e4b1fb`: **MEM 1.220x (86)** (`kernels`
  `1.255x`, `kernels-wasm` `1.252x`, `regex-syntax` **`1.323x`**,
  `regex-wasm` **`1.221x`**, `syn` **`1.066x`**), **CMP 0.959 (103)**,
  byte-identical on all 5 inputs — up **+10 pts** from Round 1's `76`.
  Dead-slot / layout attribution puts us near the structural MEM floor:
  the 42% dead `ops` slots on `syn` are `earlydead-free` (`~170k`) plus
  `inline`/`sroa` churn (`~164k`, recycled in `SlotMap`); `UseSlot` and
  `NodeLinks` are already `24 B` exact; `PLIRON_INLINE_CLEAN=1` saves
  `8–10 MiB` but grows `.text` on 4/5 inputs (`kernels +1,424 B`,
  `regex-wasm +4,874 B`, stays off). On `regex-syntax`, ALL 16 CGUs'
  `ctxmem` combined sum to only `55 MB` (`ops=35M`, `use_links=14M`,
  `blocks=3M`, `op_links=3M`), so the residual `~94 MiB` vs LLVM is
  parallel `Context` inventory + Cranelift/regalloc2 working set +
  `inline` + `LTO_IR`, not one bloated struct.

### Code size

- **Native.** Not per-instruction quality: call-structure-matched
  functions are no larger than LLVM's. Most of the gap is speed-for-size
  transforms with no size or cold gate: bounded partial unrolling and
  peeling (`punroll.rs`), jump threading, loop rotation, inlining volume,
  and the inline memcpy/memmove fast path (`MEMFAST`,
  `lower.rs::small_copy_or_call`). Then aggregates scalarized and moved
  slice by slice where LLVM keeps a memcpy (`sroa.rs`, `slotprom.rs`),
  `uxtb` after bool-returning calls, and loop-header alignment `nop`s
  (`PLIRON_ALIGN`). Kill-switch attribution:
  `history/2026-10-29-ir-excess.md`, `history/2026-10-29-code-size.md`.
  2026-12-19 update (`history/2026-12-19-memfast-nodrop-parity.md`):
  **`PLIRON_MEMFAST_NODROP`** (`93db402c`, default-on) skips `small_fn`
  expansion inside `drop_glue` / `4Drop4drop` bodies (`regex-syntax`
  `-3,248 B`, 54% of the remaining `MEMFAST_SMALLFN` delta from
  monomorphized `Drain<T>` drops; `+0 B` on `kernels`, `syn`,
  `kernels-wasm`, `regex-wasm`). Cold-gating `PLIRON_JUMPTHREAD` was
  ruled out by `nm` attribution: top movers on both `kernels`
  (`nbody::advance`, `k_sortw`, `ipnsort`, `small_sort_general`) and
  `regex-syntax` (`hir::class_chars`, `Translator::visit_*`,
  `Seq::optimize_by_preference`, `Parser::pop_group`) are hot loops and
  parsers, not cold blocks. Full-board `parity.py` on `93db402c`:
  **SIZ 1.157x (89)** (`kernels` `1.295x`, `kernels-wasm` `1.235x`,
  `regex-syntax` `1.239x`, `regex-wasm` `1.169x`, `syn` `0.817x` LLVM,
  wasm bench module `1.27`). Round 6
  (`history/2026-12-19-concrete-op-lto-stream-kexit2.md`) attributed
  `wasmbench.wasm` (`Code +18,803 B`, `Data +4,863 B` incl. `+774 B`
  `-Zbuild-std` path prefix; `br` `3.41x`, `block` `1.86x`, `local.set`
  `1.89x`) and landed **`PLIRON_PUNROLL_KEXIT_WASM=2`** (`745ba6f6`,
  wasm-only because native `sortw` regressed `+18.6%` insns):
  `wasmbench.wasm` `123,842 -> 121,421 B` (`-2,421 B`, `1.271x ->
  1.247x`), `kernels-wasm` `-927 B` (`1.235x -> 1.200x`), `regex-wasm`
  `-1,398 B` (`1.169x -> 1.162x`), `--perturb=8 --best` geomean
  `1.001` (all 16 wasm kernels flat, `hmget -0.8%`). `ctime.py --runs 3`
  on `745ba6f6` + `wasmbench.wasm 1.247`: **SIZ 1.147 (90)**.
  Round 7 panic-string attribution
  (`history/2026-12-19-opspan-attrs-opkind.md`): `wasmbench.wasm`'s
  `Data +4,863 B` (`13,734` vs `8,871 B`) is **not** missing linker
  string dedup (all shared strings are `1` vs `1`); it is `+774 B`
  `-Zbuild-std` path prefix length plus 6 extra `library/*.rs` cold
  panic paths LLVM elides (`str/mod.rs`, `escape.rs`, `fmt/*`,
  `ptr/mut_ptr.rs`, `quicksort.rs`), pulling in `slice_error_fail_rt`
  + `escape_debug_ext` + `Range<u32>::fmt` (`4,301 B` `Code` +
  `~3,500 B` `Data`).
  Inlining volume update 2026-11-10 (`d21d9da`): the inliner's
  loop-callsite bonus (`+limit*8/4` threshold) gated on warm calls
  only, so helpers carrying unexecuted panic paths got a 3x budget —
  regex-syntax's `while !is_eof()` loop inlined `bump` (9 calls) and
  `char` (6 calls) where LLVM keeps them as calls (LLVM's ~5/insn
  cost puts their ~60-insn bodies over its 225 threshold). Gating on
  all calls (`PLIRON_INLINE_WARMCALLS=0`, now default) splits the
  motivating leaf (`hash_one`, 1 call) from call-carrying helpers:
  regex-syntax .text −5.3%, matched-symbol excess vs LLVM −9.4%
  (parse fns at/below LLVM size), parse_only −9.3%, hash kernels
  flat. `PLIRON_INLINE=200` shaves another −6% but regressed
  Hmget +18%/Hashmap +3.3% — rejected; the residual is
  per-function codegen, not one transform. Drop-glue update
  2026-11-10 (`bfc18cc`+`2337769`): glue bodies lower ~1 op:1
  insn, so the ~150-op `drop_glue<Vec<T>>`/`Box<T>` bodies slip
  under the 320-op limit (+alloca-arg save) where LLVM keeps
  them as calls — each clone drags its own `dealloc` /
  `panic_in_cleanup` / `Unwind_Resume` copies (~63 K ops across
  406 sites in regex-syntax alone). `PLIRON_INLINE_DROPLIM=64`
  (default) caps drop-glue call-site thresholds: .text
  356,016→346,064 (−2.8%), `pop_class_op` 752→600 insns (LLVM
  234 — its remaining excess is `Box::new`/`push_mut` inlines
  LLVM also makes plus extra MIR drop sites), regex wasm
  objects −1.0%, kernels flat. Byte-copy update 2026-11-10
  (`0a00710`+`b984514`): scalarized 2-byte aggregate copies
  (the `{u8,u8}` swaps in `drift::sort`/`quicksort`) emitted
  `ldrb`+`ldrb`+`strb`+`strb` where LLVM emits `ldrh`/`strh`.
  `stmerge` (default) folds adjacent `load.i8`/`store.i8` copy
  pairs into `load.i16`/`store.i16`: `drift::sort<
  ClassBytesRange>` 963→867 insns (LLVM 369 — its residual is
  the usual cmp/cset/add bookkeeping, not copies), rlib
  −200 insns, wasm −573 B, Sortw −11%. Narrow-int update
  2026-11-10 (`2e23071`): `ireduce.i8/i16` lowering materialised
  `uxtb`/`uxth` unconditionally (1,633 `uxtb` in the regex-syntax
  rlib vs LLVM's 9). `PLIRON_NARROWEXT` bits 64/128/256 add a
  `wide_uext_clean` source oracle (skip the extension when the
  wide register is already zero above the destination width) and
  targeted source/consumer fusions (`ushr`+`ireduce`→`ubfm`,
  `ireduce` of a single-use load→narrow `uload`, narrow stores of
  `ireduce` store the wide reg, `ushr (ireduce x),k`→`ubfx`,
  chained `ireduce`s extend once, `select` arms read the wide
  source): regex-syntax .text −768 B, `uxtb` 1,633→1,381. A
  dirty-source passthrough variant converted one shared `uxtb`
  into per-use extensions/tests and grew .text — reverted; the
  residual `uxtb`s are multi-use producers where materialising
  once is already optimal. Tail-trap update 2026-11-10
  (`da593ef`+`b6adf36`): functions ended in `bl noret_callee;
  udf` where LLVM ends at the `bl` (the `NORETURN_CALL` trap
  elision already dropped mid-function copies; the last block's
  was kept so a return address never pointed past the function —
  unwind lookups use `ret_addr - 1`, which still lands on the
  `bl`). `PLIRON_NORETUDF` (default) drops it too: regex-syntax
  .text −1.1 KB, `udf`s 523→200.
- **xcgu copies.** On kernels, ~14 KB of the rlib gap is per-CGU IPO
  clones (genuinely specialised, not dedup-able at the link) and ~5.5 KB
  is byte-identical `non-external` copies ld64 keeps in full. A linked
  binary shrinks the gap roughly in half (kernels: 14 KB / 5.5%
  `__text`), so part of the rlib metric is dead-strip noise. The
  `PLIRON_ALIGN` pads are concentrated on small loops where they earn;
  `PLIRON_ALIGN_MAXB=<bytes>` (skip pads on loops whose body exceeds the
  cap) recovered only ~0.2-0.5% and stays opt-in. Full attribution:
  `history/2026-11-06-siz-mem-attribution.md`.
  **Dedup (default-on since 2026-11-06):** `PLIRON_XCGU_HOME=mono`
  elects one owner partition per shared `inlined` mono item (rustc's
  "CGU-private copies" — drop glue and shared generics, ~205 symbols
  / 430 KB of `syn` text defined in 6–13 objects each) as well as
  per `extra` copy, `PLIRON_XCGU_PROMOTE=copyable` promotes the
  owner's `Internal` def hidden-external, and `home_copies` turns
  every surviving duplicate into an import of the one body — zero
  multi-defined symbols on `syn`. Card deltas when flipped on:
  syn SIZ 1.753→**1.202** (also CMP 1.31→1.13, MEM 1.84→1.69 —
  converted bodies skip lowering entirely), regex-syntax SIZ
  1.897→1.811, kernels 2.065→1.975, wasm unchanged. Bench runtime
  neutral (−0.04% geomean); crates.py tier 2 clean (31 crates).
  `PLIRON_XCGU_MONOMIN` (default 200 MIR stmts) keeps ordinary
  small items per-CGU — bodies that inline away everywhere must not
  force an owner def `dead_fns` can't strip; drop glue and other
  shims always elect since they survive inlining regardless.
  `=1`/`=all`/`=0` keep the older copy modes.
  `history/2026-11-06-xcgu-dedup.md`.

  Fresh artifact attribution 2026-12-06
  (`history/2026-12-06-code-size.md`): current five-input machine-code
  geomean is 1.503, or 1.520 including the 1.607 wasm bench module.
  kernels remains worst at 1.906, but its once-large byte-identical
  xcgu-copy term is now below 1 KB; the net +26.5 KB is concentrated
  in out-of-line hashbrown/sort/kernel bodies and inlining shape.
  `PLIRON_XCGU=0` removes 9.9 KB mostly by removing profitable
  caller specialization, so it is not a no-loss lever. regex-syntax
  still has ~11.8 KB of byte-identical repeated fmt monomorphs, but
  lowering `XCGU_MONOMIN` grows total text (100: +5.4 KB, 1: +43.6
  KB) because owner defs survive even where copies inline away; the
  open dedup lever is survivor-aware, not blanket election. **Survivor-aware
  dedup is now default-on as `PLIRON_XDEDUP`** (off switch `PLIRON_XDEDUP=0`;
  scoped to ELF and Mach-O, no-op on Windows/COFF, wasm, and
  `PLIRON_XFACTS_ALL=1`; [`history/2026-12-25-xdedup.md`](history/2026-12-25-xdedup.md),
  design in [`history/2026-12-25-x64-num-bigint.md`](history/2026-12-25-x64-num-bigint.md)
  §9 and §11): stage-A ABI freeze (`spec`, `sret2reg`, `deadarg`, `tailcc`,
  `scan_avx2_wide`), crate-disambiguated hidden aliases (`__pliron_xd_`) for
  upstream-primitive generics, stage-B lowest-ordinal surviving-copy election
  keyed in `CguFacts::digest`/`cgucache`, and an unconditional end-of-crate
  object-symbol election verifier (`src/xdedup.rs::verify_crate`) with
  `PLIRON_UNSAFE_XDEDUP_ELECT=1` and `PLIRON_UNSAFE_XDEDUP_NODIGEST=1`
  must-fail probes. Measured x86-64 pure `.text`: `num-bigint` `1.304x ->
  1.209x` (`-13.2 KB`), `serde-derive` `-247.7 KB` (`-12.5%`), 11 native
  `ctime-v3` crates `-291.4 KB` (`0.965x -> 0.901x`), 14-input `ctime-v3`
  SIZ `1.093x -> 1.072x`, 8-app `-64.5 KB`, `appbench-ext` `-28.1 KB`;
  8-app exact instructions `-0.09%` ex-`hashbrown` (`syn_parse -0.285%`,
  `serde_json -0.828%`, `toml_roundtrip +0.414%` real ABI-freeze cost).
  aarch64 held-out 8/8 and popular 10/10 exact instructions: no regressions
  (`rust-compression 1.000x`, `rust-html-rewriter -0.55%`, `image` med `x`
  `0.9569 -> 0.9569`, `csv -0.38%`). x86-64 tier-2 `crates.py --deps pliron`
  34/34 (`9,075` passed / `16` failed == stock, `pliron-only 0`) in both
  normal and `CGUCACHE_CHECK=1` passes, `editsweep` `syn` 14/14, macOS gate
  199/199. Follow-up
  artifact inspection found the cheap half: regex's repeated fmt bodies
  already had elected hidden owners, but `home_copies` kept data-held
  (vtable) copies local for late devirt-inline visibility. Opt-in
  `PLIRON_XCGU_HOME_DATA=1` converts them and cuts regex text 362,012
  -> 349,820 B (kernels -500 B). Runtime was measured 2026-12-07
  (`history/2026-12-07-quiet-parity.md`): the native kernels keep the
  same code (1,602 identical function bodies, six vtable shims move
  CGU) and the wasm kernel module is byte-identical, but exact counts on
  the held-out programs show one real loss, rust-html-rewriter +0.014%
  (`Token::into_bytes` no longer inlines a 4-instruction `call_mut`
  shim at 16 sites), and linked text moves only -6.0 KB over the eight
  programs with blind-sig +1.2 KB and pulldown +0.6 KB. It stays
  opt-in; the loss and both growths are small data-held copies, so a
  size floor on the conversion is the untested fix. The remaining unelected-small-copy problem
  is global symbol liveness across CGU boundaries and is documented as
  design-scale in `history/2026-12-06-code-size.md`.
- **Emulated-EH tax (measured 2026-11-12, x86-64 COFF).** On a
  call-heavy probe (5254 B vs 2437 B LLVM = 2.16x, 1226 vs 694
  insts): every maythrow call site pays `load __pliron_eh.flag;
  brif` plus register shuffling (~10-15 B), and every function
  containing one pays the ~25 B `_tls_index`/`gs:[0x58]` chain —
  zero inline cost under LLVM's SEH `.xdata`. Forwarding shims
  (`__rust_alloc` et al.) show it worst: 59 B vs LLVM's 5-byte
  `jmp`. Secondary: no push/pop prologue (movq spill pairs at
  ~4-5 B vs 1 B), movq traffic 379 vs 157 (call arg shuffling +
  EH spills), no tail calls, dead `jmp` stubs after `ret`.
  Landed: strict-`nowrite` callees now skip `eh_check` (an
  emulated raise is a TLS store; a write-free callee can contain
  none) — nounwind inference already covered `nounwind` callees;
  `stubhoist` sweeps orphaned forwarder blocks unconditionally.
  `commonret` (default-on, `PLIRON_COMMONRET=0` off) folds
  `brif c, A, B` whose arms are the same `return` — the
  `brif flag, return, return` `eh_check` shape on drop-free/void
  exits — and the flag load is `MemFlagsData::trusted` so the
  dead check DCEs: `__rust_dealloc` 49 B → 13 B, probe text
  5254 → 5023 B (-4.4%). Import/indirect calls keep the check —
  a foreign callee can call back into pliron code that raises
  (the `sort_by` callback case), so they legitimately maythrow.
  The remaining big lever is real SEH (`docs/seh-design.md`,
  unlanded).
- **wasm.** Op density, not dead code: `local.get`/`local.set`, `br` and
  `if`/`else` counts are several times LLVM's (see the runtime entry on
  local traffic). The default-on wasm size set (`PLIRON_WASM_NOIRRED`,
  `PLIRON_WASM_NOREC`, `PLIRON_WASM_GC`, `PLIRON_REDUCIBLE`,
  `PLIRON_WASM_HOTLEAF`, `PLIRON_INLINE_SMALLSCC`, `PLIRON_WASM_SOLO`,
  `PLIRON_WASM_TINY`, `PLIRON_WASM_ELIDEBLK`, `PLIRON_WIFRET`) removed
  the inlining blow-up. `tools/pliron-wasm-ld` folds GOT `global.get`s
  to `i32.const` where the immediate is no larger than the global index.
  History: `history/2026-10-27-wasm-size.md`.

### Stack frames

- 2026-11-17: regex-syntax STK 1.043 (51,120 B against 49,008). 166
  functions are over LLVM by 7.5 KB, offset by 5.4 KB under it. In
  the 17 `visit_`/`parse_` functions over LLVM, 2.3 KB of 2.35 KB
  excess is regalloc2 spill area: `visit_class_set_item_post` gets
  1200 B of spill slots from CLIF that, with `PLIRON_SROA_FRAGCOPY=0`,
  differs in a few instructions and gets 512 B (spill-slot
  assignment, not pressure). Slots left: `pop_class_op` 576 B vs
  LLVM's 448 frame, `push_class_open` 808 B; 8 slots in regex-syntax
  still have markers the stale check drops (reads in a later block).
  History: `history/2026-11-17-stk.md`.
- Copy-only aggregates (regex-syntax `pop_group`/`pop_class`, 160–224 B
  states taken apart field by field) get one spill slot per scalarized
  field. Lever: memcpy-chain forwarding so a copy-only alloca can stay in
  memory. History: `history/2026-10-27-spills3.md`.
- regalloc2 reloads once per `br_table` edge instead of once at the join.
- The stage-2 self-host fails 6 deep-recursion UI tests that stock
  passes: rustc's parser and AST lowering frames are larger than LLVM's
  (README, `selfhost/verify.sh`).

### Correctness

- **windows-msvc catch.** With stock std, `catch_unwind` in pliron-built
  code cannot catch a real SEH throw unless built `PLIRON_SEH=1`; EH is
  emulated and works only when std is backend-built. Design for real
  SEH catch: [`seh-design.md`](seh-design.md) (opt-in `PLIRON_SEH=1`).
  Validated on Windows 2026-11-30: `unwind`, `unwindmem`, `unwindstd`
  and `invokeblk` all pass under `PLIRON_SEH=1` with stock std —
  needed the `keep_tail_trap` vendored-Cranelift fix (a
  `PLIRON_NORETUDF`-dropped `ud2` left a call's return PC exactly at a
  `.pdata` `EndAddress`, so `RtlLookupFunctionEntry` missed the frame
  and the OS unwind derailed into a `ud2` loop). Remaining before
  default-on: the same validation on aarch64-windows plus a bake
  period.
- **IPO on `xcgu` copies vs the wasm linker's name fold.**
  `pliron-wasm-ld` folds same-named bodies across objects and keeps the
  smallest, which is sound only if every copy keeps the generic
  semantics. `spec` now skips copies on wasm; any other callee-side IPO
  that rewrites a copy's body per CGU has the same hazard
  (`history/2026-10-30-wasm-spec-xcgu-copy-fold.md`).
- **wasm32 std miscompiles (fixed 2026-11-06).** `float_fmt` (trap)
  and `hm_u64` (missed hashbrown lookups) were one bug: wpeep's `delse`
  folded `br K` whose label K was a `loop` — a back-edge, not a forward
  exit — because `ends_clear` never checked the construct type of the
  `end`s it counted. Ancestor-opcode stack added; `run_std.mjs` is
  green (`history/2026-11-06-delse-loop-backedge.md`).
- **Corpus replay is lossy.** The corpus fact header does not carry
  every `Pipe` fact table, so a clean replay does not clear a step
  ([`miscompile-triage.md`](miscompile-triage.md#replay-fidelity-gap-found-the-hard-way)).
- **Crate coverage.** `harness/crates.py` defaults to `--deps stock`:
  only the crates' own code goes through the backend, not their
  dependencies or doc-tests. `--deps pliron` is the full run.

## Work list

### Infrastructure backlog (2026-12-19)

- **Packed `PLIRON_STEPCACHE` format (re-enable on Windows)**: `PLIRON_STEPCACHE` is gated off by default on Windows (`#[cfg(not(windows))]` in `pliron-cfg/src/lib.rs`) after `e7b85589` showed bimodal ~1.2 s NTFS stalls (`unicode-norm` `1913 → 493 ms`, `kernels` `1944 → 1155 ms` with `PLIRON_STEPCACHE=0`). Root cause: ~33k tiny per-pipe files overwhelm NTFS metadata / antivirus scanning. Batching cache entries into fewer, larger files (sharded append/pack store or SQLite/redb-style blob pack with index) removes the per-entry create/open/stat storm, would let Windows re-enable the cache, and should marginally cut syscall overhead on Linux/macOS too.

### Codegen queue (2026-11-17, overnight)

Ranked work for the agents that keep improving generated code; take the
top item nobody holds, mark it with the date when you start, move it to
the history log when it lands. Every item: default-off knob, unit tests,
corpus replays, `harness/xcorpus.py` for IR-pass changes, the wasm
kernels (no kernel may lose; time only at load under ~10, else report
bytes and leave it opt-in), one dsa build with the 19-workload
cross-check (the LLVM side must be built from the same dsa HEAD:
`bench.mjs` refuses otherwise).

1. **N1, the wasm loop-site inline bonus** (in progress 2026-11-17).
2. **`game_asteroids` — closed as a documented partial** (2026-12-06: `PLIRON_INLINE_HOTWARM=2` flipped default-on. It admits warm-leaf FP constructor closures across the `array::from_fn` boundary; the rapier2d driver's `assemble_operator` drops 11,804 -> 10,136 B, 656 -> 523 memory ops and 19 -> 15 calls, the module shrinks 11.4 KB, checksums are equal, and placement timing improves 56.129 -> 54.906 ms against LLVM 47.206 — still a real 1.163x residual, not parity. wasm kernels are byte-identical, so no kernel can lose. The remaining headroom is residual i64 memory traffic/control around the small matrices; the whole-nest bunroll probe was rejected and a follow-on `LEANCOST_PCT=35` probe on top of hotwarm was measured and rejected as redundant (+2.6 KB module, no timing win). Details: `history/2026-12-06-asteroids-hotwarm.md`, prior localization in `history/2026-12-06-asteroids-bunroll.md`).
3. **Inline nalgebra's small products by their simplified size — closed: broader waiver refuted.** (2026-11-17: `PLIRON_INLINE_LEANCOST=2` and `PLIRON_UNROLL2_BUNROLL=256` landed opt-in. 2026-12-06: `PLIRON_INLINE_LEANCOST=2` with `PLIRON_INLINE_LEANCOST_FP=4` flipped default-on — rapier2d driver 1.248 -> 1.179 against LLVM under placement perturbation, wasm kernels byte-identical, +3.1K driver module / +5.5K dsa package with all workload results equal; then `PLIRON_INLINE_HOTWARM=2` flipped default-on — driver module -11.4 KB, `assemble_operator` 11,804 -> 10,136 B / 656 -> 523 memory ops, driver time 56.129 -> 54.906 ms against LLVM 47.206. Final remarks audit on that main: the motivating product no longer appears as an IR inline rejection at `assemble_operator`; the remaining fixed-vector subtraction is rejected only because the FP gate misses its rolled loop, but admitting it with `FP=2` is reproducibly slower despite smaller code. A bounded memory-forwarding lean-cost prototype was likewise rejected: +251 KB module for at most ~0.4 ms noise-level driver movement, because it flattened large numeric collision/solver meshes. The constant-trip-unrolled cost model therefore has no positive target left; remaining asteroids headroom is item 2 downstream memory/control codegen. Details: `history/2026-12-06-nalgebra-leancostmem.md`, `history/2026-12-06-asteroids-hotwarm.md`).
4. **`dims_page` 1.2x** (2026-12-06: two push-over caps flipped default-on: `PLIRON_INLINE_DROPLIM_WASM=16` for the drop-glue half — wasm kernels byte-identical, dsa package -1.58 MB — and refined `PLIRON_INLINE_V8CAP=90`/`SITES=1` for shared small callees — kernels geomean 0.998 with `hmget` -4.5% and no loser, dsa package another -160 KB, focus best geomean 1.090 -> 1.078. `dims_page` is still about 1.15-1.17; the residual visitor/`ResolvedAdt` large-body mesh remains open. 2026-12-06: `PLIRON_INLINE_ONCE_WASM=4` landed opt-in — it merges that mesh and takes another -3.03 MB off the package, with `dims_page` best 1.159 -> 1.123 and large CRDT wins, but `hash_text` 0.993 -> 1.178 and small VM losses make it not flippable. The one bounded mode-5 narrowing was tried and rejected: it excluded allocator/blake3 loops but also failed to merge the ResolvedAdt mesh, added a `hashmap` kernel loss, and did not keep the dims/CRDT wins. A follow-up code read (`history/2026-12-06-wasm-once5-mechanism.md`) shows mode 5 did not perturb the merge mechanics; its size/global-density proxy simply excludes the smaller adapter bodies. The next bounded experiment, if this lane is reopened, is structural: admit looped callees whose loop blocks carry warm calls onward through the iterator chain, while leaf/allocator loops stay barred; item 4 otherwise closes with mode 4 documented opt-in, docs/history/2026-12-06-wasm-once4.md): same method; the
   self-time join first.
5. **`contains_rng` +9.5% on wasm** (an honest gap since the `black_box`
   fix: its bounds are no longer constants). Compare with LLVM's wasm and
   TurboFan code for the loop.
   **2026-11-17:** the loop runs rolled, one `p + 4 == end` test per
   element (TurboFan: 9 instructions and a branch per element; LLVM
   interleaves by 2 behind one counted test, 9.5 instructions and half a
   branch). `punroll` keeps counted loops of unknown length rolled (the
   native rule), and peels 8 iterations instead. Two opt-in knobs:
   `PLIRON_PUNROLL_COUNTED_WASM=K` unrolls them K wide on wasm, and
   `PLIRON_PUNROLL_DWLATCH=1` stops `punroll` keeping a do-while's
   counting latch test in every copy (it was recorded as a side exit; the
   group guard already covers copies 0..K-2), without which the unroll
   gains nothing (K=8: guard plus 8 branches per group). Together at K=4,
   8 layouts, quiet machine: `contains_rng` +9.7% -> -0.6% against LLVM,
   `matmul` -25.5% -> -53.9%, `sieve` -3.6% -> -10.2%, geomean 0.927 ->
   0.892, module -1,011 B; but `strwork` +2.7% -> +5.4% (a placement
   control moved it +0.7), likely the short `pad`/`do_count_chars`/
   `pad_integral` loops that lost their peel. Not flippable until
   `strwork` keeps its time. `DWLATCH` alone leaves the kernel module
   byte-identical.
   **strwork, later 2026-11-17:** not the peel. A profile puts 47% of
   `strwork` in dragon's `format_exact`, whose bignum loops (a few limbs)
   unrolled: its samples +5% at K=4. Peeling first
   (`PLIRON_PUNROLL_PEELFIRST=1`) made `strwork` worse (+4 points);
   unrolling only store-free loops (`PLIRON_PUNROLL_COUNTED_WASM_NOSTORE=1`)
   kept `strwork` but lost `matmul` and `sieve`. What separates them is
   function size: the kernels' loops sit in functions of 300-750
   instructions, dragon's in 1,270-6,146, `pad`/`pad_integral`/
   `do_count_chars` in 865-1,071. `PLIRON_PUNROLL_COUNTED_WASM_FNMAX=800`
   (on top of main with `DWLATCH` default on; `--perturb=4`, quiet
   machine): `contains_rng` +10.2% -> -0.6%, `matmul` -26.0% -> -53.9%,
   `sieve` -3.9% -> -9.6% (`vec![true; n]`'s fill loop), `parse_only`
   -4.8% -> -6.1%, `strwork` +4.2% -> +4.5% (ranges overlap), every
   other kernel within its range, geomean 0.942 -> 0.897; plain K=4 in
   the same session: `strwork` +4.5% -> +6.1%. Corpus replays (wasm
   bench, dsa every 8th) clean. **Landed default-on in `2477ca01`:
   `COUNTED_WASM=4` with `COUNTED_WASM_FNMAX=800`; verified still in
   `DEFAULT_VALUES` on 2026-12-06, so this item is closed.**
6. **N7, the default hmget +5% / 102 vs 96 TurboFan instructions per
   lookup**: `invparam` splits the lookup loop into two headers (the
   memory base reloads at both), the hash expression has two extra
   xor/rotate pairs, `k + (round & 1)` is recomputed per lookup.
   **2026-11-17:** on current main `hmget` is +1.9%, and the parity is
   hoisted (the CLIF carries `k` stepping by 977). The hash's extra ops
   are SipHash's last round: `v3 = rotl(v3, 21) ^ v0` and the result
   `v0 ^ v1 ^ v2 ^ v3`, where `v0` occurs twice in one xor tree; LLVM
   cancels it (and `v0`'s last `rotl 32` and `iadd` die), our egraph only
   cancels `x ^ x` inside one `bxor`. New CLIF step `xorcancel`
   (`PLIRON_XORCANCEL=1`, opt-in, after `clifpeep`): repeated leaves of
   an xor tree cancel. `hmget`'s lookup loop 357 -> 343 wasm ops (xor 29
   -> 27, LLVM's count), module -144 B; quiet machine, `--perturb=4`:
   `hmget` +1.9% -> -3.8% against LLVM, `hashmap` +0.4% -> -2.1%, every
   other kernel within its range, geomean 0.897 -> 0.891. Step
   diffcheck on the kernels and corpus replays (std, clcg every 8th,
   wasm bench, wasm dsa every 8th) clean. `PLIRON_INVPARAM=0` on top
   adds nothing measurable (`sieve` looked worse). **Landed default-on in
   `85ddf535`; verified still in `DEFAULT_ON` on 2026-12-06, so the
   xorcancel step of this item is closed.** Remaining difference: our wasm keeps more values in locals
   (`local.get`/`set` 98/37 against LLVM's 64/6 in the loop), N9 #4.
   **Locals, later 2026-11-17:** unchanged by `BLKHOIST`/`WCOAL_EDGE`.
   No `local.set x; local.get x` pair is left for `wpeep`; the sets come
   from order: a value used twice is computed early and read back after
   unrelated work (SipHash's `v0 += v1` before `rotl(v1, 13)`, read by
   `bxor rot, sum`). New wasm-only CLIF step `stkorder`
   (`PLIRON_WASM_STKORDER=1`, **default-on since 2026-12-18 `a4e72824`**,
   along with `PLIRON_WASM_NOREALIGN` after `--perturb=8` showed both
   flat-to-better across all 16 wasm kernels: `0.943` and `0.945` vs
   `0.945`; `history/2026-12-18-wasm-norealign-stkorder.md`, last before
   `brhint`): such a value
   moves next to its first use, and a commutative first use takes it as
   its first operand. Lookup loop 343 -> 328 ops (`local.get` 98 -> 83,
   `set` 37 -> 22, `tee` 22 -> 37), module -234 B, step diffcheck and
   corpus replays clean; quiet machine, `--perturb=4`: no kernel moves
   (`hmget` -3.8% both, geomean 0.892 both): TurboFan allocates
   registers from the locals itself, so the traffic is bytes, not time.
   Of the 22 sets left in the loop, 7 are loop-carried values written at
   the back edges (`invparam`'s two headers duplicate them), 9 are read
   more than once, 5 once but not next to the set.
7. **N9 #3 and #4**, constant rematerialization (up to 824 KB on dsa)
   and values parked in locals across block openers (0.3-0.6 MB):
   waffle `treeify.rs::is_remat`, `stackify.rs`. Done 2026-11-17 as
   two opt-in waffle knobs (`vendor/waffle/PLIRON_PATCH.md`); the dsa
   cross-check is pending until dsa builds. `PLIRON_WASM_CONSTLOCAL=1`
   (#3): a constant group whose immediates cost more bytes than one
   `const; local.set` at entry plus a `local.get` per use gets a local.
   `PLIRON_WASM_BLKHOIST=1` (#4): straight-line code right before a
   `block` moves into it. The cause of #4 is the `if` -> `block`+`br_if`
   rewrite (`PLIRON_WBRIF`, default on), not the merge-node openers:
   the kernel module has 1,010 parked values by default, 96 with
   `PLIRON_WBRIF=0`, 91 with the knob (90 cross a `loop` opener).
   Kernel module 165,438 bytes; 162,902 with CONSTLOCAL, 162,895 with
   BLKHOIST, 160,359 with both (-3.1%). Every kernel's result matches
   and none moves outside its `--perturb=4 --best` range (load 15-23,
   not a quiet machine): flip both once a quiet run and a dsa build
   agree.
8. **vm_loop / vm_mandelbrot +5-10%** (the Mimas interpreter's dispatch
   loop): profile `step_one`. Looked at 2026-11-17 on the fad51e94
   packages (dsa HEAD does not build, so there is no dsa cross-check
   yet). Retired instructions per call (`--loop=N` minus `--loop=2`):
   vm_loop 2783M against LLVM's 2717M (+2.4%), vm_mandelbrot 3081M
   against 3006M (+2.5%); cycles about even. The profile shares match
   (dispatch loop ~51%, `step_one` 37-40%) and the TurboFan code of
   both hot functions is nearly the same instruction for instruction:
   `step_one` has a larger frame (240 bytes against 144) and loads
   opcode tags as `ldr`+`and` where LLVM uses `ldrb`; the gap is
   spread out, with no single cause. A standalone reduction of the
   dispatch shape (`step` returning a 136-byte `Flow` through sret)
   found one real cause that the dsa package does not have at its
   `step_one` call: sroa wrote every slice of the split sret temporary
   back before each call (18 `i64.store` per iteration; 33.1 ms
   against LLVM's 20.2). `PLIRON_SROA_SRETNOSYNC=1` (opt-in, stanza
   `sretnosync`) skips that writeback (21.5 ms). On the wasm kernels
   it changes only `k_sieve` (two dead stores; timing unchanged under
   `--perturb=4`), and on std 60 of 4,925 functions (`xcorpus`: no
   mismatch on wasm or std). The two residues, looked at the same
   evening: (a) the 240-byte frame is TurboFan's spill area, not our
   shadow-stack frame. Our `step_one` sets no shadow frame on the hot
   path (LLVM's allocates 720 bytes on every call); TurboFan's area
   follows the wasm locals (ours 28, LLVM's 12), but the profile has no
   hot spill or reload in `step_one`: the only cost is one more
   `sub sp` in the prologue. (b) The `ldr`+`and` tag loads are
   `ireduce.i8 (load.i32)`: `loadfwd` forwards the tag byte read of a
   copied `Val` out of the copy's first word and `dem64` narrows that
   word to i32, so wasm loads 4 bytes and masks. `PLIRON_LDNARROW=1`
   (opt-in, step `ldnarrow` after `dem64`, `clifpeep::ldnarrow`, tests
   `pliron-clif-opt/tests/ldnarrow.rs`) loads the reduced width when
   every use is an `ireduce`. The reduction: `&255` 32 -> 14 (LLVM 17),
   `load8_u` 24 -> 42, time unchanged (139 vs 141 ms, LLVM 130). wasm
   kernels: 4 functions, -8 instructions, `nbody` unchanged under
   `--perturb=4`. Corpus replays (`--check`, `PLIRON_VERIFY=full`): std
   290 of 2,463 functions change, the dsa corpus 402 of 8,685 (every
   8th), verdicts identical. Native, exact counts: pulldown-cmark
   -149.0k (-0.28%), rust-html-rewriter -144.8k (-0.14%),
   rust-protobuf -61.2k (-0.09%), regex -13.0k, the rest within noise,
   native kernels unchanged. Ready to turn on for native; the dsa
   cross-check is pending until dsa builds.
9. **Native**: the held-out programs (`bench/heldout/run.py`, 1.08x
   on 2026-11-09) with tonight's wasm-only defaults tried on native one
   at a time (`PLIRON_LICM_GTE=1`, `PLIRON_LICM_SLOTPROV=1`,
   `PLIRON_INLINE_RECX=1`): exact instruction counts with
   `bench/heldout/irdiff.py` decide.
   **Done 2026-11-17.** First a binary hash per (program, knob) from
   `ab.py` builds, to skip knobs that leave a program byte-identical (the
   whole-process counts of `ab.py` wander by 0.1-0.2% between runs of one
   binary on these 50-100M-instruction programs, too much for these
   deltas). Then exact callgrind counts (`irdiff.py`, aarch64-linux-musl)
   for each changed pair. Noise floor: two builds of the same tree differ
   by ~200 instructions on regex and rust-json; blind-sig differs by
   ~20k run to run (random input) and decides nothing. blake3-scalar and
   rust-protobuf are byte-identical under every knob. Deltas against the
   default, in instructions:

   | knob | pulldown | regex | compression | html-rewriter | rust-json | blind-sig |
   |---|---|---|---|---|---|---|
   | `MEMCPYOPT_SIBARMS=0` (on by default) | **-25.5k** | +1.9k | = | +56.7k | +49.6k | noise |
   | `LICM_GTE=1` | = | -57.2k | = | = | +115 (noise) | noise |
   | `LICM_SLOTPROV=1` | = | = | 0 | = | = | = |
   | `INLINE_RECX=1` | = | -151 | = | -30 | -423 | = |
   | `FCMPFOLD=1`, `FMUL1=1` | = | = | = | = | = | = |
   | `UNROLL2=1` | -11.9k | -147 | -7 | -179k | = | = |
   | `SROA_SRETNOSYNC=1` | -18.8k | -1.0k | = | -12 | -22.4k | noise |
   | `PUNROLL_DWLATCH=1` | = | -1.2k | -1.7k | = | = | = |

   (`=`: byte-identical binary.) SIBARMS, already on, costs
   pulldown-cmark 25.5k (+0.05%) and saves html-rewriter 56.7k and
   rust-json 49.6k: kept on, pulldown-cmark noted. Native kernels
   (`kernels` bench binary, per-function diff): only `UNROLL2` and
   `SRETNOSYNC` change kernel code (`varint_postcard` -0.25% and -4.8%
   retired instructions), the rest none. Flipped on everywhere:
   `PLIRON_SROA_SRETNOSYNC`, `PLIRON_UNROLL2`, `PLIRON_LICM_GTE` (the
   `_WASM` spelling still works) and `PLIRON_PUNROLL_DWLATCH`; together
   pulldown-cmark -30.7k (-0.06%), regex -59.6k (-0.12%), compression
   -1.7k, html-rewriter -179k (-0.18%), rust-json -22.2k (-0.04%).
   Left as they are: `LICM_SLOTPROV`, `FCMPFOLD`, `FMUL1` (no native
   program changes) and `INLINE_RECX` (within noise; its win is code
   size on recursive `Clone`s, which none of the eight has).
10. **Native: the largest remaining gaps, rust-html-rewriter first**
   (2026-11-21 evening, exact callgrind counts with the defaults of
   `e8024e47`: html 1.133x, pulldown-cmark 1.103x, json 1.103x, blind-sig
   1.092x, regex 1.078x, protobuf 1.052x, blake3 1.047x, compression
   1.044x; geomean 1.081x. 2026-11-22, `5803b61c`: html 1.124x, 96.44M
   against 85.83M; `5bd011ac`: html 1.106x, 94.94M (deeper xcgu leaf
   walk, `SELARGS_EXT`, `MEMFAST_SMALLFN`, memchr's NEON `shrn`/`umaxp`);
   `1561780d`: html 1.104x, 94.77M (`JT_DIRECT`, `MINCMP`,
   `ELABKEEP_WIDE`); `89d1db31`: html 1.097x, 94.12M (`A64_PUSHFOLD`,
   `AMODENEG`, `EDGECONST=2`, `ARGPARAM=1`). All eight at `b18b1856`
   (exact callgrind counts): html 1.097x, json 1.092x, blind-sig 1.087x,
   regex 1.076x, pulldown-cmark 1.048x, blake3 1.047x, compression 1.043x,
   protobuf 1.033x; geomean 1.065x (1.081x on 2026-11-21). Then
   `AMODESPLIT` (json -5.0%). Time at `8e8398f9` (`ab.py`, macOS, 7
   rounds): html 1.031x LLVM (cycles 1.037x; was 1.091x time that
   morning), json 0.979x (cycles 0.994x), pulldown-cmark 1.045x. All
   eight at `0a8caedb` (`JOINCMP`, `NFOLD2_BR`, `COST_NOPAD`,
   `SWITCH_GCC=3`): html 1.096x, blind-sig 1.088x, blake3 1.047x,
   pulldown-cmark 1.042x, compression 1.042x, json 1.037x, protobuf
   1.032x, regex 1.018x; geomean 1.050x. At `c361276f`
   (`MERGETHREAD2`, `BUMPHOIST_LOOPONLY`, `WIDE128_VARSHIFT`, `LOWBITS`,
   `WIDE128_MULUNLOCK`): html 1.090x, blind-sig 1.086x, blake3 1.047x,
   compression 1.042x, json 1.037x, protobuf 1.031x, pulldown-cmark 1.030x,
   regex 1.018x; geomean 1.047x. Time (`ab.py`, 9 rounds, load average 11,
   cycles): html 1.054x, pulldown-cmark 0.962x, regex 0.997x. 2026-11-24
   `98f36846` (xcgu-home keeps data-taken copies — vtable-slot copies
   like `impls::call_mut` survive to the post-constload devirt window):
   html (`ab.py`, 15 rounds) 1.063x instr / 1.009x cycles, all `bl`
   call_mut/shim sites inlined; protobuf +0.1% instr (still ~4% faster
   cycles than LLVM), blind-sig unchanged. `c6f97c84` adds aarch64
   `LoadAddr` rematerialization (spilled `stack_addr` reloads re-emit
   `add rd, sp, #off`) and `PLIRON_MEMFAST_MED=1` (opt-in (32,64] copy
   arm; flat on the corpus — kept for band-heavy workloads): html
   109.08M instr. asmvs after the shim fix: residual is `ptr:570`'s
   copy-cascade footprint vs `bl memcpy` (+47), `vec:2955`/`raw_vec`
   field loads spread over ~150 inlined copies (+67), `slot-*` surviving
   allocas (+114), and `spill-*` (+37). The per-site shapes match LLVM
   (`str` vs `ldr+add+str` at vec:2955; same reload after the outlined
   `reserve_one_unchecked`); the delta is copy count and register
   coverage, not a missing pass — `ncc` call-kill, `edge_pre` load-PRE,
   `PLIRON_SHRINKWRAP` and the remat stack are all on. 2026-11-25→26
   (`176f1dce`+`84f0ff4f`, exact callgrind): regex 1.006x, rust-json
   1.017x, pulldown-cmark 1.020x, blake3 1.025x, compression 1.034x,
   protobuf 1.054x, blind-sig 1.055x, html 1.076x; geomean ~1.036x
   (mean +3.98%, was +4.41% that morning) — `CONSTSINK_V` +
   sibling-fusion veto (html −513k), `ALIGNFT` (skip_jmp pad nops →
   one covering `b`, all 8 ~−870k), `EVICT_SPAN` (recovered a +38.5k
   Zopfli regression, nets −120k), `FPEEL`+`LCSLIVE` (blind-sig
   −340.6k), `RORFOLD_DIRECT` (regex −163k), `INLINE_RECSELF` (regex
   −233.9k), `XREDUCE`+`UREMCMP` (static −2.7k, held-out noise).
   Details: `history/2026-11-25-moveedge.md`. Earlier figures
   below.)
   2026-11-26 overnight (`0b81ce82`, `31759502`): aarch64
   `LoadP32`/`StoreP32` pair fusion extends the post-RA scan to
   `ULoad32`/`Store32` — blake3 `compress_in_place` +463k → +103k
   (whole program 47.77M → 47.41M, x1.017). loopvec `VPred::Pair`:
   same-stride same-direction stream pairs get the single-icmp
   `(alo-blo)+(L-1) >=u 2L-1` disjointness test (ring arithmetic,
   no wrap guards) — ~7 insts vs ~13; html −12k. Measured and
   rejected: `PLIRON_VFACTS` flip (gate-clean but protobuf +187k
   worse, blind-sig noise — rustc never marks the montgomery
   `cap*8` mul `nuw`); `PLIRON_VEC_REM=1` (LLVM-style 8B vector
   epilogue fires but nets nothing on html); `PLIRON_MEMFAST=0`
   (html +110k worse — the inline cascade beats the libcall).
   Remaining html-rewriter gap (+6.38M, x1.074): `token_produced`
   `into_bytes` refused by the inliner at cost 5101 vs t=1440 (per-
   chunk vtable-shim bounce +563k), exec-RA spill storms around
   calls, `ptr::swap` memmove cascade, aggregate slot-to-slot arg
   copies. Open env issue: `debuginfo` gate stanza needs user-run
   `DevToolsSecurity -enable` (lldb can't attach since the OrbStack
   restart).
   2026-11-27 montgomery deep-dive (blind-sig +1.07M, 63% of the
   program gap): the `add_mul_vvw` inner loops are at parity —
   11 vs 11 insts (`ldr x/mul/umulh/adds/cinc|adc/adds/str/subs/b`).
   The gap is per-outer-iteration and per-swap-element SmallVec
   header reloads: `ldr [z,#0x28]` (len) + `cmp len,5` (spilled) +
   ptr select run ~4x per outer iter (`z.data[i..n+i]` x2, `z.data[i]`,
   `z.data[n+i]`) and between every element of the inlined
   `swap_with_slice` ladder (smallvec lib.rs:509/755/784/1018 ≈
   +0.9M executed). CLIF: `v4538 = v0+8` (union/ptr field),
   `v4540 = v0+40` (len); block params merge the v0-derived inline
   base with the loaded heap ptr into one root, so stores through
   the merged root carry v0's taint bit and `clobbers` keeps the
   reloads. LLVM hoists them: `noalias` &mut means stores through
   non-v0-derived pointers can't write *v0 (the loaded heap ptr is
   not v0-based), and `inbounds`-GEP bounds the inline arm's stores
   to z[8..40), disjoint from len at +40 — neither fact reaches our
   `concrete`/`clobbers` (single (Root,i64) constant offsets, no
   root-sets, no inbounds extent). The fix is byte-precise
   provenance: root-set union params + bounded offset ranges
   (arm-disjoint check: inline arm [8,40) vs len 40) — the queued
   multi-day item, now with the concrete site mapped. Misc found
   on the way: the visible `udiv x,8` in the binary is folded by
   `divconst` when the divisor is an iconst at step time (svtest
   repro confirms; real montgomery's one `udiv` survives via a
   non-iconst divisor path, ~noise). `PLIRON_RA2_COLDSPLIT=1`
   measured on html: 92.42M x1.077 — regressed, exec unchanged,
   do not retry.
   2026-11-27 late: the blind-sig leaf-loop callees rustc's MIR
   inliner declined and ours scored out (`mac_digit` n=370/5 cold
   calls, `sub2` n=516/7, `div_rem_digit` n=512/8) inline once the
   `PLIRON_INLINE_WARMCALLS=3` warm-body bound spends the loop-bonus
   budget (`limit + limit*LOOP/4` = 960 at the defaults — the bound
   was `limit`, tuned when regex's `peek` at 387 warm ops had to stay
   out; regex does not regress now) and `PLIRON_XCGU_LEAF` 100->128
   copies `sub2` (108 MIR stmts, leaf-closeable) into its foreign
   CGUs. Exact callgrind, same dylib, old knobs vs new defaults:
   blind-sig x1.019 -> x1.015 (+0.60M -> +0.46M), rust-json x1.015
   -> x1.012 (LEAF alone carries it), html x1.074 -> x1.072, regex
   x0.996 -> x0.990. An unconditional lean rescore
   (`PLIRON_INLINE_LEANCOST=2`) reaches further on blind-sig
   (x1.014) but regresses json +0.78M by inlining `serialize_str`
   everywhere — left opt-in. `set_digit`/`div_rem_digit` at
   straight-line sites, `mac3`, `mul3` and the monty.rs header
   reloads are the remaining gap.
   2026-11-28 overnight: montgomery's +1.06M SmallVec residual
   closed to -64k (AHEAD of LLVM) in three steps: licm store arms
   intersect their root's dereferenceable extent (`inbounds`-analog
   clamp; `861e4ba7`), then `PLIRON_LICM_INNERPRESS=2`'s pressure
   gate was found to charge hoists whose results are not live across
   any inner loop — and finally deleted outright, since every `=2`
   candidate is a `notrap` load whose worst case is today's cost
   (`3c30c95d`, `15d1f025`). `lower.rs`'s `dyn_index` records NUW
   facts for `gep nuw` operands and `lcse_facts` folds
   `(x*2^k)>>k`/`(x*C)/C` -> x under nuw or a proven vmax bound.
   Bounds-check dedup in montgomery is genuinely blocked: the len
   operand is a block-param phi merging loads from two dispatch
   arms, unfixable without load PRE at joins (already exists —
   blocked by clobber proofs) or edge mutual exclusion (LLVM does
   not have it either; the one real montgomery case is `len` at
   byte 40 of the 48-byte union object, overlapping the inline arm
   in principle). blind-sig stands at ~x1.017, montgomery itself
   ahead. html x1.072 -> x1.068: `PLIRON_PADJUMP=2` (a jump over
   2+-instruction alignment pads; count-safe by construction,
   -164k html, -126k rust-json) and `PLIRON_SWITCH_PRETEST`
   (br_table padded with copies of the default target, indexed by
   the raw value — no subtraction, bytes above the highest case
   escape in `cmp; b.hs`; -166k html, regex flat, blind-sig +13k).
   `PLIRON_VECSLOTFWD` forwards vector stack-slot round-trips
   (serde_json NEON memchr splats), rust-json -39k. Correctness:
   an 11-hour rafuzz campaign (~13.9M seeds, 422 ra2 + 140 clif
   legs) found one real bug — MINCLUS cluster spans double-covered
   spill ranges, overlapping pieces of one vreg in a single spill
   bundle (baf2dbd3: cluster spans now cut out of coverage at
   creation). Negative results: the br_table double byte-load fix
   was shape-correct but worth only -17k html at +120k regex
   collateral and 617ms compile time — reverted; `PLIRON_XCGU_SLACK=4` lets copy
   closures overrun the CGU cap by 4 items (blind-sig +0.54M ->
   +0.49M, `b3e49c42`).
   (1.189x LLVM's executed instructions, then pulldown-cmark 1.156x,
   rust-json 1.130x, compression 1.113x, regex 1.100x, protobuf 1.075x,
   blake3 1.052x; exact callgrind counts 2026-11-17 after item 9 and
   `LDNARROW`). `asmvs` on html-rewriter: the gap is spread over many
   lines; by class, constants +18% of the sampled gap, explicit stack
   slots +27% (`slot-load`/`slot-store`), stack loads +13%, spills +15%.
   The hottest single line was a `Box<dyn Fn>` closure (selector
   compile, `*actual == local_name`) that saves ten callee-saved
   registers and allocates its frame before its early exit, every call:
   LLVM shrink-wraps. **Done (opt-in): `PLIRON_SHRINKWRAP=1`** existed
   since 2026-10-31 but crashed regex: the save block lost its saves at
   emission when EDGEHOIST retargeted the branch into it (a save block
   that is only regalloc moves and a jump), or when edge merging /
   bare-jump aliasing dropped or aliased it, while the epilogue still
   restored x19-x24 (`IntervalSet::canonicalize`; stanza `shrinkwrap`,
   which crashes without the fix). The CLIF live-range split now runs
   only where it can pay: a call with a value live across it (not a call
   followed by a return or a trap), an early exit that is not cold, and
   at most `PLIRON_SHRINKWRAP_MAXLIVEIN` (3) values live into the save
   block (each is a copy on the save path). Exact counts against the
   default: html-rewriter -608k (-0.60%), pulldown-cmark -112k (-0.21%),
   protobuf -45.7k (-0.07%), regex -38k (-0.08%), compression -1.3k,
   rust-json and blake3 equal, blind-sig within its noise; native
   kernels: `fib` -9.9% retired instructions (its base case returns
   before any save), `varint` -0.3%, the rest equal. All eight programs'
   outputs match. Ready to flip (aarch64 only; x86-64 does not implement
   it). Open: the constant and stack-slot classes; `try_from(isize)
   .unwrap_unchecked()` (memchr's `distance`) leaves `x >= 0 ? x : 0`
   selects because `LTUNDEF` materializes an undefined slice as 0, so the
   phi of the value and the undefined one does not fold (LLVM: undef).
   **2026-11-17, `PLIRON_XORCANCEL` on native** (default on everywhere,
   timed on wasm only): exact counts against `=0`: protobuf -24.3k,
   pulldown-cmark -13.0k, rust-json -6.9k, regex -2.8k, html-rewriter,
   compression and blake3 equal, blind-sig within its noise; native
   kernels `hmget` -6.2% and `hashmap` -3.0% retired instructions. No
   program worse: keep it on for native.
   **`PLIRON_UNDEFPHI=1` (opt-in, not ready)**: `pliron_clif_opt::undefphi`,
   run on the lowered function before the pipeline, takes the lowering's
   list of undefined zeros and solves `undef > one value > many` per
   block parameter; a parameter equal to one dominating value `v` (the
   undefined inputs choosing `v`) becomes `v`. It removes memchr's
   `x >= 0 ? x : 0` selects (14 -> 7 `csel` in a scratch `memchr` loop).
   Exact counts against the default: html-rewriter -228k, rust-json
   -32.9k, compression -9.6k; but regex +307k, pulldown-cmark +16k and
   blind-sig +26% (`montgomery`'s `add_mul_vvw`: bounds checks come back
   in the zip loop, `monty.rs:87` 2.8M -> 6.3M); native kernels: `sieve`
   -11.7% and `varint` -5.8% retired instructions but `strwork` +1.9%
   (its outer loop keeps two latches, so `looprot` bails). The zero a
   lowering picked for `undef` is sometimes the useful choice (a loop
   start, a known index); choosing `v` everywhere loses those. Next: pick
   per parameter (keep the zero where it is a loop-carried start, or
   where a compare against it folds), then re-measure. Two miscompiles of
   the first version were caught before any default use and have tests
   (`pliron-clif-opt/tests/undefphi.rs`): a value computed in the
   parameter's own block, and a loop header parameter treated as equal to
   the current iteration's value.
   **Per-join rules (same day):** loop headers' parameters and every
   parameter of a block inside a loop stay opaque (`_HDR=1`, `_LOOPS=1`
   restore them: the undefined zero there is a start value the
   induction-variable passes use; with it gone blind-sig's `montgomery`
   lost `ivptr`/`ivdown`/`postinc`), and so does a parameter whose value
   is stored, also through later joins (`_STORED=1`: a zero is the
   cheaper junk to store; regex's `MaybeInst::fill` +8.7%). Exact counts
   against the default: pulldown-cmark -95.7k (-0.18%), html-rewriter
   -69.1k (-0.07%), rust-json -0.6k, regex +0.8k (0.002%), the other four
   equal or within noise; native kernels: only `varint` changes, +0.2%
   retired instructions with shorter code (`sum_postcard` no longer saves
   a callee-saved register; its loop lost its alignment pad). memchr's
   select sits in a loop, so this version leaves it. Correctness:
   `xcorpus` std and wasm (A: off, B: on) find no mismatch attributable to
   the pass; with every rule on, std shows three `A against pipeline(B)`
   mismatches that the control (A against the pipeline of an equivalent
   copy of A) reproduces: the checker's sandbox leaves a `nonnull` call
   result unbacked and the pipeline's hoisted `notrap` load traps there.
   Still opt-in: html-rewriter's -228k came from in-loop joins.
   It stays off until `varint` (+3% cycles, a loop that lost its
   alignment pad) is shown placement-neutral: no benchmark may lose to
   win elsewhere.
   **Placement verdict (2026-11-17, `harness/placement.py`, 8 copies):
   not placement, stays opt-in.** The kernel that loses is
   `varint_postcard` (`sum_postcard`), not `varint`: +0.53% and +0.63%
   retired instructions per op in two runs, in every copy, against a
   base range of ±0.2%; `varint` itself is identical in every phase
   (its count moves -6.4..+3.5% with placement alone). Held-out exact:
   pulldown-cmark -95.7k and html-rewriter -69.2k real (no `nop` in
   either), the other six inside their noise. Cycles at load 45-90 are
   inside the ranges everywhere and owe a quiet-machine run
   (`history/2026-11-17-native-placement.md`).
   **`PLIRON_SLOTCONST` (default on since 2026-11-17):** the stack-slot class. A
   per-function count of explicit slot traffic over html-rewriter's
   15,352 functions (`clif-check codegen` on a recorded corpus,
   weighted by loop depth): explicit slots 254k against spills 410k, and
   in the hot functions (`ExecutionCtx`, `SelectorMatchingVm`, the
   selector `Stack`) spills dominate (8.6k/9.4k/5.2k against 0.3k/
   0.2k/0.7k explicit). The largest explicit pattern in a hot function:
   stdarch builds a NEON zero in memory, eight `strb wzr` and an `ldr d`
   per hashbrown group probe. The step `slotconst` (before `loadfwd`)
   turns a slot load of bytes that same-block constant stores wrote into
   the constant. Weighted stack traffic -3.7% on that corpus; exact
   counts: html-rewriter -25.9k, compression -2.0k, protobuf -1.7k,
   rust-json -0.9k, the rest equal or within noise; native kernels
   unchanged. Corpus replays with `--check` (std, clcg every 4th, the dsa
   corpus every 8th): identical verdicts; 26/122/44 functions change.
   Tests `pliron-clif-opt/tests/slotconst.rs` (a byte-order bug fails
   them). Next for this class: the spills in those hot functions.
   **Spills, first look (no fix yet):** the static loop-depth weights
   mislead. `exec_hereditary_jumps_with_attrs` (`SelectorMatchingVm`,
   9.4k weighted) spills values live across the `dyn Fn` matcher calls
   (`blr`) in its loops beyond the ten callee-saved registers (regalloc2:
   fixed-register conflicts at every call); LLVM spills there too (20
   stack accesses to our 42 on the paired lines), and the function has
   a handful of samples. By samples, spill loads and stores are 84 of
   html-rewriter's 561-sample gap, spread over 518 source lines, none
   above 6: foldhash's `write_num` inlined into `Stack::build_state`
   (hasher state reloaded on a loop back edge, 10), encoding_rs
   `lib.rs:3104-3107` (11), `local_name.rs:35` (5). In `build_state`
   regalloc2 evicts and splits function-wide values (entry to exit,
   depth 0) repeatedly at one program point while loop values compete
   for registers; next: why those long ranges are not split around the
   loop once (`PLIRON_RA_EXPLAIN=11build_stateCshc`; note the substring
   must be contiguous in the mangled name).
   **`build_state` answered (2026-11-17), no regalloc2 change:** the
   function-long ranges are not loop values. They are four depth-0
   values defined at entry and used at exit (a zero constant, the
   stack's length, two field addresses), live across the depth-0 calls
   between: `progpoint139-post` is the clobber point of a `bl`, so every
   piece regalloc2 splits off restarts at that call and conflicts again
   until the minimal-bundle fallback; there is no loop for a split-
   around-loop to isolate (the existing depth hoist and `LOOPSPLIT` do
   not apply). The zero constant was a missed fold: foldhash's `u128`
   sponge starts at `iconcat 0, 0` and `0 | (x << n)` stayed an `orr`
   with a zero register; `PLIRON_I128ID=1` (opt-in, step `i128id`
   before the egraph, tests `pliron-clif-opt/tests/i128id.rs`) folds
   128-bit identities with `iconcat` constants, but exact counts are
   unchanged within noise on all eight programs (html-rewriter -25,
   others within +-600). `PLIRON_RA2_REMATW=1` (halve the spill weight
   of rematerializable bundles, existing opt-in) is mixed: pulldown-cmark
   -199k, rust-protobuf +299k, html-rewriter +67k, compression +41k.
   `build_state` itself is small at runtime (about 35 samples ours,
   19 LLVM's; spills 8 of ours): its excess is the inlined hash code
   (38 ALU and 15 constant instructions on the paired lines against 7
   and 4), not the allocator. Spills stay diffuse; no cheap regalloc2
   lever found.
   **The inlined foldhash code (2026-11-17): `PLIRON_WIDE128=1`
   (opt-in).** The 128-bit operations stayed wide through the whole
   pipeline: `(a as u128 * b as u128)` as an `i128` multiply of
   `uextend`s, `(p >> 64) as u64` as `isplit` / `iconcat hi, 0` /
   `ireduce`, the sponge `s | (x << len)` with `len & 127` unfolded, all
   opaque to the egraph. `pliron_clif_opt::wide128` (steps `wide128`
   before the first egraph and `wide128b` before `egraph2`, where the
   loop-carried `sponge_len` has become constant) rewrites them on word
   halves: `uextend.i128` as `iconcat x, 0`, shifts by 0 and 64, bitwise
   ops per half, `ireduce`/`isplit` of an `iconcat`, and the multiply as
   `imul` + `umulhi` where `umulhi.i64` is one instruction
   (`Target::mulhi64`: not on wasm32, which keeps `__multi3`).
   `build_state`: 268 -> 196 aarch64 instructions, stack accesses
   37 -> 29 (`clif-check codegen`); `PLIRON_I128ID` adds nothing on top.
   Tests `pliron-clif-opt/tests/wide128.rs` (swapping a shift's halves
   fails them). Corpus replays with `--check` (std, html, clcg every 2nd,
   dsa every 4th, wasm-bench): identical verdicts; 102/25/54/123
   functions change, all smaller. Exact counts against the default:
   html-rewriter -371.0k (-0.37%), regex -172, protobuf -576, rust-json
   +474, compression and blake3 equal, blind-sig within its noise, but
   pulldown-cmark +23.3k (+0.045%): `parse_block` +29.8k with 43 fewer
   static instructions (25 fewer alignment `nop`s, 10 fewer loads), a
   layout and allocation shift rather than worse code, not yet
   explained. wasm kernel module: 1 byte smaller (`__multi3`, and
   `format_shortest_opt` reordered), no timed kernel changes. Stays
   opt-in until pulldown-cmark is understood (no benchmark loses).
   **Placement verdict (2026-11-17, `harness/placement.py`, 8 copies):
   pulldown-cmark's loss is real code, not placement; stays opt-in.**
   +23.3k at copy 0 is `nop` -8.6k and non-`nop` +31.9k, the same
   +31.8k in every copy (base non-`nop` spread 2.4k, total range
   ±0.47%), all in `FirstPass::parse_block`: load +52.9k, store -7.0k,
   other -14.1k. The fewer pads are real but the function executes 53k
   more loads, an allocation shift (rechecked after the regalloc merges
   of the same day: non-`nop` +31.8k, unchanged; the `nop` part is now
   +7.9k at copy 0, placement going the other way). html-rewriter -377.5k non-`nop`
   (-0.37%, real); no native kernel leaves its placement range;
   cycles inside the ranges (load 10-90, a quiet run is owed). It can
   flip once `parse_block`'s loads are gone: a regalloc question
   (`history/2026-11-17-native-placement.md`).
   **Cause, and the use gate (2026-11-17 evening).** The pre-pipeline
   CLIF has no `i128`. `bcheck` later builds a widening overflow test
   (`uextend.i128`, `imul.i128`, `iadd.i128`, `icmp`). `wide128b` split
   the multiply into `imul`+`umulhi` and left the add wide, so the high
   half stayed live: `clif-check codegen` on that one function went
   5,115 -> 5,093 instructions but weighted spills 10,711 -> 12,398.
   Region splitting (`PLIRON_RA2_REGION=1` `PLIRON_RA2_SPILLHOIST=1` as
   the base) cut the dynamic loss to non-`nop` +17.6k, still all in
   `parse_block` (load +19.3k). The pass now rewrites a producer only
   when every use is a half-consuming fold (`ireduce`, `isplit`, a 0/64
   shift, bitwise, `imul`), which keeps foldhash's `lo ^ hi` and the
   sponge and leaves the overflow add whole. With that gate, `parse_block`'s
   allocated code matches the default (5,115 instructions, weighted
   spills 10,711).    **Flipped default-on 2026-11-18** after the use gate plus
   `PLIRON_WIDE128_FNMAX` (default 512): skip bodies bigger than that
   (montgomery ~1.7k CLIF insts; two uextend rewrites there cascaded to
   +2.9% blind-sig). Callgrind non-nop: html −0.043%, blind-sig −0.12%,
   pulldown/blake3/json/protobuf flat, regex/compression +0.000%. Also
   `hi_uses_light` / `uextend_ok` so a heavy-hi `imul` is not split even
   in a small function. `=0` off. Test `imul_feeding_iadd_stays`,
   `imul_heavy_isplit_stays`.

10. **`strwork` +3..4.5% on wasm, dragon's `format_exact`** (looked at
   2026-11-17, not fixed). `cpuprof.sh`: `format_exact` 47.3% of ours
   (22.0k samples, `mul_pow2` inlined into it) against LLVM's 35.5% +
   7.4% `mul_pow2` (18.9k); everything else in the kernel is as fast or
   faster than LLVM's. Our `format_exact` is 9,137 bytes (LLVM 5,081),
   `mul_pow10` 10,056 (LLVM 1,309, called twice per call, cheap in the
   profile). A driver over the internals (`#![feature(num_internals,
   core_private_bignum, flt2dec)]`, `$TMPDIR/bigdrv`): `dragon::format_exact`
   1.04x LLVM, `Big32x40` compare loop 1.67x, `sub`+`add` 1.61x,
   `mul_small`/`mul_pow2` 0.95x. In TurboFan the compare loop's equal path
   is the same 7-8 instructions per limb on both sides (both unroll it
   4x); what differs is around it: our standalone `add`/`sub` are 596/586
   bytes (LLVM 358/331) because `PLIRON_PUNROLL_COUNTED_WASM` unrolls
   their limb loop 4 wide, so V8 (500-byte inline limit) calls them where
   it inlines LLVM's. Rolled (`PLIRON_PUNROLL_COUNTED_WASM_FNMIN=100`,
   opt-in: not in functions under 100 instructions) the `sub`+`add` loop
   is 0.94x LLVM, but `format_exact` itself does not change (its bignum
   ops are inlined at the IR level and it is past `_FNMAX`), so `strwork`
   does not move (+2.9% / +3.3%, overlapping ranges), and the rule costs
   `sieve` (-11.1% -> -3.7% against LLVM: `vec![x; n]`'s fill loop sits
   in a small function too). Open: the extra 4k bytes and the per-call
   overhead inside `format_exact` (Ordering materialized as `gt - lt`
   with a dead `gt + 2 == lt` test on each compare's exit, a duplicate
   loop-carried pointer param, `& 255` on every carry), and telling a
   short-loop callee from a long-loop one before skipping the unroll.
   **The three per-call costs, 2026-11-17:** (1) the dead test is
   `icmp eq (isub gt, lt), -2` (`ControlFlow::Continue`'s niche) until
   the egraph rewrites it to `iadd gt, 2 == lt`; `vrp2` sees the first
   form but `ranges::decide` only compared unsigned intervals, and
   `gt - lt` is signed [-1, 1], unsigned everything. `PLIRON_VRP_SIGNEDEQ`
   (default on since 2026-11-17; native exact counts: blind-sig -44.2k,
   -0.13%, the other seven unchanged) lets disjoint signed intervals decide: the wasm kernel module
   changes in `format_exact` (-92 B), `format_shortest` (-42) and
   `Big32x40::cmp` (-23) only; std corpus 1 function, wasm-dsa 144
   (-763 instructions); bignum compare driver 1.69x -> 1.54x LLVM (load
   27), `strwork` +3.3% -> +2.0% (ranges overlap). `cmp3` is not the
   step: the shape is a test against a constant outside the range, not a
   three-way compare. (2) the duplicate pointer param appears after the
   last `sameargs` (the late egraph/GVN make two params equal); a
   `sameargs` after `dgvn3` merges it but grows code elsewhere (std
   corpus +502 instructions over 151 functions, kernels change in
   `parse_only`, `sortw`, `contains_rng`): not landed. (3) `& 255`:
   `PLIRON_WASM_MASKELIM`'s fixpoint read a loop header's parameter as 32
   bits when its back-edge argument (`or` of two compares) came later in
   the body, so the carry kept its mask; operators now start at 0 bits
   (`PLIRON_WASM_MASKELIM_OPT=0` the old fixpoint, stanza
   `maskelimloop`): `big_sub` 5 -> 0 masks, kernel module -75 B over six
   flt2dec/fmt functions, `strwork` within noise. What is left is the
   loop shape: `Iterator::cmp_by` over two `Rev` iterators tests both
   ends every limb (two pointer IVs of equal length), where LLVM keeps
   one index.
   **Done (default on, 2026-11-19): sibling calls and write-only
   slots.** html-rewriter's binary had 276 `b <function>` tails against
   LLVM's 845; lol_html's state transitions (`return Self::state(..)`)
   each paid a frame, an LR save and a return. Step `sibcall`
   (`PLIRON_SIBCALL`) turns `call; return` into `return_call` on the
   platform ABIs when no slot address can reach the callee: 935 tails.
   `PLIRON_DEADSLOT_WRITEONLY` drops the stores into slots nothing reads
   (memchr's needle splat in `data_state`). Together, exact counts
   non-`nop`: html-rewriter -0.74%, pulldown-cmark -0.56%, protobuf
   -0.41%, json -0.25%, regex -0.15%, the rest equal. A drop-glue
   threshold floor (`PLIRON_INLINE_GLUET=90`) adds html-rewriter -0.84%
   but costs compression +1.25%, regex +0.35%: opt-in
   (`history/2026-11-19-sibcall.md`).
   **Done (default on, 2026-11-20): edge moves by min-cut relabelling.**
   Edge moves are the largest excess over LLVM on six programs
   (`regalloc.md` "Move kinds"). `PLIRON_RA2_POTTS=1` relabels each
   value's register block by block after allocation (α-expansion,
   Pareto steps only): blind-sig -0.18%, html-rewriter -0.10%, protobuf
   -0.08%, regex -0.02%, nothing worse. Compression's edge moves are a
   placement problem (loop increments computed before a conditional
   back edge), next (`history/2026-11-19-ra-flow.md`).
   **Done (default on, 2026-11-20): copies and the latch fold.**
   `PLIRON_RA2_POTTS_COPY` turns register copies into identities after
   allocation (call arguments whose detach copy lost its reason), and
   `PLIRON_LATCHSPEC_LIVE` stops `latchspec` folding a latch whose old
   values stay live on the other path (compression's placement case).
   Together: pulldown-cmark -0.78%, compression -0.57%, protobuf -0.22%,
   html-rewriter -0.13%, regex -0.09%, nothing worse.
   **Done (default on, 2026-11-20): pieces and copy pairs in one energy.**
   `PLIRON_RA2_POTTS_PIECES` lets the relabelling move a value's partial
   block pieces and prices register copies inside them: protobuf -0.45%,
   html-rewriter -0.43%, regex -0.23%, json -0.22%, pulldown -0.19%,
   blind-sig -0.09%, compression -0.08%, nothing worse. What is left of
   the move excess is mostly not an allocation choice (call arguments
   kept across calls, loop-invariant header parameters;
   `history/2026-11-19-ra-flow.md`).
   **Done (default on, 2026-11-20): floats across calls, enum temps.**
   `PLIRON_A64_HALFCLOB` keeps `f32`/`f64` in `d8`-`d15` across calls
   (compression -0.12%); `PLIRON_SLOTCOMB` forwards a load of a stack
   temp built by at most two narrower stores (brotli's
   `Union1::shortcut`: compression -0.56%, nothing worse). **Done (default on, 2026-11-20): `PLIRON_IVSR=2`**
   carries brotli's `nodes[i + 1]` address as a pointer IV where register
   allocation says it pays: the backend compiles the function with and
   without it and keeps the cheaper (frequency-weighted, once-per-call part
   not larger). With `PLIRON_BUMPHOIST_INLOOP`: compression -1.17%,
   blind-sig -0.10%, pulldown -0.04%, none worse
   (`history/2026-11-20-ivsr.md`). **Known fragility (2026-11-25):** the
   frequency-weighted comparison is near-degenerate — a ~0.3% cost
   perturbation elsewhere (e.g. `PLIRON_RA2_EVICT` moving moves off hot
   edges) flips `ivsr::pick`'s choice on a hot function and surfaces as a
   regression attributed to the unrelated change (EVICT's compression
   +0.10% — resolved 2026-11-26 by `PLIRON_RA2_EVICT_SPAN`: the edges
   whose evictions caused it were cold beside a squatting vreg's hot
   span, a real allocation defect, not only the ivsr flip). When an A/B
   shows a single-program regression from an unrelated change, re-run with
   `PLIRON_IVSR=0` before blaming the mechanism; long-term the pick wants
   a margin/tie-break so near-equal candidates stop oscillating.
   **Done (default on, 2026-11-20): `PLIRON_BRTHREAD`** threads edges
   into a bare `brif` the edge decides: lol_html's `tag_is_one_of!` over
   an enum re-tested the variant per constant. html-rewriter -0.32%,
   protobuf -0.13%, json -0.06%, pulldown -0.03%, none worse.
   **Done (default on, 2026-11-20): multi-latch rotation and the split
   budget.** `PLIRON_LOOPROT_MULTI=4` copies a loop's exit test into each
   of its latches (lol_html's tag-name hash: 164.8M -> 146.1M on a
   microbench, LLVM 147.0M); `PLIRON_RA2_MAXSPLITS=4` lets regalloc2
   split a value twice more before reloading it at every use. Together:
   html -0.62%, compression -0.39%, json -0.11%, blake3 -0.11%, protobuf
   -0.06%, pulldown -0.05%, regex -0.003%.
   **Done (default on, 2026-11-20): `PLIRON_PARTINLINE`** copies a kept
   callee's entry guard (enum drop glue) to its call sites: regex -0.10%,
   html -0.045%, blind-sig -0.03%, none worse.
   **Done (default on, 2026-11-21): `PLIRON_MERGETHREAD`** threads edges
   through a small storing merge every edge decides with a constant
   (`Option<u8>` consumed then matched): json -0.21%, html -0.047%, none
   worse.
   **Done (default on, 2026-11-21): `PLIRON_MEMCPYOPT_SRCFWD`**: a stack
   temporary only a copy of a `noalias` param writes reads the param
   (`LimitedVec::push`'s by-value item, `Vec::extend_with`): html -0.354%,
   compression -0.174%, the rest within noise. Open: lol_html's
   `exec_without_attrs` keeps its 144-byte copy because `ctx` reaches
   cross-CGU `RawVec::grow_one` (not known nocapture).
   **Done (default on, 2026-11-21): `PLIRON_PARTINLINE_WIDE`**: drop glue
   guards that decode a niche or sit behind the jumps inlining leaves
   (`Cow` drops): pulldown -0.089%, html -0.079%, protobuf -0.032%.
   **Done (default 2026-11-22): `PLIRON_INLINE_WARMCALLW=3`**: no inline
   call charge for the cold calls of a normal-path leaf that fits the base
   limit (`Vec::extend_trusted` into `from_iter`): html -0.179%, pulldown
   -0.030%. Open: under `=2` pulldown is -2.24% (`scan_containers` into
   `parse_block`, a call LLVM keeps), so our call there costs far more
   than LLVM's.
   **Done (default on, 2026-11-22): `PLIRON_TMPARAM_DEDUP`**: merged tails
   take one param per distinct operand (`finish_tag_name`'s seven copies
   of the `sret` pointer): html -0.160%, pulldown -0.077%, regex -0.064%.
11. **Native: pulldown-cmark 1.153x, cross-CGU inlining of its
   scanners** (partially fixed 2026-11-18: `PLIRON_XCGU_LEAF=100` +
   `PLIRON_XCGU_LASTCALL=20` default-on; scanners still past plain
   `SIZE=50` but leaf-copyable). Exact counts
   (`irdiff.py`, callgrind with `--dump-instr=yes` for per-instruction
   counts): 52.27M against LLVM's 45.33M. The line table's top entry,
   `slice/iter/macros.rs:180` (+2.4M, `escape_html_scalar`'s `position`),
   is attribution only: the function is 8.30M on our side and 8.33M on
   LLVM's (we copy inline where LLVM calls `memcpy`). Samples blame
   spills at `scalar_iterate_special_bytes`' `lut` test, but the stores
   sit after a branch and LLVM shows the same skid; that function equals
   LLVM's `parse_line` that inlines it (5.44M vs 5.47M). What is real:
   `scan_closing_code_fence` (50k calls, 31 instructions a call),
   `scan_code_fence`, `scan_nextline`, `scan_list_marker` stay calls from
   `parse_block` because they live in another CGU (remark `external (no
   body in this CGU)`) and are past the native `xcgu` copy limit of 50
   (`tcx.size_estimate` 55-145). LLVM's thin-local LTO inlines them.
   `PLIRON_XCGU_SIZE=200`: pulldown-cmark -1.9%, html-rewriter -0.6%,
   regex -0.3%, but rust-protobuf +1.8% (its `Vec` growth and `merge`
   paths copied and inlined) and rust-json +1.1%; `=100`: pulldown -1.6%,
   json -1.0%, protobuf +1.7%, regex +0.4%. `PLIRON_XCGU_LEAF=200`
   (opt-in, `src/xcgu.rs`: leaf callees only, transitively through small
   leaves, cold calls and intrinsics): json -1.7%, html-rewriter -0.8%,
   pulldown -0.3%, protobuf +3.3%, regex +0.5%. An allocator-free filter
   made pulldown worse. **Why the bigger limit cost rust-protobuf**
   (2026-11-17): not the inlining of the `merge_field` copy (refusing
   the free inline of big copies made both programs worse: protobuf
   69.0-69.6M, pulldown 51.6-53.9M). At 100, `grow_amortized` becomes
   copyable, so `dep_promoted` makes its `#[cold]` dep `finish_grow`
   hidden-external. At home `finish_grow` had one caller and inlined into
   it for free; promoted, it is no longer `Local`, the inliner prices it
   as a cold callee (cost 1,708 against t=500) and it stays a call, the
   now 198-op `grow_amortized` inlines into `do_reserve_and_handle`, and
   each of 132k vector growths takes one more call with the `Result`
   returned through memory (+1.7M in `raw_vec/mod.rs`, +0.6M in
   `result.rs`). `PLIRON_XCGU_LASTCALL=<size>` (opt-in, `src/xcgu.rs`): a
   dep over `<size>` that exactly one function of the crate references
   is not promoted, and the copies that need it are not made. Size 1 also
   keeps `do_reserve_and_handle` (size 7, one user in pulldown's crate)
   and loses pulldown +2.7%; 20 keeps `finish_grow` (68),
   `decode_varint_slow`, `LazyStorage::get_or_init_slow` and a few cold
   parsers. Exact counts against the default (main `8372c77e`):

   | program | LASTCALL=20 | +SIZE=100 | +SIZE=200 |
   |---|---|---|---|
   | rust-protobuf | 0.00% | -0.73% | -0.48% |
   | pulldown-cmark | 0.00% | -1.55% | -2.07% |
   | rust-json | 0.00% | -1.20% | +0.99% |
   | rust-html-rewriter | +0.36% | -0.23% | -0.23% |
   | regex | 0.00% | +0.35% | -0.35% |
   | rust-compression | 0.00% | +0.23% | +0.14% |
   | blind-sig | -0.26% | +0.22% | +0.09% |
   | blake3-scalar | 0.00% | 0.00% | 0.00% |

   No column is clean, so nothing flips. What is left at 100 is not a
   copy rule's business but the inliner's in the hot function: regex's
   `Fsm::cached_state` +209k (its callees arrive as copies with fewer
   inlines of their own, `StateMap::get_ptr` 1,701 -> 293 ops, and
   `drop_glue::<State>` now hits `fanin`), rust-compression's
   `BrotliHistogramCombine` +113k against -21k for the
   `HistogramSelfAddHistogram` it now inlines, blind-sig's
   `SmallVec::try_reserve` +120k against `try_grow` -115k.
   **The three losses, traced (2026-11-17, inliner trace and remarks,
   default against 100 + `LASTCALL=20`)** have three causes:
   (1) regex: a copy in the CGU adds callers to the CGU's own callees.
   `HashMap<State, u32>::insert` arrives in the CGU of `cached_state`, so
   `hash_one` has two callers there, loses the single-caller inline into
   `HashMap::get` and `StateMap::get_ptr` calls it (`get_ptr` 1,701 ->
   293 ops); `drop_glue::<State>` goes from 2 callers to 19 and hits
   `fanin`. (2) blind-sig: bottom-up order. A copied `from_iter` first
   inlines its copied `SmallVec::extend` (57 -> 974 ops) and then stays
   a call in `clone`, `add`, `div_rem`; `Cloned::fold`, `index_mut` and
   `clone` show up as calls (+93k, +18k, +27k). (3) rust-compression:
   regalloc2, not the inliner. `best_idx1`/`best_idx2` are live through
   the whole function; with `HistogramSelfAddHistogram` inlined (a
   single-caller copy) their bundles fall to minimal splits
   (`PLIRON_RA_EXPLAIN`) and the pair-filter loop (`cluster.rs:203-204`)
   gets `mov x0, x11` and `mov x0, x24` before its compares: two
   instructions an iteration, +84.5k of the +124k. Two default-off knobs
   for the first two: `PLIRON_INLINE_XCGU_SOLO=1` (calls in copies,
   `State::xcgu_made`, do not count for the single-caller and `fanin`
   rules) and `PLIRON_INLINE_XCGU_LATE=1` (the first inline round leaves
   copies as they arrived; the copies still called go to the second
   round). Exact counts at 100 + `LASTCALL=20` against the default:

   | program | +SOLO | +LATE | `LEAF=100`+`LASTCALL=20` |
   |---|---|---|---|
   | rust-protobuf | -0.40% | -0.76% | -0.03% |
   | pulldown-cmark | +0.87% | +6.9% | -0.58% |
   | regex | -0.07% | +0.34% | -0.08% |
   | blind-sig | +0.64% | +0.07% | +0.11% |
   | rust-compression | +1.67% | +1.37% | +0.23% |
   | rust-json | | | -1.30% |
   | rust-html-rewriter | | | -0.36% |

   (SOLO counting this CGU's non-owner mono items as copies too gave
   regex -0.36%, pulldown +0.86%, compression +1.94%.) Neither is a
   fix: each repairs its own program and costs pulldown-cmark, whose
   gain needs copies that inline their own callees before going into
   `parse_block`. No flip candidate, so the native kernels were not
   timed. The compression loss is in every variant that copies
   `HistogramSelfAddHistogram`; its fix is regalloc2's split placement
   (split around the loop, not at every use), a separate item.
   **Answered (2026-11-17): `PLIRON_RA2_REGION=1`** (min-cut region
   split, `vendor/regalloc2/PLIRON_PATCH.md`). With the copy limit on,
   compression 44,196,946 -> 42,740,891 and
   `BrotliHistogramCombine<HistogramLiteral>` 1,914,946 -> 1,777,062: the
   copy change costs +12k with the region split instead of +101k, so it
   can be retimed on top of it. Small, real,
   per call in `scan_closing_code_fence`: a peeled first iteration in
   each `scan_ch_repeat` and two compares where LLVM's `subs` serves a
   bounds check and an emptiness test. **Flipped default-on with
   `PLIRON_RA2_SPILLHOIST` on 2026-11-18** after spillhoist stopped
   deleting `SRCVREG`-labelled block-parameter edge stores (smoke
   `neonpair` checker). **Retimed and flipped 2026-11-18:** plain
   `SIZE=100`+`LASTCALL=20` still not clean under REGION (protobuf
   +1.18% non-nop; SOLO/LATE still cost pulldown). `LEAF=100`+`LASTCALL=20`
   is: callgrind non-nop pulldown −0.40%, json −1.23%, html −0.42%,
   regex −0.08%, protobuf −0.07%, blind-sig −0.02%, blake3 flat,
   compression +0.03% (same +12k Histogram residual). Without LASTCALL,
   LEAF=100 alone costs protobuf +3.2%. Defaults in `DEFAULT_VALUES`;
   `=0` off each. Open: raise plain `SIZE` without the protobuf path,
   peel the scanner first iteration, SOLO/LATE refinements.
   flt2dec/fmt functions, `strwork` within noise. What was left is the
   loop shape: `Iterator::cmp_by` over two `Rev` iterators carries two
   pointer IVs of equal length. (Correction: on wasm `REVCMP` already
   leaves one end test; the earlier "both ends every limb" came from a
   `clif-check` run without the facts header. Native, where `REVCMP` is
   off, kept both tests, a third param with `b`'s previous value and a
   `select` on `b`'s step.) **`PLIRON_IVMERGE=1`** (opt-in, 2026-11-17,
   `pliron-clif-opt/src/ivmerge.rs`) drops the second IV late (after
   `retest`): params `q = p + D` proven by joint induction (linear forms,
   edge-decided `select`s resolved) are rewritten onto `p`, and `q`'s end
   test becomes `p`'s and folds. Native `big_cmp` loop 23 -> 15
   instructions (`ldr w, [a, b - a]`, one test). Measured: native exact
   counts against the tree with `VRP_SIGNEDEQ` on, pulldown-cmark
   -354.8k (-0.68%), rust-compression -112.5k (-0.25%), regex -4.2k,
   blind-sig -3.7k, the rest within 0.001% (allocator/hash noise); a
   first version lost html-rewriter +41.9k and blind-sig +36.5k because
   an aarch64 pointer stepped by a post-indexed `[p], #1` access saves
   nothing when dropped (now `Target::post_index`, and a tie then
   loses). wasm kernel module 161,468 -> 159,537 B over 30 functions
   (on wasm `ivrefold` keeps pointer params, so many `p + K` field
   pointers carried around loops collapse onto one base); timings with
   `--layouts=5 --perturb=4`: geomean 0.889 -> 0.884, `parse_only`
   -5.1% -> -11.3%, `sortw` +1.0% -> -0.9%, `hashmap` -2.1% -> -2.6%,
   `strwork` +2.7% -> +1.3%, no kernel outside its perturbed range.
   Corpora (`--check`, `PLIRON_VERIFY=full`): all clean; instructions
   std -36, clcg -27, wasm-bench -846, wasm-dsa -56,399 (-0.7%, 7,215
   functions). Step time 0.8% of the pipeline on wasm-bench, 0.1% on
   std. Not done: dsa timing (tree broken), native kernels, x64.

12. **`PLIRON_INLINE_GLUET` narrowed to death — the floor is the wrong
   lever** (opened 2026-11-19, `history/2026-11-19-sibcall.md`;
   investigated 2026-11-25, `history/2026-11-25-spill-dig.md`). The
   drop-glue threshold floor at 90 is html-rewriter -0.84%, protobuf
   -0.34%, pulldown-cmark -0.31%, json -0.14%, but compression +1.25%
   and regex +0.35% (non-`nop` exact counts). Narrowing tried: a floor
   only where an arg is (a gep of) a local alloca still cost compression
   +2.1% instr (846→251 sites; the drop args there are locals too),
   and a floor only for leaf glue (`ncalls<=1`, the shape LLVM keeps
   inlining to `__rust_dealloc`) the same: +1.18M exact instructions,
   `ProcessCommandsInternal` +649k — partial inlining is strictly worse
   than none, since temps escaping through surviving calls still pin.
   Even forced full inlining (`GLUET=300 DUPCOST=0 GROWTH=100000`:
   pop_up_to ends with 7 direct `__rust_dealloc` like LLVM's 8 and no
   glue calls) loses +0.8% instr on html — the drop temps stay pinned
   by the sret→memcpy→drop chain (`accesses: out of range / self-copy`,
   block-arg flow in the sroa census), so removing the call doesn't
   dissolve them. LLVM's win is end-to-end temp dissolution
   (sret promote + sroa + glue inlining iterate), not the calls.
   Left open: generalize `memcpyopt::run_srcfwd` from temp-from-param to
   temp-from-alloca forwarding of consuming-drop args, or teach sroa the
   `out of range / self-copy` and flow shapes the drop temps hit.

Opt-ins waiting only on a quiet-machine kernel timing (a detached batch
times them; flip each that keeps every kernel): `PLIRON_WASM_PEEP_SIMD`,
`PLIRON_WASM_BRTAB_SHARE`, `PLIRON_WCOAL_EDGE`,
`PLIRON_MEMCPYOPT_SIBARMS`, `PLIRON_WASM_ONEEXIT`, `PLIRON_WASM_MASKELIM`.
Blocked on V8 code placement (being investigated): `PLIRON_WASM_NOREALIGN`.

### Next: wasm code size and robustness (queued 2026-11-16 evening)

From the `Compiler::compile` investigation
(`history/2026-11-16-wasm-night.md`, "Evening"). Each item is sized
for one agent; take them as agents free up. The single-crate loop is
the fast way to measure all of them: build only `mimas-compile` from
`~/code/dsa/host` through the backend (it reproduces the whole-program
function sizes, and rerunning the one crate's rustc command takes 9 s;
recipe in `$TMPDIR/mcomp/NOTES.md`, script `bin/run.sh TAG K=V..`),
then a whole dsa build and `bench.mjs` for the result cross-check.

- **N1. The wasm loop-site inline bonus.** In small (wasm) mode a call
  in a loop gets 3x the 512-op limit (`t=1536`, `PLIRON_INLINE_HOT`).
  It pastes SipHash `write_str` (930 ops) and `IndexMap::insert_full`
  (472) four times each into `Compiler::compile::export`, where LLVM
  calls them: 24 KB against LLVM's 7 KB; `PLIRON_INLINE_HOT=1` gives
  18 KB, and it carried 58% of the ops inlined into `compile`. The
  bonus exists for hashbrown's `hash_one` in probe loops (the hmget and
  hashmap kernels). Find a rule that keeps those and stops the rest
  (callee in a loop of the *callee's own* hot path, a cap per callee
  per caller, or the bonus only for callees below some size), measure
  the kernels (`bench/wasm/run.mjs`, no kernel may lose: user rule) and
  the dsa module (size and the 14 like-for-like rows).
  **2026-11-17, on main with single-caller inlining:** the `export`
  case is gone: no `write_str`/`insert_full` copies, one bonus
  `hash_one`; `export` is 18,376 B with the bonus and 18,301 B without
  (`mimas_compile` alone, crate 1,482,364 B; `PLIRON_INLINE_HOT=1`
  1,466,697 B, `=2` 1,488,188 B). Accepts that need the bonus (cost
  above 512): 18 on kernels+std (`hash_one` 2x in `hashmap::run`, 1x in
  `hmget::run`/`setup`; `Big32x40::cmp` 4x in `format_exact`, which
  `strwork` runs; quicksort `partition`), 1,398 on dsa (1.1 M ops, mostly
  `hash_one` again, up to 9 copies in one caller). Opt-in
  `PLIRON_INLINE_HOTCAP=k` caps the bonus copies of one callee per
  caller, `PLIRON_INLINE_HOTCAP_MIN=c` only for callees costing more
  than `c`. Without the floor the cap loses kernels (cap 2: `strwork`
  +1.4 points; cap 1: `hashmap` +1.5, quiet machine). `HOTCAP=2
  HOTCAP_MIN=600` leaves the kernel module byte-identical, takes 0.46%
  off `mimas_compile` and 9.1% of the dsa bonus ops by the trace; the
  dsa module size and rows are not measured yet (dsa HEAD 8e943d64 did
  not build: its `mimas` submodule was behind).
- **N2. waffle's handling of an irreducible CFG.** One irreducible edge
  pair turned 4,752 waffle instructions into 123,047 wasm instructions:
  the `Reducifier`'s max-SSA conversion keeps every cut block's
  parameter even when all predecessors pass the same value
  (`vendor/waffle/src/passes/maxssa.rs`, the `is_cut_block` exception),
  and `stackify.rs::do_branch_select` gives every `br_table` entry its
  own edge block (520 of 915 were byte-identical repeats; a 35-entry
  table had 35 distinct depths where LLVM's 93-entry table has 4).
  Two fixes, each a `PLIRON:` patch with a `PLIRON_PATCH.md` entry:
  share one edge block per distinct (target, arguments) and branch
  straight to the target when there are no arguments; apply the
  all-same alias rule at cut blocks where it is sound (work out when
  that is: the cut exists to give the loop one entry). Measure on a
  function that still reaches waffle irreducible (force one with
  `PLIRON_REDUCIBLE=0` on `mimas-compile`) and module-wide: 98 dsa
  functions had edge-copy runs of 32+ copies (878 KB) before
  `f4cf460`; count again after it. `peepdiff` and the gate's wasm leg
  check the output.
  **Done 2026-11-16 (three `vendor/waffle` patches, `PLIRON_PATCH.md`).**
  dsa at `fad51e94`, against main's defaults (34,293,484 B of code),
  each alone, all 19 workloads equal on each:
  (1) shared `br_table` edge blocks (`PLIRON_WASM_BRTAB_SHARE=1`,
  opt-in): -528,900 B (`Compiler::compile` 48,775 -> 40,651); kernels
  -462 B (strwork, tokenize, `fmt::pad_formatted_parts`), so it waits
  for a quiet-machine timing. (2) cut-block aliases in the reducifier's
  max-SSA plus removal of strongly connected sets of parameters that
  carry one value (`PLIRON_WASM_MAXSSA_CUTALIAS`, default on, `=0` off):
  -56,915 B, kernel module identical. The rule: a cut block's parameter
  can be an alias when every edge passes one value defined outside the
  blocks the reducifier may copy (blocks whose header set meets an
  irreducible header); with the exact set of copied blocks instead
  (more aliases) `compile` under `PLIRON_REDUCIBLE=0` grew 299,624 ->
  350,760 B, because longer outer live ranges force more edge copies, so
  the superset stays. (3) the same parameter-set removal on every body
  in the emitter (`PLIRON_WASM_PARAMSCC`, default on): -329,027 B
  (loro's `MovableListState::apply_diff` 109,331 -> 67,117), kernel
  module identical. `mimas-compile` alone with `PLIRON_REDUCIBLE=0`
  (forced irreducible): `compile` 306,050 B; (2) 299,624; (1) 168,372;
  both 160,639 (49,474 reducible). The rest of N9 row 1 is not
  parameters that carry one value: in the kernels there are none.
  **Edge-copy coalescing** (`PLIRON_WCOAL_EDGE=1`, opt-in, waffle
  `localify.rs` `coalesce_edge_copies`: merge a parameter's local with
  an argument's local on the precise interference graph when they do not
  interfere): small payoff. dsa (main's defaults 33,911,719 B):
  603,375 edge transfers between different locals, 14,842 pairs did not
  interfere, -86,693 B (-0.26%), all 19 workloads equal; kernels -115 B.
  Of the interfering pairs (`mimas-compile`, 19,437), 63% have neither
  value live past the edge (the old parameter is still read in the
  predecessor after the argument is computed: a scheduling question,
  moving the argument's computation past the parameter's last use), 34%
  pass an argument that stays live after the edge (value-based
  interference could merge some), 2% other. waffle's tests now run in
  the gate (`unit:waffle`).
- **N3. Byte peepholes on bodies with SIMD.** `wpeep`'s decoder gives up
  on any `0xfd`-prefixed opcode, so a body containing one `v128.load`
  gets no peepholes at all. The emitter lowers a 24-byte constant copy
  as `i8x16` + `i64` (independently of `PLIRON_WASM_SMALLCOPY`), which
  put `compile`, `export` and 45 other bodies of `mimas-compile` out of
  reach; similar bodies shrink 5-10% under the peepholes. Teach the
  decoder the `0xfd` immediates (memarg for loads/stores, lane index,
  16-byte `v128.const`, `i8x16.shuffle`) and treat SIMD values as
  opaque to the forwarding rules. Count the bodies skipped before and
  after (`PLIRON_WASM_SIZELOG=1`), `peepdiff` the result (it skips
  v128 signatures as entry points: check it still runs the bodies),
  `PLIRON_WASM_AUDIT=panic` in the gate.
  **Implemented 2026-11-16, opt-in `PLIRON_WASM_PEEP_SIMD=1`.** The
  decoder reads every `0xfd` immediate; SIMD instructions stay opaque to
  the forwarding rules (unknown to their effect tables, a clobber for
  `sfwd`), v128 locals are never a candidate of a local rewrite, and a
  body whose signature has a v128 param is still skipped; `btr` and `bob`
  size SIMD instructions (`simd_eff`, depth only). dsa: all 2,456 SIMD
  bodies are now peepholed (none before; 6.44 -> 5.81 MB in the
  objects), code 34,293,484 -> 33,810,313 B (-483 KB), untargeted
  blocks in SIMD bodies 45k -> 1.9k, branch-over-branch 15k -> 0,
  fallthrough `br` 15k -> 651; all 19 workloads equal; peepdiff clean
  on 68,923 bodies (a sample of 9 SIMD bodies: 8 ran to a `return` in
  some trial), built and run under `PLIRON_WASM_AUDIT=panic`. Kernels:
  145,300 -> 145,003 B (three SIMD bodies: hashbrown `reserve_rehash`,
  two `type_id`). Not flipped: the kernel module is not byte-identical
  and the machine never got quiet enough to time it (load 20-140).
- **N4. Done 2026-11-16.** `PLIRON_JUMPTHREAD=0` crashed loopidiom's
  dead-loop deletion: its walk over the exit's forwarder blocks stopped
  at its 8-block budget one step past the block its args described
  (index out of bounds, or a fast edge with the wrong values), and a
  forwarder's param became an escape bound on edges it did not dominate
  (verifier errors). `PLIRON_TAILDUP=0` left dead blocks whose branches
  slotprom did not extend. clif-check also ignored the fifteen
  step-category switches (`PLIRON_JUMPTHREAD`, `PLIRON_LICM`, ...), so a
  corpus could not reproduce the crash. All fixed with tests;
  `harness/offswitch.py` sweeps every CLIF off switch (std and
  wasm-dsa-eval clean after the fixes).
- **N5. The 19 MB in functions LLVM's module does not have: analysed**
  (2026-11-16, both modules from dsa `0caf4bb8`; scripts and every
  number in the session scratchpad `n5/NOTES.md`). Ours 36,046
  functions / 36.10 MB of code, LLVM's 19,845 / 14.48 MB. By normalized
  name 15,010 of ours have a counterpart (16.37 MB); 21,036 do not
  (19.73 MB). First-match classes of those 21,036:

  | class | functions | MB |
  |---|---|---|
  | one direct caller, not exported or in a table | 9,468 | 14.70 |
  | identical code to another of our functions | 9,271 | 2.57 |
  | same path in LLVM with other generic arguments | 1,540 | 1.48 |
  | the rest | 757 | 0.98 |

  The bytes sit in 256 B-4 KB and larger functions, not in tiny ones
  (5,354 functions under 64 B hold 90 KB). The linker's dead-function
  GC is already complete (2 unreachable functions). **Inlining the
  single-caller ones does not shrink the module today**:
  `PLIRON_INLINE_ONCE=1` removed 8,492 functions and added 7.65 MB
  (locals +4.25 MB, control +1.70 MB, functions of 50 KB+ from 10 to
  56), because our code inlined into a large function grows local
  traffic: the single-caller clusters are 2.64x LLVM's bytes for the
  same work while their roots alone are 1.39x. So the order is density
  first (N9), then single-caller inlining. What is left of this item:
- **N8. Identical-code folding in `pliron-wasm-ld`**: 9,271 bodies are
  byte-identical to another of ours (signature and code equal, call
  targets compared by class), 2.99 MB module-wide. Examples: 19
  `quicksort<Hap>` copies (41 KB), 67 `Vec<String>::extend_trusted`
  (40 KB), 13 local copies of SipHash `write_str` at 2,687 B each (the
  same-name fold `PLIRON_LDEDUP` only folds exported mangled symbols).
  Fold to one body and redirect calls and table entries; keep functions
  whose address is compared if any (Rust does not promise distinct
  function pointers; check exports and `ref.func` uses). Iterate to a
  fixpoint (folding callees makes callers identical). Measure module
  bytes and that all 19 dsa workloads still return LLVM's results.
  **Done behind `PLIRON_WASM_ICF=1` (opt-in, read by the linker,
  2026-11-17):** partition refinement on the linked module
  (`tools/pliron-wasm-ld/src/icf.rs`). dsa at fad51e94 (the build with
  tape/pl/tensor/typeset, 133,912 functions): 34,789 folded into 9,744
  kept in 12 rounds, raw module 189.6 MB -> 167.2 MB (-11.8%), package
  203.7 -> 178.8 MB; ICF itself 1.5 s of a 3-7 s relink; all 19
  workloads return LLVM's results. Wasm kernels: 6 of 164 folded,
  -1,536 B. `fib` runs 2x slower with ICF: not placement but TurboFan's
  wasm inlining budget, which follows the module's small functions
  (144 instead of 146 nodes, so `fib` stops inlining its own recursive
  call; two unused functions appended restore it). Over
  `run.mjs --perturb=8` fib is -7.5% (base) vs -4.5% (ICF), and
  NOREALIGN's `parse_only` loss (an odd 4-byte loop shift; even shifts
  are fast) is -4.6% vs -4.9%: both neutral once placement is averaged
  (`history/2026-11-17-v8-placement.md`).
  **Flipped default-on 2026-11-30** after a proper in-linker dsa build
  (eval/squish/cad, same backend objects): raw wasm 45.05 -> 39.44 MB
  (-5.62 MB), package 45.26 -> 39.43 MB (-12.9%), 34,575 -> 24,647
  functions, all 14 measured workloads output-identical. Steady-state
  time is a small deliberate trade, not a strict win: the VM rows lose
  roughly 1-2% (they remain faster than LLVM), while the page rows are
  mixed (`dims` and `live` improve, `compile` and `checks` lose) and
  `game_asteroids` is unchanged; geomean moves about +1.3% time for the
  12.9% package reduction; repeated `WebAssembly.compile` medians also improved 47.7 -> 43.1 ms (-9.6%).
  `PLIRON_WASM_ICF=0` opts out.
- **N9. Code density: the same function is 1.42x LLVM's bytes, and the
  excess is in small functions** (13,089 functions present in both:
  under 256 B 2.45x, 256 B-1 KB 2.00x, 1-4 KB 1.42x, 4-16 KB 1.29x,
  16 KB+ 0.81x; 65% of the excess local traffic, 28% control). Decoded
  module-wide, ranked by bytes (analysis and scripts: session
  scratchpad `n9/NOTES.md`):

  | # | change | where | saves |
  |---|---|---|---|
  | 1 | drop block params every edge passes unchanged; coalesce a param's local with its edge argument | waffle `passes/maxssa.rs`, `backend/localify.rs`, `BlockParams` moves in `backend/mod.rs` | est. 1.0-1.6 MB (copies 2.24 MB vs LLVM 0.15) |
  | 2 | `block; ..; br_if 0; br K; end` -> inverted test; `br_if K-1` | `wpeep`, or stackify's `If` rewrite (`PLIRON_WBRIF`) | 557 KB (114,763 sites; LLVM 676) |
  | 3 | keep a repeated long constant in a local instead of rematerializing | waffle `treeify.rs::is_remat` | up to 824 KB (481 KB of it gap) |
  | 4 | `local.set X; block+; local.get X` (224,868; LLVM 0): open blocks before the value is computed so it stays on the stack or tees | waffle `stackify.rs` | 0.3-0.6 MB |
  | 5 | blocks nothing branches to (185k in 20,462 functions) although `wpeep_elide` exists and is on: find why it misses them first | `src/wpeep_elide.rs` | 370 KB |
  | 6 | `i32.const 255; i32.and` on values already zero-extended (41,399 vs 4,926; 11,639 double masks) | `clif_emit` narrow values | ~180 KB |
  | 7 | a `br` whose fallthrough reaches the same place | `wpeep` | 104 KB |
  | 8 | restore the stack pointer once per function, not before every `return` (2.45 per function vs ~1) | `src/wasm.rs` `CX::ret` | 75-100 KB |
  | 9 | no `& -16` realignment for frames that need at most 16 (all 17,050 frames emit it; none needs more) | `src/wasm.rs` `CX::finish` | 51 KB, certain |
  | 10 | renumber locals by use count in the 61 functions with 128+ locals | `localify.rs` | 56 KB |

  Measured items: 3.2-4.4 MB of the 21.6 MB gap. The rest in a 20-function
  sample is locals LLVM's stackifier sinks or tees (we tee half as
  often), other structural `br`s (748K `br` vs 81K module-wide), and
  more unrolling by our CLIF pipeline (`Memchr2/3` 500 to 2,900 B).

  **Landed 2026-11-16 (#5, #7, #2 default on; #9, #8, #6 opt-in).** dsa
  at HEAD `fad51e94`, main's behaviour against the branch with every
  item on: code 35,337,904 -> 34,218,327 B (-1.12 MB, -3.2%; LLVM
  14,484,892), all 19 workloads return LLVM's results, peepdiff clean
  on 68,923 bodies. By item (decoded counts, non-SIMD bodies):
  #9 `strip_realign` (`PLIRON_WASM_NOREALIGN`), 17k realigns, ~51 KB;
  #5 cause: `wpeep`'s elision deletes an untargeted block whose body
  always branches away and leaves the `br` after its old `end` dead;
  that dead `br` kept an outer block "targeted", and wasm-bindgen's
  re-encoding then dropped the dead code and left the block untargeted
  in the shipped module (the raw link had 11k such blocks, all with a
  `br_table` inside; the package 78k). `wpeep_elide::dead_exact`
  (`PLIRON_WASM_DEADTAIL`) deletes unreachable code ahead of elision:
  78k -> 14k, ~190 KB; #7 `btr` again after elision
  (`PLIRON_WASM_BTR2`): fallthrough `br`s 37k -> 7.8k, ~58 KB; #2
  `wpeep_elide::bob_round` (`PLIRON_WASM_BOB`), done in `wpeep` with a
  stack-depth check rather than in stackify: 99,871 -> 0 sites, ~0.5 MB;
  #8 `one_exit` (`PLIRON_WASM_ONEEXIT=1`): restores 54.7k -> 32.0k,
  ~36 KB; #6 `mask_elim` (`PLIRON_WASM_MASKELIM=1`): masks of a block
  param whose incoming values fit, masks after `local.get` 26.5k ->
  20.3k. SIMD bodies (1,715 functions, 45k untargeted blocks, 15k
  branch-over-branch sites) are untouched: `wpeep` skips them (N3).
  Kernels: 152,336 -> 145,300 B with the three defaults, every kernel
  within noise of main (`--layouts=3`, parse_only -10.8%/-10.7%,
  tokenize -14.4%/-14.2% with `--layouts=5`). #9 stays opt-in:
  `parse_only` moves from -10.3% to -4.4% against LLVM with it (tight
  intervals, and tokenize turns bimodal), while TurboFan's code for
  parse_only is identical but for the dropped `and`
  (`harness/v8/mcode.sh`): a 4-byte shift of the hot loop, code
  alignment rather than work. #8 and #6 are small and touch hot
  kernel bodies; not timed on a quiet machine. dsa with the three
  defaults alone: 35,337,904 -> 34,293,484 B (-1.04 MB), all 19
  workloads equal. Open: `hash_text` reads 0.996 against 1.224 of (Rechecked at merge: alone and alternating the two builds trade places, 77.6/79.7, 83.9/78.8, 83.3/111 ms per call at load 63, and with the harness's load order swapped the slower column moves with it: the row's known position artefact, not this change.)
  LLVM's time (7 rounds, load ~60) although its hot body
  `blake3::compress_in_place` is byte-identical and each side alone
  costs 80.4 against 82.6 ms per call (63% of it in JS
  `passStringToWasm0`); not explained.
- **N6, done 2026-11-17: single-caller inlining is on for wasm**
  (`PLIRON_INLINE_ONCE_WASM=3` with licm's GTE and SLOTPROV rules,
  `28e56c7`). Quiet-machine kernels geomean 0.931 -> 0.929, no kernel
  outside its range (tokenize and parse_only rechecked with 5 layouts
  twice), hmget +5.7% -> +1.9%. dsa: the 14 like-for-like rows 1.030 ->
  0.999 against LLVM, all 19 workloads equal; current main builds the
  module at 41.92 MB (44.09 at the start of the round, LLVM 18.71). The
  analysis that led there:
- **N6 (analysis). hmget's loss under single-caller inlining is two licm refusals**
  (the V8 comparison, notes in the session scratchpad `hmget_notes.md`,
  summarised in `history/2026-11-16-wasm-night.md`). Not alignment: the
  loop head sits at the same offset mod 64 in the fast and the slow
  build. (a) Under `PLIRON_INLINE_ONCE=3` the closure's loop keeps the
  five header loads of the map and the key-only SipHash prefix (26 more
  machine instructions per lookup, +19% against LLVM's +5%): licm
  refuses each with `deref=None -> safe=false`, because `&HashMap` is
  read out of the closure environment and carries no dereferenceable
  fact, and licm (`licm.rs` ~476-510) needs an unconditional
  dereferenceability proof for any load hoist. Either give a pointer
  loaded from a reference-typed place a dereferenceable fact (rustc
  knows the pointee type; the IR has `noalias`/`frozen` facts for
  parameters only) or let licm hoist a load that executes on every
  iteration (header to preheader is not speculation when the header
  dominates every exit and the loop is entered). (b) Under `=1` with
  NCC and SLOTPROV one load (k0) stays because
  `PLIRON_LICM_INNERPRESS=2` caps hoists by a native register-pressure
  estimate; on wasm TurboFan allocates registers. A build with
  `PLIRON_LICM_INNERPRESS=0` has 96 machine instructions per lookup
  against the default's 102 (timing pending). Each fix must keep every
  other kernel (`bench/wasm/run.mjs`) and the default dsa rows.
  **Fixed behind `PLIRON_LICM_GTE=1` (opt-in, 2026-11-16):** licm hoists
  a `notrap` load on the header's straight line (before any branch,
  call or trapping instruction) without a dereferenceability fact: the
  loop's first iteration would make the access anyway. hmget against
  LLVM (load ~50, `--layouts=3`): ONCE=1+NCC+SLOTPROV 10.7% -> 1.1%,
  ONCE=3+SLOTPROV 11.5% -> 2.2%, default 5.5% (unchanged: the default
  module is byte-identical with the knob). In the kernel module only
  `k_hmget` changes under single-caller inlining. The pressure cap off
  on wasm (`PLIRON_LICM_NOPRESS_WASM=1`) gives hmget the same code but
  also changes `reserve_rehash` and `dragon::mul_pow10`; not needed with
  GTE. Without SLOTPROV the SipHash tail-buffer store still clobbers
  (ONCE=1 or 3 alone stay at +19%). Details:
  `history/2026-11-16-licm-gte.md`.
- **N7. The default hmget, +5% against LLVM: analysed.** Our lookup
  miss path is 102 TurboFan instructions against LLVM's 96. `invparam`
  splits the lookup loop into two headers, and TurboFan reloads the
  memory base at both; `PLIRON_INVPARAM=0` gives one header and keeps
  the base in a register (1,872 B of TurboFan code against 2,008) but
  the count stays 102 as another value spills. The other 6: our hash
  expression has 27 xor/27 rotate against 25/25, and `k + (round & 1)`
  is recomputed per lookup where LLVM hoists the parity into one
  `madd`. Not timed (load 60-110 throughout).

Landed 2026-11-16 evening: the `Target` facts struct, the off-switch
sweep (`harness/offswitch.py`, N4), and the IR-pass differential
checker (`clif-check xcorpus`, `harness/xcorpus.py`). The checker
catches the reintroduced `PLIRON_UNSAFE_MEMCPYOPT_RDWRAP=1` bug and is quiet
on the kernels+std corpus, but on dsa it still reports 24 mismatches in
a 1-in-4 sample of the `memcpyopt` ablation (12 are a stub artefact in
`<[(FieldKey, Expr)]>::to_vec`, 12 undiagnosed) and one dsa function,
the closure in `cadcore_union::arrange::universal::fuse_filaments_with`,
mismatches against its own pipeline output in the default build and
goes away with `PLIRON_SLOTMERGE=0`: a possible live miscompile.
Until those are cleared, gate further `memcpyopt` work (`noalias`
destinations, sibling-arm writers whose arms together cover every
path into the copy) by comparing mismatch lists before and after.

### Standing list

Ranked by expected card gain per effort. Each item links its evidence.

0. **Open: rust-compression +0.4% under `PLIRON_EXACT_DIV`** (default on
   since 2026-11-23, `6419721c`). macOS retired instructions +0.4% and
   cycles +1.1% against an A/A pair differing by 0.1%, but the code change
   is two instructions in miniz's `init_tree` (register allocation) plus
   one function moving 32 bytes: too little for ~230k executed
   instructions, so executed alignment `nop`s (placement) are suspected.
   To settle it: callgrind exact counts per function and instruction
   class (`bench/heldout/irdiff.py rust-compression --env
   PLIRON_EXACT_DIV=0` against the default, or `harness/placement.py
   heldout rust-compression --cand ex:PLIRON_EXACT_DIV=0`), which needs
   OrbStack running. If the non-`nop` delta is real, find the function
   and fix it, or narrow the lowering; do not keep a trade
   (`history/2026-11-23-nocapsum.md`, "rustc's facts, kept").

1. **Runtime parity on held-out programs** (`bench/heldout/run.py`,
   1.08x on 2026-11-09): the phased plan, with the LLVM and GCC
   frameworks we lack (SCEV/LFTR, value ranges, regalloc
   rematerialization, block placement, isel idiom mining), is
   [`codegen-plan.md`](codegen-plan.md). Current top mechanisms:
   early-exit search-loop vectorisation (`.any`/`memchr` → `cmeq`,
   `history/2026-11-09-mcp-sibling-pulldown.md`), the HqZopfli ~200-mov
   residue (`history/2026-11-09-hqzopfli-insn-bloat.md`).
2. ~~Validate and flip the pending size flags~~ — done 2026-11-09:
   `EDGEMERGE=3`/`EPIMERGE=2`/`TBNZ_IREDUCE` default-on (`3bbb029`),
   `SROA_MAXSLICES=18` rejected (borderline regression),
   `LIBCALL_DIRECT` flipped on (`812b317`) after randomized-layout
   reruns showed both flagged regressions were layout noise
   (`lib/pliron` 1.005 geomean vs `aa` 1.001; blind-sig deep run 1.001).
   Full table in `history/2026-11-09-mcp-sibling-pulldown.md`.
3. **Size/cold gates on duplicating passes**: `punroll`, peeling,
   `jumpthread`, `looprot` and the `MEMFAST` fast path, gated on cold
   loops (bodies that lead to a panic) or huge functions. Bench every
   kernel. 2026-11-17: measured, no default. `PLIRON_COLDMARK=1` (blocks
   that cannot reach a return go cold) saves 0.06% of std's code,
   `PLIRON_PUNROLL_GROWTH=10` 0.32% of clcg's, `PLIRON_PUNROLL_FNMAX=2000`
   1.25%; each costs +0.1..0.7% retired instructions on rust-compression
   or pulldown-cmark (`history/2026-11-17-cold-gates.md`). What is left
   needs a profile, which `punroll` already reads.
4. **Aggregate copies as memcpy**: a principled "do not split an alloca
   whose only accesses are whole-object copies" rule in place of the
   `SROA_MAXSLICES` threshold. The forwarding side is done: `memcpyopt`
   now sinks a `memset`/`sret`-written temp into the alloca a `memcpy`
   moves it to whenever no use can observe the gap (STK 1.207→1.029 —
   the `driftsort` 4 KiB temp + copy is gone). 2026-11-11: the inliner's
   `PLIRON_INLINE_GLUEWARM` (default on, `e4830a7`) prices drop glue by
   its warm body so leaf glue reaches the doomed unwind-edge sites LLVM
   inlines it into (regex-syntax −1.8 KB .text); the remaining callsite
   divergence is bigger callees (`try_allocate_in`, `canonicalize`) that
   miss the `fanin`/score bounds.
5. **wasm local traffic**: wpeep-friendly `CondBr` → `br_if` emission,
   block-typed merges for branch arms, make multi-value `WIFRET`
   (`PLIRON_WIFRET_MULTI`) shrink code instead of growing it.
6. **wasm memory hump**: translate each function to waffle inside its
   pipeline job.
7. **Pressure-aware loop-invariant hoisting**, so `PLIRON_ELABLOOPS` can
   be default-on.
8. **`eqbug` is port-bound** once the select folds are back (see above,
   2026-12-21: 1.114x) — the only remaining lever is `black_box`
   materialisation; `uxtb` after
   `zeroext` bool call results (trust the callee's extension on Apple
   arm64) is worth its own look elsewhere.
9. **Compile time on giant functions**: per-instruction cost of the top
   CLIF steps; sharing pliron-IR results for live `xcgu` copies. The
   existing `PLIRON_MEMCACHE` whole-pipeline cache measured 2026-11-11:
   9 hits / 806 lookups on regex-syntax with `codegen-units=8` (~1%) —
   its value is confined to crates whose generics duplicate across CGUs.
10. **Correctness debt**: real SEH catch on windows-msvc (opt-in
   `PLIRON_SEH=1` since 2026-11-17; validated at runtime on
   x86-64-windows 2026-11-30 — `unwind`/`unwindmem`/`unwindstd`/
   `invokeblk`/`rusttailcc` all pass; two vendored `.pdata`/`.xdata`
   bugs fixed en route — pending aarch64-windows coverage and a bake
   period before default-on: `seh-design.md` "Status"); audit
   callee-side IPO on `xcgu` copies for wasm; serialize the remaining
   fact tables in the corpus header.
11. **Re-measure x86-64** (Windows and Linux), native and CubeCL.

## How to measure

- Everything: `harness/parity.py` (~20 min; `--skip
  native,wasm,ctime,stack`, `--from-logs`). Writes
  `target/parity/summary.md`, card first. Run nothing else heavy
  meanwhile.
- Held-out runtime: `bench/heldout/run.py [--rounds N] [--only a,b]`
  (sightglass's Rust programs, native, interleaved; needs the
  `are-we-fast-yet` checkout next to this repo).
- One kernel's runtime: `bench/run.sh <name>` / `bench/wasm/run.sh
  <name>`. Placement check: `bench/layout.sh <kernel> [N]` (relinks under
  shuffled symbol orders, reports the cross-layout median) and
  `bench/wasm/run.mjs --layouts=N`. V8 attribution tools: `harness/v8/`.
- Is a native delta placement? `harness/placement.py heldout PROG|all
  --cand NAME:K=V --copies 8` and `harness/placement.py kernels
  FILTER|all --cand ...` (the native `--perturb`): K copies of the
  default and of the candidate under `PLIRON_PLACE_PHASE` (every
  function laid out as if N bytes of code preceded it) and random link
  orders. Exact counts split every delta into executed `nop`s (loop
  pads: placement) and real instructions by class; the timing verdict
  needs each side's median outside the other's range. Placement alone
  moves held-out exact counts by up to 1.9% (regex, all `nop`s) and the
  `varint` kernel by 10% instructions per op
  (`history/2026-11-17-native-placement.md`).
- Compile time: `harness/ctime.py [--v3|--v2|--v1] [--runs N] [--dylib PATH]
  [--llvm-only] [--no-interleave] [--only a,b]` (release dylib; default
  `ctime-v3`, 14 inputs, interleaved; also records peak RSS, machine-code bytes,
  spread noise stats, and `v1`/`v2` subset geomeans). Inside one compile:
  `PLIRON_TIMING=1`, `PLIRON_TRACE_FILE=t.txt`, `-Zself-profile`, `-Ztime-passes`,
  or `samply record --save-only --unstable-presymbolicate` + `harness/sprof.py`.
- Extended runtime shapes (FP FFT, graph/alloc churn, LZ4, BigUint, portable ARX):
  `bench/appbench-ext/run.py [--rounds N] [--dylib PATH] [--offline] [--clean]`
  (`/usr/bin/time -l` on macOS, `perf stat` on Linux/`big-vps`; checksum-verified).
- Correctness crates: `harness/crates.py [--tier 1|2|3] [--only-tier N] [--dylib PATH]`
  (writes `report-tier{N}.json` without erasing other tiers; `parity.py` tags stale
  `COR` inputs `aging`/`STALE` and shows `t2`/`t3` freshness).
- CLIF pipeline alone, no rustc: `clif-check bench target/corpus/std`, or
  the live dashboard's step-time panel (`harness/live/live.py`).
- Stack: `harness/frames.py [--input regex-syntax]`.
- Code size per function: `llvm-nm --no-llvm-bc -n` + `llvm-size -A`
  over the rlib members, joined on symbol; per-pass attribution with each
  `PLIRON_<PASS>=0`.
- Noise: ±3% is parity on a quiet machine. Criterion compares against an
  LLVM baseline measured minutes earlier; wasm uses interleaved rounds.
  Per-step span times under the CGU pool read high (descheduled time);
  trust A/B `user` time for pass-level costs.

## History

- Scoreboards and card snapshots: `history/2026-10-30-parity-card.md`
  (the current scoreboard's full run), `history/2026-10-22-parity-scoreboard.md`
  (2026-10-18 to 10-22, incl. Windows i7), `history/2026-10-27-parity-card.md`
  (first full cards), `history/2026-10-28-parity-card-snapshot.md`.
- Former PARITY sections: `history/2026-10-20-compile-time-worklist.md`,
  `history/2026-10-21-wasm-runtime.md`, `history/2026-10-27-native-runtime.md`.
- wasm experiment ledger: `history/2026-10-21-wasm-experiments.md`.
- Narrative of the perf work, oldest first: [`performance.md`](performance.md).
- LLVM's -O2 pass list vs ours (2026-10-10, partly stale):
  `history/llvm-passes.md`.
