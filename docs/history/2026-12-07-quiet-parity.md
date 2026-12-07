# 2026-12-07 — quiet-window follow-up: `XCGU_HOME_DATA` runtime evidence and the parity card

The one-shot follow-up scheduled in
[`2026-12-06-parity-card.md`](2026-12-06-parity-card.md) ran at 04:00 EST.
No compiler default was changed and no code was touched; this file and
`docs/PARITY.md` are the only changes.

| question | answer |
|---|---|
| Does `PLIRON_XCGU_HOME_DATA=1` lose on the native kernels? | **No.** The linked binaries hold the same 1,602 function bodies; six vtable shims move to their home CGU. Two rows the harness flagged are counter noise (rerun below). |
| On the wasm kernels? | **No, by construction**: the module is byte-identical (no CGU of that build has a home set). |
| On the held-out programs (exact counts)? | Six of eight unchanged. **rust-html-rewriter +0.014%, deterministic**, in one function; blind-sig's delta is its own run-to-run noise. Linked text: -6.0 KB over the eight (regex -4.9 KB, html -2.4 KB; blind-sig +1.2 KB, pulldown +0.6 KB). |
| Flip it? | **Not as it stands**: one small real loss, by the predicted mechanism, and the size win is mixed once binaries are linked. See "Reading". |
| Was the machine quiet for `parity.py`? | Mostly: 60-76% of the CPU idle, three to four cores of background work. Each timing lane was judged on its own (two full runs, plus the 11-16 backend re-measured the same hour). |
| Card | **97** overall. wasm 0.922 -> **0.890**, CMP 0.930 -> **0.991** (a real regression), MEM 1.523. Native keeps the 11-16 table: its geomean did not move outside the lane's run-to-run spread. |

## Setup

- Machine: aarch64-apple-darwin, 14 cpus (10 performance, 4 efficiency),
  nightly-2026-10-22.
- Backend: the kernel placement run used the release dylib built 01:01 at
  `96edb97d`. Both dylibs were rebuilt at 04:19 at `32158c7b` (docs-only
  commits since `96edb97d`, same source); the parity runs, the compile
  time A/B and the held-out run used those.
- Load. At 04:00 another workspace was compiling polars, vortex and typst
  with stable rustc (load average 22-56). That ended around 04:10. From
  then on the load average still read 17-27, but `top` showed 60-76% of
  the CPU idle: the rest was Spotlight indexing (`mds_stores` up to 285%
  of a core, `mds`, `mdworker`), browser helpers (bursts of 100%) and a
  relay daemon (20-75%), three to four cores in all. A monitor logged one
  line every 20 s for each timing run (`target/parity/load-*.log`).

| run | window | mean idle | lowest sample |
|---|---|---:|---:|
| kernel placement | 04:01-04:07 | not logged; load average 25-56 | |
| parity run 1 | 04:20-04:33 | 59.8% | 25.5% (our own `ctime` compiles) |
| parity run 2 | 04:34-04:47 | 62.8% | 48.4% |
| native bench, 11-16 backend | 04:53-05:06 | 62.7% | 30.1% |

## 1. `PLIRON_XCGU_HOME_DATA=1`

The knob (`pliron-ir-opt/src/inline.rs`, `home_copies`) lets a cross-CGU
copy that global init data names (a vtable slot, a function table) become
an import of its elected home definition, like any other copy. The copy
was kept local so that a call `constload`/`devirt` creates later through
that data could still inline. 12-06 measured the size side on object
text: regex-syntax 362,012 -> 349,820 B.

### Native kernels

```
python3 harness/placement.py kernels all --copies 8 --cand HOMEDATA:PLIRON_XCGU_HOME_DATA=1
```

The documented invocation matched the script. Defaults: `--tries 3`,
per-op counters from `(X(2N) - X(N)) / N` under `/usr/bin/time -l`, copy
i built with `PLIRON_PLACE_PHASE` and relinked under function order i.
The eight base copies were reused from the 01:01 run of
[`2026-12-07-memory-flip-runtime.md`](2026-12-07-memory-flip-runtime.md)
(same dylib). 5 min 48 s.

Median over the 8 copies against the base median, percent. `p` =
placement (each side's median inside the other's range over copies).

| kernel | instr base range | HOMEDATA | cycles base range | HOMEDATA |
|---|---|---:|---|---:|
| arrayvec | -0.04..+0.14 | +0.005 p | -0.99..+1.19 | -0.04 p |
| chars_alpha | -0.01..+0.01 | +0.000 p | -3.32..+6.46 | +2.85 p |
| chars_ascii | -0.01..+0.01 | -0.003 p | -0.44..+0.21 | -0.11 p |
| chars_mixed | -0.01..+0.02 | -0.001 p | -1.27..+1.83 | -0.09 p |
| contains_rng | -0.00..+0.01 | -0.003 p | -1.11..+1.60 | +0.03 p |
| eqbug | -0.01..+0.01 | -0.002 p | -0.13..+0.25 | -0.12 p |
| fib | -3.48..+0.02 | +0.007 p | -8.47..+6.33 | -0.41 p |
| hashmap | -0.03..+0.01 | -0.001 p | -0.36..+0.13 | +0.02 p |
| hmget | -0.07..+0.03 | +0.052 **flagged** | -0.64..+0.27 | +0.54 p |
| iterw | -0.01..+0.01 | -0.003 p | -0.13..+0.32 | -0.02 p |
| matmul | -0.00..+0.01 | +0.005 p | -0.41..+0.40 | -0.09 p |
| nbody | -0.22..+0.01 | -0.003 p | -0.47..+1.25 | +0.49 p |
| parse_only | -0.01..+0.04 | +0.009 p | -1.23..+1.97 | -0.33 p |
| sieve | -0.02..+0.03 | -0.011 p | -1.41..+0.60 | -0.25 p |
| sortw | -0.02..+0.01 | +0.002 p | -1.66..+0.95 | -0.10 p |
| strwork | -0.73..+2.17 | +2.891 **flagged** | -3.90..+0.75 | -0.12 p |
| tokenize | -0.01..+0.01 | -0.001 p | -1.19..+4.25 | -0.28 p |
| varint | -1.10..+0.05 | +0.016 p | -2.58..+1.58 | -0.83 p |
| varint_postcard | -0.01..+0.04 | +0.007 p | -0.85..+0.68 | +0.43 p |

Cycles: no kernel outside placement, on a machine at load average 25-56.
Instructions: the harness printed `REAL loss` for `hmget` and `strwork`.
Neither is one.

### What changed in the binaries

Per-function diff of the two copy-0 binaries (`llvm-objdump -d`, bodies
compared per symbol name as multisets, branch targets as
`symbol+offset`, `adrp` pages and the page offsets that follow masked):

- **1,602 functions on both sides, 162,626 against 162,627
  instructions.** The one extra instruction is a padding `udf`.
- Three symbols differ, each only in an address that follows layout (a
  branch into a stub, an `adr` to an exception table, the padding word).
  No function differs in code.
- The order of about ten functions in the kernels crate differs: the
  `FnOnce::call_once` vtable shims of the benchmark closures sit elsewhere.
  `PLIRON_TRACE=pliron::stats` on a scratch build counts why: `xcgu-home`
  converts **56 copies without the knob and 62 with it** (cgu.2 19 -> 21,
  cgu.3 4 -> 8). The six extra are data-held shims; the linker used to
  keep the local copy and dead-strip the home definition, and now keeps
  the home definition. Same bodies, another position.

So the knob does act on this crate, the result is the same code, and the
12-06 object-level `-500 B` on the kernels does not survive linking.

### The two flagged rows

Each of the 16 binaries rerun 12 times at N and at 2N iterations, raw
per-process counts kept (`target/placement/homedata-{hmget,strwork}-raw.json`).

**hmget** (`+0.052%`, base range `-0.07..+0.03`). One process's count
varies by about 0.1% from run to run (1,281.0M to 1,284.0M at N=12), so
a difference of two minima over three tries carries about +-0.05% per op:
the size of the flag. With 12 tries:

| | base | HOMEDATA |
|---|---|---|
| instructions/op, min of 12, median over copies | 105,366,967, range -0.051..+0.067 | **+0.007%**, range -0.039..+0.029 |
| instructions/op, median of 12 | 105,411,768, range -0.019..+0.025 | -0.004% |
| cycles/op, min of 12 | range -0.69..+1.01 | -0.10% |

**strwork** (`+2.891%`). The count is bimodal per process on one binary,
as found this morning: 1,618.5M or 1,641.7M at N=8, 3,221.0M or 3,267.2M
at 2N. A per-op estimate that takes the low mode at N and the high mode
at 2N reads +2.88% above the low mode; the candidate's median over copies
landed on that mix. Modes separated:

| side | low mode / op, median over copies | high mode / op | runs in low mode |
|---|---:|---:|---:|
| base | 200,307,480 | 203,181,584 | 49 / 192 |
| HOMEDATA | -0.008% | -0.002% | 54 / 192 |

Both modes are the same on both sides, and neither `hmget::run` nor
`strwork::run` differs in code.

### Wasm kernels

```
PLIRON_BACKEND=$PWD/target/release/librustc_codegen_pliron.dylib harness/v8/variant.sh hd-base
PLIRON_BACKEND=... harness/v8/variant.sh hd-homedata PLIRON_XCGU_HOME_DATA=1
```

Both modules are 153,223 B with sha256 `476361db…`, the hash of this
morning's `mf-base.wasm`. The knob reached the build (the keyed backend
path differs: `cbb188ff…` against `b4f29dcf…`). A traced build explains
the identity: none of the 27 CGUs (std at one CGU per crate, the bench
crate's three) prints an `xcgu-home` line, with the knob or without, so
no copy has a home to go to. There is nothing to time; a
`run.mjs --perturb` comparison of two identical files would measure the
harness (this morning's A/A run did: geomean 0.894 against 0.893).

### Held-out programs, exact counts

The kernels cannot show the knob's risk, so the eight held-out programs
were run under callgrind (aarch64-linux-musl, docker):

```
SIGHTGLASS_BENCHMARKS=/Users/wow/code/purerust/are-we-fast-yet/sightglass/benchmarks \
  python3 harness/placement.py heldout all --copies 2 --no-cycles \
  --cand HOMEDATA:PLIRON_XCGU_HOME_DATA=1
```

(`SIGHTGLASS_BENCHMARKS` because this worktree has no sibling
`are-we-fast-yet`; without it the script stops in `ensure_src`.) 32 builds
and callgrind runs, 2 min 29 s. Non-`nop` executed instructions,
candidate minus base at the same placement phase:

| program | base, phase 0 | delta, phase 0 | delta, phase 36 | reading |
|---|---:|---:|---:|---|
| blake3-scalar | 47,043,802 | 0 | 0 | same code |
| blind-sig | 31,053,449 | +26,046 (+0.084%) | -7,973 (-0.026%) | run noise, below |
| pulldown-cmark | 45,617,569 | -5 | +5 | noise |
| regex | 44,619,194 | -271 | -203 | noise; one drop glue moved, net +36 |
| rust-compression | 40,623,629 | 0 | 0 | no executed change |
| **rust-html-rewriter** | 91,907,728 | **+12,898 (+0.014%)** | **+12,842** | **real**, below |
| rust-json | 46,371,807 | -617 | -470 | noise (`memcmp`, hashbrown) |
| rust-protobuf | 62,125,449 | -779 | +529 | noise (allocator, `memcmp`) |

The harness verdict is "noise" for all eight, because the base's two
copies differ by more than any delta. That spread is not noise in the
candidate's sense: the phase moves the non-`nop` count by the same amount
on both sides (pulldown +155,000 base and +155,010 candidate, regex
+231,460 and +231,528, json +97,138 and +97,285). The same-phase delta is
the comparison, and a per-function split says which part of it repeats: a
function whose delta is equal in both copies while the base is equal
across copies is the candidate's code, the rest changes sign.

- **rust-html-rewriter**: `<Token as Serialize>::into_bytes` **+12,855
  in both copies** (loads +6,431, stores +6,431; calls, returns and
  branches unchanged), and 28 instructions in a function that did not
  exist before. This is the mechanism the 12-06 note predicted. Without
  the knob the 4-instruction shim `<&mut dyn FnMut(&[u8]) as
  FnMut>::call_mut` is a local copy and inlines at 16 sites of
  `into_bytes` (17 `blr`, 87 `bl`). With it the shim is an import: 16
  direct calls to an out-of-line body (1 `blr`, 103 `bl`), the function
  grows 1,307 -> 1,340 instructions, and each of its 6,487 executions
  pays one more store and one more load. The shim itself runs 7 times.
- **blind-sig**: the functions that carry its delta are
  `montgomery` (+15,100 and +7,846 in the two copies, while the base
  alone moves +45,014 between its copies), `div_rem` (+12,851, -2,453),
  ChaCha (-8,833, 0) and the allocator. None of them differs in code. The
  program draws random numbers, so two runs of one binary differ. The
  deltas that repeat exactly in both copies are the hmac `DynDigest`
  shims the knob changed (`_update` -660, `sha384::update` +644) and
  `mac3` -104: **net -120**.
- regex: `drop_glue<[Vec<(usize, u16)>]>` +1,584 and
  `drop_glue<Vec<Vec<(usize, u16)>>>` -1,548 (a body that was inlined is
  called); the rest is `RandomState` hashing.

Linked `.text` and functions that differ (binaries rebuilt and kept for
this; same per-function diff as for the kernels):

| program | base `.text` | HOMEDATA | delta | functions | symbols that differ |
|---|---:|---:|---:|---|---:|
| blake3-scalar | 312,692 | 312,692 | 0 | 895 -> 895 | 0 |
| blind-sig | 554,296 | 555,480 | **+1,184** | 1,242 -> 1,244 | 15 |
| pulldown-cmark | 490,204 | 490,828 | **+624** | 1,083 -> 1,085 | 7 |
| regex | 832,196 | 827,284 | -4,912 | 1,793 -> 1,742 | 62 |
| rust-compression | 999,108 | 998,900 | -208 | 1,359 -> 1,358 | 12 |
| rust-html-rewriter | 862,556 | 860,124 | -2,432 | 1,796 -> 1,785 | 49 |
| rust-json | 454,732 | 454,428 | -304 | 1,069 -> 1,068 | 8 |
| rust-protobuf | 362,068 | 362,068 | 0 | 991 -> 991 | 0 |
| total | 4,867,852 | 4,861,804 | -6,048 (-0.12%) | | |

Two programs grow. blind-sig gains an out-of-line `hmac_sha256::Hash::
_update` (180 instructions) and second copies of three `finalize_into`
vtable shims; pulldown gains third copies of `String::write_char` and
`write_str`. Where the win is, it is what 12-06 described: html and regex
lose duplicate `Debug::fmt` and drop-glue bodies.

### Reading

- The kernels clear the bar the task set: no kernel loses, on either
  counter, and the code is the same. They are a weak test of this knob
  for the same reason.
- The held-out programs are the test, and they do not clear a strict
  no-loss bar: **html-rewriter +0.014%**, repeatable to 56 instructions
  between two placements, in one function. It is small (12.9k of 92M),
  but it is a loss on a program whose wins this tree keeps, and it comes
  from exactly the visibility the carve-out protected.
- The size side is weaker after linking than on object text: -0.12% over
  the eight programs, with two of them larger.
- What would make it flippable: both the loss and the two size
  regressions are **small** data-held copies (a 4-instruction `call_mut`
  shim, `finalize_into` shims, `write_char`/`write_str`), while the win
  is in large `fmt` monomorphs. Converting only data-held copies above a
  size floor should keep regex's and html's bytes and leave the shims
  inlinable. That is a code change and was not made or measured here.

`PLIRON_XCGU_HOME_DATA` stays opt-in.

## 2. Parity rerun

```
python3 harness/parity.py     # run 1, 04:20:27-04:33:30
python3 harness/parity.py     # run 2, 04:34:23-04:47:02
```

`parity.py` ran twice because one run cannot say whether a number is the
backend or the machine. Run 1 is saved in `target/parity-2026-12-07-run1/`,
run 2 is `target/parity/` (the 12-06 outputs moved to
`target/parity-2026-12-06/`). The summaries name the backend
`32158c7b38-dirty` only because the native leg appends to
`bench/history.tsv` before the revision is read.

| lane | 11-16 card | run 1 | run 2 | agreement |
|---|---:|---:|---:|---|
| native runtime, 19 kernels | 0.873 | 0.887 | 0.864 | 2.6% apart; 9 kernels differ by more than 3% |
| wasm runtime, 16 kernels | 0.922 | 0.8901 | 0.8902 | 15 kernels within 1.2%, `tokenize` 4.9% |
| compile time, 5 inputs | 0.930 | 1.010 | 0.991 | every input within 3% |
| compile memory | 1.454 (12-06: 1.519) | 1.524 | 1.523 | |
| code size | 12-06: 1.514 | 1.514 | 1.514 | same bytes as 12-06 |
| stack frames | 12-06: 1.022 | 1.022 | 1.022 | 49,968 B vs 48,880 B, 334 fns |

### Is the machine telling the truth? The 11-16 backend, today

The 11-16 card's commit (`d9d2fa98`) was built in a scratch worktree
(`cargo build --release`, 1 min 22 s; removed afterwards) and measured in
the same hour.

**Compile time.** `ctime.py`'s inputs and command lines, the three sides
interleaved per round, 7 rounds, medians (04:50; `harness/ctime.py` is
unchanged since 11-16, and so is `bench/wasm/lib.rs`):

| input | LLVM | today's backend | wall | cpu | 11-16 backend | wall | cpu |
|---|---:|---:|---:|---:|---:|---:|---:|
| kernels | 307 ms | 230 ms | 0.750 | 1.67 | 299 ms | 0.973 | 1.57 |
| kernels-wasm | 377 ms | 373 ms | 0.990 | 1.87 | 270 ms | 0.716 | 1.67 |
| regex-syntax | 1,058 ms | 1,181 ms | 1.116 | 1.71 | 1,058 ms | 1.000 | 1.29 |
| regex-wasm | 1,862 ms | 1,715 ms | 0.921 | 2.45 | 1,661 ms | 0.892 | 2.36 |
| syn | 2,359 ms | 2,874 ms | 1.218 | 1.31 | 2,590 ms | 1.098 | 0.94 |
| geomean | | | **0.985** | 1.765 | | **0.926** | 1.496 |

The 11-16 backend measures 0.926 today against 0.930 on its card, and
its peak-RSS geomean is 1.446 against the card's 1.454. So the machine
reproduces the quiet numbers for compiles, and **the compile-time
regression is real**: 0.930 -> 0.985..1.010 wall, 1.50 -> 1.77 in CPU
time. By input: syn +11% wall and +39% CPU, regex-syntax +12% and +32%,
kernels-wasm +38% wall for +11% CPU (so a serial phase), regex-wasm +3%;
the native kernels crate got 23% faster. Not bisected. There are about
1,750 commits between the two, among them passes that compile twice
(`PLIRON_IVSR=2`) and the regalloc post-passes.

**Native runtime.** `bench/run.sh` in the 11-16 worktree (04:53-05:06),
next to that backend's card and today's two runs:

| kernel | 11-16 card | 11-16 backend today | today run 1 | today run 2 |
|---|---:|---:|---:|---:|
| arrayvec | 0.955 | 0.937 | 0.886 | 0.851 |
| chars_alpha | 0.981 | 0.985 | 1.006 | 0.941 |
| chars_ascii | 0.519 | 0.523 | 0.653 | 0.645 |
| chars_mixed | 0.951 | 1.006 | 0.979 | 0.997 |
| contains_rng | 0.733 | 0.770 | 0.772 | 0.769 |
| eqbug | 1.101 | 1.161 | 1.156 | 1.139 |
| fib | 0.813 | 0.888 | 0.866 | 0.828 |
| hashmap | 1.027 | 1.075 | 1.043 | 1.009 |
| hmget | 0.915 | 0.923 | 0.882 | 0.852 |
| iterw | 0.700 | 0.703 | 0.606 | 0.589 |
| matmul | 0.991 | 1.001 | 0.997 | 0.969 |
| nbody | 0.802 | 0.801 | 0.804 | 0.771 |
| parse_only | 0.889 | 0.886 | 0.874 | 0.874 |
| sieve | 0.915 | 0.934 | 0.953 | 0.931 |
| sortw | 0.901 | 0.904 | 0.993 | 0.992 |
| strwork | 0.994 | 0.984 | 0.998 | 0.990 |
| tokenize | 0.750 | 0.774 | 0.754 | 0.725 |
| varint | 1.019 | 1.024 | 1.020 | 0.960 |
| varint_postcard | 0.864 | 0.878 | 0.815 | 0.784 |
| geomean | 0.873 | 0.891 | 0.887 | 0.864 |

- The 11-16 backend reproduces its card on most kernels (12 of 19 within
  2%), reads about 5-9% higher on five (`chars_mixed`, `contains_rng`,
  `eqbug`, `fib`, `hashmap`) and 2% higher on the geomean. Within one run
  benchstat reports +-0..3% (n=6). Between today's two runs of the same
  binaries the LLVM side moves +2.4..+3.8% on eight kernels and the pliron
  side -4..-7% on five. So this lane repeats to about +-1.5% on the geomean and +-5% on a
  kernel, today and probably on any day: each run is one process per side.
- Under equal conditions today's backend (0.887, 0.864) is level with or
  slightly ahead of the 11-16 backend (0.891). The geomean has not moved
  outside that spread, so the card keeps 0.873 and its table.
- Kernels that did move, on both runs and by more than 5% against the
  11-16 backend measured today:
  **`chars_ascii` 0.523 -> 0.65 (regression: pliron 0.801 -> 0.992 ms,
  +-1%)**, **`sortw` 0.904 -> 0.99 (regression: 4.305 -> 4.741 ms)**;
  `iterw` 0.703 -> 0.60 (9.552 -> 8.286 ms), `arrayvec` 0.937 -> 0.87,
  `varint_postcard` 0.878 -> 0.80 improved; `hmget` 0.923 -> 0.87
  probably improved. Not bisected.

**Wasm runtime.** Two runs agree to four digits on the geomean, and an
independent measurement at 01:20 (load 4-5, `run.mjs --perturb=8`,
this morning's memory-flip note) gave 0.893. Against the 11-16 table:
`matmul` 0.731 -> 0.468, `hmget` 1.054 -> 0.957, `tokenize` 0.875 ->
0.78..0.82, `hashmap` 1.023 -> 0.98 ahead; `parse_only` 0.888 -> 0.95 and
`sieve` 0.967 -> 1.02 behind (the perturbed copies at 01:20 put
`parse_only` at -11%..-5% against LLVM, so that row follows placement).

### What went on the card

| axis | on the card | from | why |
|---|---:|---|---|
| SPD | 0.882 (109) | native 0.873 (quiet 11-16) · wasm 0.890 (12-07) | wasm repeats and has a third confirmation; native geomean within its own spread |
| CMP | 0.991 (101) | 12-07 run 2; run 1 1.010, interleaved A/B 0.985 | the 11-16 backend still measures 0.926 today |
| MEM | 1.523 (70) | 12-07 run 2 | 12-06: 1.519 |
| SIZ | 1.514 (70) | 12-07, same bytes as 12-06 | |
| STK | 1.022 (98) | 12-07, same as 12-06 | |
| COR | 1.000 (100) | 11-16 crates tier 1 | no fresh correctness artifacts in this worktree |

Overall (30·109.1 + 15·100.7 + 10·69.7 + 10·70.1 + 15·98.4 + 20·100) /
100 = **96.6, shown as 97**. The 12-06 card was 97.2 with the stale CMP.
`parity.py`'s own summary says 96 (run 2) and 95 (run 1): it has no COR
input in this worktree and uses that run's native number.

`bench/history.tsv`: the 76 rows the two runs appended were discarded,
as on 12-06, because the native table was not replaced. The numbers are
in the table above.

## Not measured

- A size floor for `HOME_DATA` conversions (the fix suggested above), and
  the knob on the dsa wasm program. `ctime`'s wasm inputs were not built
  with the knob, so whether it does anything on any wasm build is open;
  on the wasm kernels it does nothing.
- Held-out cycles (`--no-cycles`): the exact counts decide here, and the
  machine was not quiet enough for a 0.01% question.
- Which commits cost the compile time, and which moved `chars_ascii` and
  `sortw`.
- The correctness suites (`harness/crates.py`, the fuzz suite, the UI
  suite) were not rerun.

## Raw outputs (not committed)

`target/placement/homedata-kernels.{log,err}`, `kernels.base-HOMEDATA.json`,
`homedata-{hmget,strwork}-raw.json`, `homedata-heldout.{log,err}`,
`exact/*.json`, the per-program `*.base-HOMEDATA.json`;
`target/v8prof/hd-{base,homedata}.wasm`; `target/parity/` (run 2,
`ctime-ab-1116.json`, `native-old1116.log`, `load-*.log`),
`target/parity-2026-12-07-run1/`, `target/parity-2026-12-06/`.
