# 2026-12-14: Wave 4 knobs measured, by-reference inline specialization

Lane `carbon/toml-syn-iropt`, on `origin/main` `fafffd2d`. Hosts: Linux
x86-64 (`big-vps`, `perf stat` `instructions:u`/`cycles:u`, minimum of N
interleaved runs, shared machine at load 1..9) and Windows x64 (wall time,
median and minimum of N interleaved trials). The bench is the 8-app
appbench; every variant below printed the same eight checksums as the LLVM
build on both hosts.

## The four inherited knobs: none flipped

All four were written default-off by the previous session. Per knob against
the same backend with nothing set (Linux, instructions exact to ~0.001%):

| knob | `.text` | instructions | verdict |
|---|---|---|---|
| `PLIRON_PARTINLINE_PEEK=1` | +2,528 B | syn_parse +0.27% (2458.22M -> 2464.83M), rest equal | off: a regression where it was meant to help |
| `PLIRON_DEADBACK=1` | identical binary | none | off: `fold_dead_backedges` runs only inside `simplify_fn`, which the default pipeline never calls (`PLIRON_INLINE_SIMP` is off) |
| `PLIRON_LICM_EXTCAP=1` | -16 B | none | off: nothing to show for it |
| `PLIRON_INLINE_SPECLEAF=3` | +3,056 B | toml_roundtrip -0.45% (1298.30M -> 1292.41M), rest equal | off, see below |

`SPECLEAF=3` is instruction-clean, but three separate cycle runs (minimum
of 9, 15, 15) put the binaries that carry it at hashbrown_100k +1.5%, +4.5%,
+6.1% and regex_search +1.0%, +1.0%, +0.8% against the base, with the
same executed instruction counts. A `SPECREF`-only binary in the last of
those runs read hashbrown 1.000x and regex 1.000x. Whether it is
placement or not, it is not a zero-regression flip, and the gain it added
on top of `SPECREF` (at 50) was 0.25% of toml's instructions.

`fold_dead_backedges` scanned every entry-block slot and its uses once per
loop header, and walked the dominator order once per header. It now spends
from one budget per call (`DEADBACK_WORK`, 65,536 units) and gives up when
that runs out. It still folds one loop per call; fix that before any flip.

## `PLIRON_INLINE_SPECREF` (default on)

Where toml_roundtrip loses (sampled, ours against LLVM's): the winnow
combinators that stay out of line. `toml_edit::parser::trivia::ws` is
`take_while(0.., (b' ', b'\t')).parse_next(input)`. LLVM's `ws` is a
26-instruction scan loop. Ours stored the range and the byte pair into a
stack slot, copied the slot, and called the 832-byte
`take_while::<(u8, u8)>::{closure}`, which re-decides `match (start, end)`
on every call. The inliner's remark at that site: `reject (score) n=2043
calls=12 cost=2283 t=380`. The constants reach the callee through memory,
and `spec_cost` keys on constant scalar arguments only.

Does inlining it pay? `PLIRON_INLINE_PROBE=<symbol substring>` (new,
measurement only) scores a callee as free: with the closure forced in, `ws`
is 138 bytes, `.text` shrinks by 240 B, toml_roundtrip -19.05M instructions
(-1.47%). So the folding happens after inlining; only the cost model was
blind.

The cost model now sees it in two halves (`pliron-ir-opt/src/inline_cost.rs`):

* `ref_consts`, caller side: the blocks that reach the call through
  single-successor jumps into single-predecessor blocks (an inlined
  constructor leaves a chain of them, its values passed as block
  parameters) are interpreted forward, at most 256 ops and 16 blocks.
  Integer ops over known values fold, a block parameter is its one
  incoming argument, and local slots are tracked byte by byte through
  constant stores, loads, constant-length `memcpy`/`memset` and loads and
  copies out of immutable globals (`constload`'s images). A slot loses its
  bytes when a call receives its address or once its address was stored.
  The result is the constant bytes behind each pointer argument, 64 per
  argument.
* `spec_cost_ref`, callee side: `cost_of`'s walk with those bytes as the
  initial contents behind the pointer parameters. A load of known bytes
  folds, a copy out of them into a local slot carries them, a store through
  the parameter or a call that receives it forgets them.

The inliner uses the specialized size only when it is at most
`PLIRON_INLINE_SPECREF_PCT` percent of the raw one (15), for callees over
the base limit and at most 4,096 raw ops (`PLIRON_INLINE_SPECREF_MAX`). It
is an estimate of what the simplifier folds after inlining and justifies no
transformation.

### Why 15%

The first version took any site whose specialized size was at most half.
`PLIRON_TRACE=pliron::specref=debug` over the appbench build: 872 sites
sized, 201 under half, and only 50 of those in toml, toml_edit or winnow;
regex-syntax had 74 (`Hir::class` into `dot`, the AST visitors),
regex-automata 39, tiny-skia-path 24 (`cubic_perp_ray`, 1,247 ops to 543,
into `cubic_stroke`). One exact instruction count per build:

| `PCT` | `.text` vs off | toml_roundtrip | tiny_skia_2d | regex_search |
|---|---|---|---|---|
| off | 3,255,287 B | 1298.30M | 205.946M | 3633.746M |
| 15 | -8,256 B | 1268.16M | 205.946M | 3633.744M |
| 25 | -1,632 B | 1268.16M | 205.949M | 3633.709M |
| 35 | +9,200 B | 1269.82M | 205.951M | 3633.669M |
| 42, 50 | +9,072 B | 1265.16M | 205.949M | 3633.650M |

At 15 the toml gain is 91% of the gain at 50, the binary is smaller than
without the feature, and the 33 symbols that change are all toml_edit's and
winnow's (fourteen winnow combinator bodies gone). Above 25 the growth is
in regex and tiny-skia functions that the benchmarks do not run measurably
(their counts move by a few thousand instructions).

A build with `SPECREF` (at 50) only in the toml crates, through a rustc
wrapper, has byte-identical tiny-skia and syn code to the base and reads
tiny_skia_2d -0.4% cycles and syn_parse +0.5M instructions: that is the
size of placement and data-alignment effects on this binary, with no code
change behind them.

### Final numbers

Linux, `PLIRON_INLINE_SPECREF=0` against the default, minimum of 15
(load 2.7):

| workload | instructions (M) off -> on | ratio | cycles | ours/LLVM instructions |
|---|---|---|---|---|
| syn_parse | 2458.23 -> 2458.50 | 1.0001 | 0.979 | 1.0705 |
| serde_json | 698.46 -> 698.46 | 1.0000 | 1.004 | 0.9955 |
| toml_roundtrip | 1298.30 -> 1268.16 | 0.9768 | 0.982 | 1.1233 -> 1.0972 |
| regex_search | 3633.74 -> 3633.74 | 1.0000 | 0.942 | 1.0516 |
| flate2_deflate | 1376.94 -> 1376.94 | 1.0000 | 0.996 | 1.0396 |
| sha256 | 4823.07 -> 4823.07 | 1.0000 | 1.007 | 1.0056 |
| tiny_skia_2d | 205.94 -> 205.95 | 1.0000 | 1.003 | 0.8994 |
| hashbrown_100k | 105.30 -> 104.74 | 0.9948 | 0.988 | 1.0795 |
| geomean vs LLVM | | | 1.0173 -> 1.0046 | 1.0318 -> 1.0281 |

Only toml_roundtrip's code changed. The cycle column for the other seven is
placement and machine noise, and so is most of the cycle geomean: without
regex_search's -5.8% it moves by about 0.3%, which is toml's share.
regex_search runs the same instructions at other addresses. Sampled
(`perf record -e cycles:u`), `regex_syntax::try_is_word_character` (a
binary search over the Unicode word table, a quarter of the workload) takes
695 samples when it starts at an address 32 mod 64 (the build with the knob
off, and main) and 596 at 48 mod 64 (the default build); a later build that
moved it back to 32 mod 64 (`PLIRON_INLINE_LEAN=20`, below) read 706 and
regex_search +6.8% cycles with an unchanged instruction count. That
lottery is worth 6% of regex_search on this machine and belongs to the x64
backend's function and loop alignment, not to this change.
hashbrown's instruction count varies by half a percent between runs of one
binary, and syn_parse's by about 0.6M. The appbench build took 32.8 s without the feature and
33.5 s with it (one run each, at 50). The binary built with the knob at `0`
is byte-identical to the one built before the code existed.

Windows (x86_64-pc-windows-msvc, wall time as a ratio to LLVM's,
`PLIRON_INLINE_SPECREF=0` -> default; every checksum equal to LLVM's in
every run), three interleaved runs of the same two binaries:

| run | toml median | toml min | hashbrown median | geomean median | geomean min |
|---|---|---|---|---|---|
| 11 trials | 1.036 -> 1.027 | 1.043 -> 1.002 | 1.111 -> 1.158 | 1.033 -> 1.035 | 1.036 -> 1.022 |
| 41 trials | 1.064 -> 1.054 | 1.031 -> 1.023 | 1.031 -> 1.065 | 1.031 -> 1.033 | 1.022 -> 1.024 |
| 31 trials | 1.043 -> 1.036 | 1.029 -> 1.024 | 1.069 -> 1.095 | 1.033 -> 1.040 | 1.021 -> 1.027 |

toml_roundtrip is 0.7..1.0% faster in every median. The geomean does not
follow because hashbrown_100k (a 13 ms workload) reads 2.4..4.2% slower in
the default build in every median. Its code is not what changed (on Linux
the 33 changed symbols are toml_edit's and winnow's), and the third run
timed a control next to the two: the same feature at
`PLIRON_INLINE_SPECREF_PCT=25` (same toml decisions, another layout) reads
hashbrown 1.035 and geomean 1.028, below the build with the feature off.
So on Windows this workload's time follows the layout of the binary by
about 3% either way, and this change drew the short straw; the next change
on this branch (`PLIRON_INLINE_LEAN`, below) redraws it. Logged as an iffy
call.

Windows `harness/gate.py` (debug build, 156 jobs): unit tests pass; four
jobs fail, none from this change (each reproduces with
`PLIRON_INLINE_SPECREF=0`, and on Linux the compiler built from
`origin/main` produces a byte-identical appbench to this branch's with the
knob off):

* `nopcopy`: the stanza's "off" leg ran without the knob, and
  `PLIRON_MEMCPYOPT_NOPCOPY` is in `DEFAULT_ON` since decb54af
  (2026-12-13). Fixed here: the off leg sets `=0`.
* `loopvec`, `poison:loopvec`: "no packed f64 emitted". Fails on
  `origin/main` on Linux too. `loopvec.rs` belongs to the x64 lane.
* `fuzzreg` seed 202817: `vendor/cranelift-codegen/src/context.rs:1436`
  (`stack_slot_byte_fwd`) `attempt to add with overflow`: `tot_off + w`
  after `tot_off` was built with `saturating_add`. A debug-build panic; in
  a release build the sum wraps negative and passes the `<= slot_sz` test.
  Vendored Cranelift belongs to the x64 lane.

`harness/rafuzz.py quick` on Windows: passed (ra2 leg, 4 x 1500 seeds, no
failure; the CLIF leg needs `target\release\clif-check`, which that tree
does not build).

## Iffy calls and what was not run

* Not measured: the held-out programs (`bench/heldout`), wasm, compile time
  beyond the one appbench build above, `harness/crates.py`.
* `SPECLEAF=3` left off on a cycles signal that may be placement.
* `SPECREF_PCT=15` is fitted to this bench: 25 gives the same toml count
  for 6.6 KB more code, 50 another 3.0M instructions for 17 KB.

## Wave 5: lean wrappers on x86-64 (`PLIRON_INLINE_LEAN_X64=32`, `PLIRON_INLINE_LEAN_DISC`)

main moved under this work (the x64 lane's waves 8 and 9, 7975a8c3); the
numbers from here on are on that base. The same three builds as above read
`toml_roundtrip` 1297.61M -> 1267.37M for `SPECREF` there.

### Where the next gap was

toml_roundtrip sampled against LLVM's build after `SPECREF` (1266.5M
against 1153.6M): the parser +80.9M, drop glue +37.1M
(`drop_glue::<RawVec<u8>>` 8.3M, `Decor` 7.9M, `ContextError` 5.3M),
serializing +22.7M, `malloc`/`free` +20.4M, maps and hashing +16.9M; ours
is ahead in `core::fmt` (-34.7M), libc's `mem*` (-25.4M) and the allocator
shims (-20.6M). The inliner's remarks list `drop_glue::<RawVec<u8>>`
refused at 5,534 sites with `n=63 calls=1 cost=83 t=64`; the function is
seven instructions.

### Knobs that already existed, on the 8 apps

Exact instructions (M), one run each, before the rebase; `.text` in bytes:

| build | .text | syn | serde | toml | regex |
|---|---|---|---|---|---|
| default (`SPECREF`) | 3,247,031 | 2458.50 | 698.46 | 1268.16 | 3633.74 |
| `PLIRON_INLINE_LEAN=16` | 3,236,103 | 2448.06 | 698.46 | 1264.05 | 3633.74 |
| `=20` (21, 22, 23: the same binary) | 3,236,295 | 2443.08 | 698.46 | 1264.03 | 3633.74 |
| `=24` | 3,258,999 | 2435.87 | 695.94 | 1271.67 | 3633.50 |
| `=32` | 3,257,063 | 2433.71 | 695.94 | 1268.86 | 3633.50 |
| `PLIRON_INLINE_GLUET=90` | 3,268,711 | 2447.22 | 695.73 | 1272.59 | 3633.76 |
| `PLIRON_INLINE_GLUET=128` | 3,290,999 | 2433.08 | 697.55 | 1274.34 | 3633.75 |
| `PLIRON_INLINE_LEANCOST_FP=0` | 3,255,895 | 2450.62 | 698.46 | 1264.17 | 3881.14 |
| `PLIRON_INLINE_PROBE` on the `RawVec<u8>` glue | 3,245,143 | 2461.37 | 698.68 | 1273.77 | 3633.76 |

flate2, sha256 and tiny_skia do not move in any row. `LEANCOST_FP=0` costs
regex 6.8%. `PLIRON_INLINE_SIMP` cannot be measured on this bench as built:
`simplify_fn` returns at once in a unit with debug info, and the appbench
profile keeps line tables (which is also why `PLIRON_DEADBACK` read "no
change").

Every row that inlines the `RawVec<u8>` glue (24 lean ops) wins syn and
serde and loses toml. Forcing only that callee in (the probe) shows why it
is not the glue itself: `drop_glue::<RawVec<u8>>` goes from 7.6M to 0 and
`drop_glue::<String>` from 0.8M to 7.7M, `memmove` +5.8M, `Key::clone`
+4.7M, and `Value::decorated` appears as a function (3.9M).

### What happened to `Value::decorated`

`PLIRON_TRACE=pliron::inline=debug`, toml_edit, `LEAN=20` against `24`:

    parse_keyval -> Value::decorated: n=175 calls=9 cost=355 t=360: accept     (20)
    parse_keyval -> Value::decorated: n=207 calls=9 cost=387 t=360: reject     (24)

The 32 ops come from three levels down. At 20, `drop_glue::<RawString>` is
44 ops and four calls, over its threshold, lean at 8, so it goes into
`drop_glue::<Option<RawString>>` as a lean wrapper and that function scores
as before (9 ops). At 24 the `String` glue under it has become lean as
well and is inside it; with that discount `drop_glue::<RawString>` scores
13 ops and one call, `cost=24`, passes the plain test, is therefore not
looked at as a wrapper, and its caller pays 12 ops for it:
`Option<RawString>` 9 -> 21, `drop_glue::<Decor>` 51 -> 87,
`Value::decorate` 78 -> 102, `Value::decorated` 175 -> 207. A wrapper's
standing depended on what had been inlined into it.

(The first guess was that a clone is bigger than its callee. It is not:
across toml_edit every lean clone measured exactly the callee's count, 63
or 158 ops. That knob never changed a binary and is not in the tree.)

### `PLIRON_INLINE_LEAN_DISC`

`State::lean_discount` carries two more counts per function: the lean ops
and lean calls its inlined wrappers added beyond the calls they replaced.
The leanness test takes a callee's `lean_cost` less those, and runs for a
callee that passes the plain score too when it has such a discount. Exact
instructions (M) on the rebased tree, one run each:

| build | .text | syn | serde | toml | regex | tiny_skia |
|---|---|---|---|---|---|---|
| `LEAN=0` | 3,243,511 | 2458.56 | 698.33 | 1267.37 | 3585.76 | 205.90 |
| `LEAN=20` | 3,232,903 | 2441.91 | 698.33 | 1263.69 | 3585.76 | 205.87 |
| `LEAN=20` + `DISC` | 3,238,471 | 2413.28 | 698.33 | 1264.64 | 3585.76 | 205.87 |
| `LEAN=24` | 3,255,495 | 2434.71 | 695.81 | 1271.27 | 3585.53 | 205.85 |
| `LEAN=24` + `DISC` | 3,266,183 | 2413.24 | 694.48 | 1258.42 | 3585.57 | 205.85 |
| `LEAN=32` | 3,253,687 | 2432.54 | 695.81 | 1268.45 | 3585.53 | 205.85 |
| `LEAN=32` + `DISC` | 3,266,599 | 2412.68 | 694.48 | 1258.42 | 3585.57 | 205.85 |
| `LEAN=48` + `DISC` | 3,266,999 | 2412.36 | 694.48 | 1258.42 | 3585.57 | 205.85 |

32 with `DISC` is the default on x86-64: the whole `RawVec` glue family is
in (the `u8` one sits exactly at 24), and nothing moves above it. The
default is `PLIRON_INLINE_LEAN_X64`, read only when `PLIRON_INLINE_LEAN` is
unset, because the aarch64 held-out programs have a measurement for 32
only (without `DISC`), and pulldown-cmark lost there.

### Final numbers, Linux

`PLIRON_INLINE_SPECREF=0 PLIRON_INLINE_LEAN=0` (what main builds: the
appbench binary is byte-identical to one built by the compiler without any
of this code), `PLIRON_INLINE_LEAN=0`, and the default. Minimum of 15,
8/8 checksums equal to LLVM's on every side; the machine was busy (load 7
to 10).

| workload | instructions (M): main -> `SPECREF` -> default | default / main | cycles, default / main | ours/LLVM instructions |
|---|---|---|---|---|
| syn_parse | 2458.28 -> 2458.56 -> 2412.65 | 0.9814 | 0.9775 | 1.0704 -> 1.0505 |
| serde_json | 698.33 -> 698.33 -> 694.48 | 0.9945 | 1.0047 | 0.9954 -> 0.9899 |
| toml_roundtrip | 1297.61 -> 1267.37 -> 1258.41 | 0.9698 | 0.9772 | 1.1227 -> 1.0888 |
| regex_search | 3585.76 -> 3585.76 -> 3585.57 | 0.9999 | 1.0108 | 1.0377 |
| flate2_deflate | 1358.61 -> 1358.61 -> 1358.61 | 1.0000 | 1.0011 | 1.0258 |
| sha256 | 4823.07 -> 4823.07 -> 4823.07 | 1.0000 | 0.9995 | 1.0056 |
| tiny_skia_2d | 205.89 -> 205.90 -> 205.85 | 0.9998 | 1.0031 | 0.8990 |
| hashbrown_100k | 105.43 -> 105.25 -> 105.24 | 0.9982 | 1.0188 | 1.0846 |
| geomean vs LLVM, instructions | 1.0284 -> 1.0252 -> 1.0211 | 0.9929 | | |
| geomean vs LLVM, cycles | 1.0060 -> 1.0124 -> 1.0050 | | 0.9990 | |

No workload executes more instructions. `.text` 3,251,719 -> 3,243,511 ->
3,266,599 (+14,880 B over main, +0.46%). In cycles the two workloads whose
code changed most are 2.3% faster each and the geomean keeps a tenth of a
percent: regex_search (+1.1% here, +3.3% in the run before with `LEAN=20`,
+2.3% for `SPECREF` alone, on unchanged instruction counts) and
hashbrown_100k (+1.9%; +4.4% for the `SPECREF`-only build whose hashbrown
code is main's) pay it back in placement. See the `try_is_word_character`
note above: the cycle geomean on this machine will not report an inliner
change honestly until the x64 backend's alignment stops moving regex by 3
to 6%.

### Final numbers, Windows

x86_64-pc-windows-msvc, wall time as a ratio to LLVM's, 31 interleaved
trials of four binaries built by the final compiler, 8/8 checksums equal to
LLVM's on every side:

| workload (LLVM ms) | main | `SPECREF` only | `SPECREF` + `LEAN=20` | default |
|---|---|---|---|---|
| syn_parse (348) | 0.983 | 0.991 | 0.976 | 0.969 |
| serde_json (24) | 0.948 | 0.945 | 0.950 | 0.932 |
| toml_roundtrip (119) | 1.053 | 1.049 | 1.025 | 1.034 |
| regex_search (186) | 1.018 | 1.018 | 0.985 | 0.983 |
| flate2_deflate (170) | 1.067 | 1.063 | 1.059 | 1.062 |
| sha256 (42) | 0.996 | 0.995 | 0.997 | 0.997 |
| tiny_skia_2d (12) | 1.088 | 1.093 | 1.083 | 1.090 |
| hashbrown_100k (13) | 1.059 | 1.012 | 1.015 | 1.038 |
| geomean, medians | 1.026 | 1.020 | 1.010 | 1.012 |
| geomean, minima | 1.040 | 1.046 | 1.031 | 1.030 |

Medians. Against main the default is faster on syn (-1.4%), serde (-1.7%),
toml (-1.8%), regex (-3.4%) and hashbrown (-2.0%), and within 0.5% on the
other three. The three workloads under 25 ms move by 3 to 5% between
binaries whose code for them is the same (hashbrown 1.059 and 1.012 in the
first two columns), and so does regex_search between layouts, as on Linux:
the regex column is not a code change. The run before the rebase
(31 trials, `SPECREF` + `LEAN=20` against main) read geomean 1.028 ->
1.021 in medians and 1.027 -> 1.010 in minima.

### Checks (Wave 5, on 7975a8c3)

* Linux, release: `cargo test -p pliron-ir-opt -p pliron-cfg` (117 lib
  tests, 17 in `carbon_toml_syn`, 5 cfg), `cargo test -p pliron-clif-opt
  --test carbon_toml_syn` (7), the `nopcopy` stanza: all pass.
* Byte identity: the default build equals the `LEAN=32` + `DISC` row of the
  sweep, and the build with both knobs off equals the one made before the
  `DISC` code existed.
* Windows `harness/gate.py` (debug, 155 jobs): 152 ok, unit tests
  included; `nopcopy` passes again (72d30697). The three failures are
  main's and were left alone as another lane's files:
  `loopvec` and `poison:loopvec` ("no packed f64 emitted"; they fail on a
  pure main build on Linux too), and `fuzzreg` seed 202817, an `attempt to
  add with overflow` in the vendored `stack_slot_byte_fwd`
  (`vendor/cranelift-codegen/src/context.rs:1452`, `tot_off + w` after a
  `saturating_add`; a debug-build panic), which fails the same way with
  `PLIRON_INLINE_SPECREF=0 PLIRON_INLINE_LEAN=0 PLIRON_INLINE_LEAN_DISC=0`.
* Windows `harness/rafuzz.py quick`: passed (ra2 leg, 4 x 1,500 seeds; the
  CLIF leg needs a release `clif-check` that lane tree does not build).

## Iffy calls and what was not run (Wave 5)

* `.text` grows 0.46% over main for the lean wrappers.
* The cycle geomean on Linux moves by 0.1%, inside its placement noise; the
  claim rests on instruction counts and on Windows wall time.
* x86-64 only, by where it was measured. Not run: the held-out programs,
  wasm, `harness/crates.py`, compile time.
* `PLIRON_INLINE_LEAN_DISC` is on for every target but does nothing without
  a lean threshold.

## Wave 6: `unreach`'s constant-edge threading on x86-64 (`PLIRON_UNREACH_PHI_X64`)

d4e85712 (the opt-in knobs and the test), then the cfg flip.

### How the gap was found

Sampling `instructions:u` without precision put +90M on `malloc` and
`cfree` for syn_parse. Uprobe counts of `malloc`, `cfree`, `realloc` and
`_int_*` were equal in both builds: the event skids about ten instructions
into whatever is called next. `instructions:upp` (PEBS works on this
i7-7700) and then callgrind (valgrind 3.27.1 through nix; exact, and not
disturbed by the other lanes' load) replaced it. The scripts live on
big-vps: `/root/carb-toml-cg.sh WORKLOAD NAME...`,
`/root/carb_toml_cgdiff.py A.out B.out [N] [--file]` (per symbol or per
source file) and `/root/carb_toml_cgline.py A.out B.out FILE` (per line,
call lines left out).

Per source line, `core/src/str/validations.rs` and `str/iter.rs` stood out:
`next_code_point` reads a continuation byte as
`*bytes.next().unwrap_unchecked()`. `Iter::next` yields `p == end ? null :
p`, and `unwrap_unchecked` is `match self { Some(v) => v, None =>
unreachable_unchecked() }`. LLVM drops the end test. Ours kept a `cmov`
chain per byte (`cmp p, end; cmove p, 0` and a test of the result), and
syn's `peek_punct`, which loops over `chars()`, pushed six registers where
LLVM's pushes two.

`unreach::thread_const_edges` already removes exactly this: an edge whose
constants decide a `brif` toward the block that only traps with
`unreachable` is sent into the trap, and the branch that chose the edge
goes with it. It ran on wasm only (`PLIRON_UNREACH_PHI`, 2026-11-16; "native
was not timed").

### The knobs

`unreach::modes(wasm, x64, on)` is now the one place that says which half
of `unreach` a target runs:

| knob | what | syn | others |
|---|---|---|---|
| `PLIRON_UNREACH_PHI_X64=1` | constant-edge threading | 2412.68 -> 2369.49 (-1.79%) | regex 3585.57 -> 3585.51, the rest identical |
| + `PLIRON_UNREACH_FOLD_NATIVE=1` | wasm's dominated-compare fold | 2369.47 | none |
| + `PLIRON_UNREACH_EARLY_NATIVE=1` | `vrp0` + `unreach0` first in the pipeline | 2359.45 | serde_json +0.14%, regex_search +1.0% |
| + `PLIRON_VRP2_NATIVE=1` | the late range pass | | flate2_deflate +3.5% |

Linux x86-64, exact instructions (M), single runs. Only the first row has
no loser; the other three stay opt-in. `.text` 3,266,599 -> 3,257,815
(-8,784 B). A scratch `chars().filter(..).count()` loop compiles to LLVM's
shape with the knob (no `cmov`, no push).

### Final numbers

Linux, minimum of 15, 8/8 checksums equal to LLVM's:

| workload | instructions (M): `=0` -> default | ours/LLVM |
|---|---|---|
| syn_parse | 2412.66 -> 2369.47 (-1.79%) | 1.0505 -> 1.0317 |
| serde_json | 694.48 -> 694.48 | 0.9899 |
| toml_roundtrip | 1258.42 -> 1258.42 | 1.0888 |
| regex_search | 3585.57 -> 3585.51 | 1.0376 |
| flate2_deflate | 1358.60 -> 1358.61 | 1.0258 |
| sha256 | 4823.07 -> 4823.07 | 1.0056 |
| tiny_skia_2d | 205.85 -> 205.85 | 0.8990 |
| hashbrown_100k | 105.04 -> 105.23 | 1.0804 -> 1.0824 |
| geomean vs LLVM | | 1.0206 -> 1.0185 |

hashbrown_100k's code is the same in both builds (it reads between 104.7
and 105.7 from run to run: its table addresses change the probe lengths).
No cycle numbers this time: the machine went from load 5 to 16 during the
15 repetitions (other lanes' builds) and the wall-time columns came out
between 0.80x and 1.24x for workloads whose code did not change.

Windows, wall time over LLVM's, 31 interleaved trials, 8/8 checksums equal.
`before` is the Wave 5 default built by an older copy of the same compiler
source: the same code as `off`, there to show the noise.

| workload (LLVM ms) | `PLIRON_UNREACH_PHI_X64=0` | default | before |
|---|---|---|---|
| syn_parse (349) | 0.968 | 0.961 | 0.970 |
| serde_json (24) | 0.946 | 0.932 | 0.944 |
| toml_roundtrip (119) | 1.019 | 1.012 | 1.019 |
| regex_search (184) | 0.985 | 0.989 | 0.985 |
| flate2_deflate (169) | 1.066 | 1.059 | 1.068 |
| sha256 (42) | 0.996 | 0.999 | 0.999 |
| tiny_skia_2d (12) | 1.109 | 1.114 | 1.106 |
| hashbrown_100k (14) | 1.011 | 0.987 | 1.041 |
| geomean, medians | 1.011 | 1.005 | 1.015 |
| geomean, minima | 1.031 | 1.022 | 1.033 |

### Checks (Wave 6, on 7975a8c3)

* Linux, release: `cargo test -p pliron-clif-opt --test carbon_toml_syn`
  (8, the new one included), `--lib unreach`, `-p pliron-ir-opt`,
  `-p pliron-cfg`: all pass. The new test asserts both halves: without the
  threading the `brif` stays, with it no `brif` is left and the verifier
  accepts the function.
* Byte identity: the default build equals the `PLIRON_UNREACH_PHI_X64=1`
  row of the sweep, and `=0` equals the Wave 5 default.
* A corpus recorded from the appbench build (10,859 functions), replayed
  with `PLIRON_VERIFY=full clif-check report --check` with the knob on and
  off: 9,711 `ok`, 1,122 `inconclusive`, 26 `parse` both times, no
  mismatch and no verifier failure.
* Windows `harness/gate.py` (debug, 156 jobs): 152 ok; the three failures
  are the ones Wave 5 lists (`loopvec`, `poison:loopvec`, `fuzzreg` seed
  202817), all main's. `harness/rafuzz.py quick`: passed.
* Not run: the held-out programs, wasm (unchanged: the knob is read for
  native targets only), `harness/crates.py`, compile time.

### What the exact profile says is left (syn_parse)

Callgrind, LLVM 2334.0M against ours 2408.2M after this wave (+74.2M).
Inclusive, by phase:

| phase | LLVM | ours | |
|---|---|---|---|
| `TokenStream::from_str` (proc-macro2's lexer) | 488.4 | 588.5 | +100.1 |
| `File::parse` (syn's parser) | 1368.6 | 1323.2 | -45.4 |
| `TokenBuffer::new2` | 190.1 | 189.1 | -1.0 |
| rest of `parse_file` (drops) | 155.9 | 163.0 | +7.1 |
| outside `parse_file` | 130.5 | 143.8 | +13.3 |

The whole gap is the lexer; the parser proper is ahead. Inside the lexer
(a second callgrind run that collects only under
`proc_macro2::parse::token_stream`):

* `leaf_token` tries `literal` first for every token, and
  `literal_nocapture` tries `string`, `byte_string`, `c_string`, `byte`,
  `character`, `float` and `int` in turn. LLVM has one 9.9 KB `literal`
  with all of them inside (36.4M). We keep `string` (17.2M), `int`
  (15.0M), `float` (13.8M) and `byte_string` (11.3M) as calls from
  `literal_nocapture` (27.4M) under `literal` (12.5M): 97.2M. Each of the
  four fails on its first byte nearly every time and pays six pushes, a
  frame and the pops to say so.
* `doc_comment` runs first in every iteration of `token_stream`'s loop and
  fails unless the input starts with `/`: 34.5M, about 35 instructions a
  call.
* Force-inlining them is not the answer for us:
  `PLIRON_INLINE_PROBE=11proc_macro25parse` (every lexer function free at
  every site) is syn +3.4%, and `PLIRON_INLINE_FREEFRAME=0`, `=2400` and
  `=1000000` are each syn +0.5% (toml -0.7% to -1.0%, which is the reason
  the cap exists as a trade).
* What does work, measured by hand: a patched copy of proc-macro2 that
  tests the first byte at the call site before calling `string`,
  `byte_string`, `float`, `int` (-58.2M) and `doc_comment` (-29.5M more)
  is 2368.7M -> 2281.1M, **-3.70%**, 0.993x of LLVM's unpatched build (LLVM
  itself gains 0.7% from the same patch). That is partial inlining of a
  callee's side-effect-free prefix; the next wave builds it.

### The flip (`PLIRON_NN_KOFF=1` in `DEFAULT_VALUES`), and its checks

On 7975a8c3 + this lane, with `("PLIRON_NN_KOFF", "1")` in
`DEFAULT_VALUES`:

* Linux: `cargo test --release -p pliron-clif-opt -p pliron-cfg -p
  pliron-ir-opt`, 312 suites, all pass. The default build is
  byte-identical to the opt-in `=1` build, and `PLIRON_NN_KOFF=0` to Wave
  8's default. 8/8 checksums. Eight symbols differ between the two:
  `appbench::bench_hashbrown`, `syn::parse_file`, four of
  `syn::lit::value::parse_lit_*`, regex-syntax's
  `Extractor::extract_concat` and a `Vec<FollowEpsilon>::extend_trusted`.
* Linux, 15 interleaved reps (load 5 to 14, so the times are soft):
  instructions as in the table above; cycles, geomean against LLVM
  1.0008 -> 0.9969; wall time (minimum) 0.9961 -> 0.9937, hashbrown_100k
  0.984 -> 0.980. toml_roundtrip and flate2_deflate, whose code is
  identical, read +1.0% and +0.7% in the same run.
* Windows `gate.py`: 152 of 156 jobs ok; the three failures are main's
  (`loopvec`, `poison:loopvec`, `fuzzreg` seed 202817).
  `rafuzz.py quick` passed.
* Windows wall time, X/LLVM, 31 interleaved trials, 8/8 checksums. `off
  (again)` is Wave 8's build, the same code as `off`:

| workload | off, median | on, median | off (again), median | off, min | on, min | off (again), min |
|---|---|---|---|---|---|---|
| syn_parse | 0.969 | 0.969 | 0.974 | 0.962 | 0.962 | 0.962 |
| serde_json | 0.947 | 0.962 | 0.957 | 0.973 | 0.990 | 0.975 |
| toml_roundtrip | 1.011 | 1.028 | 1.019 | 1.004 | 0.995 | 0.998 |
| regex_search | 0.986 | 0.987 | 0.984 | 0.988 | 0.988 | 0.989 |
| flate2_deflate | 1.072 | 1.068 | 1.072 | 1.078 | 1.074 | 1.077 |
| sha256 | 1.000 | 0.993 | 0.995 | 1.001 | 1.001 | 1.000 |
| tiny_skia_2d | 1.107 | 1.123 | 1.106 | 1.148 | 1.142 | 1.137 |
| hashbrown_100k | 1.068 | 1.080 | 1.064 | 1.038 | 1.039 | 1.034 |
| geomean | 1.019 | 1.025 | 1.020 | 1.022 | 1.022 | 1.020 |

**Iffy call, logged.** Windows does not show the gain: hashbrown_100k's
minimum is 1.038x off and 1.039x on, and its median reads 1.2% slower
with the knob on. The medians of serde_json, toml_roundtrip and
tiny_skia_2d move 1.4 to 1.7% the same way in that run, and their code
is byte for byte the same, so the medians of this run do not resolve a
1% change in either direction; the minima agree to 0.1% on every
workload but serde_json (identical code) and toml_roundtrip (identical
code, 0.9% faster). Flipped on what is exact: 1.3M fewer instructions
per run of the hashbrown workload on Linux, a compare and a branch
removed from the lookup loop, no function larger. If a later Windows run
shows hashbrown_100k slower by more than a build's spread,
`PLIRON_NN_KOFF=0` is the first thing to try.

Not run for the flip: Linux `test.sh`, `harness/crates.py`, the held-out
programs, wasm, aarch64, compile time.

### For the x64 lane (not this lane's files)

* `__rust_alloc` and `__rust_dealloc` are `sub rsp, 8; add rsp, 8; jmp`
  where LLVM's are one `jmp`: +19.3M on syn_parse, +4.9M on
  toml_roundtrip.
* winnow's `take_till1` loop (toml, 53M): `mov rax, [rsp]` twice per byte
  for a value only the exits read, `mov rbx, rcx` before the latch's `je`
  for the exit's block parameter, and the latch ends `je exit; jmp top`
  instead of falling into the header.
* hashbrown_100k: the probe stride lives at `[rsp+8]` while values that
  are only live through the loop keep registers; a `movzx` after
  `pmovmskb`; the control pointer reloaded twice after byte stores.
* toml's `TomlStringBuilder::new`, `write_toml_value` and
  `TomlKeyBuilder::new` match a byte with eight conditional branches where
  LLVM has a jump table. `PLIRON_SWITCH_GCC=1,PLIRON_SWITCH_GCC_MAX=0` is
  mixed on the 8 apps: regex -1.8%, toml -0.47%, serde +0.7%, syn +0.6%.
* Shrink-wrapping puts the saves at the nearest common dominator of the
  blocks that need them: `proc_macro2::parse::string` tests the length
  ahead of its pushes but the first byte behind them, because both arms
  after that test need a frame, and `float` materializes a constant into
  `r15` in its entry block.
* `rustc` emits `assume(tag != dataful_niche)` for a niche-encoded enum
  whose dataful variant sits inside the niche range; native drops every
  `assume` (`src/intrinsic.rs`, wasm only), so `drop_glue::<Decor>` keeps
  one compare LLVM does not have.

## Wave 7: fast-path partial inlining (`PLIRON_FASTPATH`), and `PLIRON_INLINE_LEAN_FANIN`

Both opt-in in this section. Base: Wave 6's default (`z0` below).

### `PLIRON_INLINE_LEAN_FANIN` (opt-in, no default)

`RawVecInner::deallocate` (59 raw ops, `cost=79 t=320`) passes the plain
score and is then `reject (fanin)` at 1,234 sites, so the lean-wrapper
test never saw it. `=1` runs that test for a callee only `fanin` would
refuse, `=2` for every callee. Exact instructions (M), Linux:

| | text | syn | serde | toml | regex | flate2 |
|---|---|---|---|---|---|---|
| default | 3,257,815 | 2369.46 | 694.49 | 1258.44 | 3585.51 | 1358.61 |
| `=1` | 3,264,807 | 2366.61 | 694.49 | 1258.43 | 3585.51 | 1358.61 |
| `=2` | 3,436,247 | 2368.11 | 686.45 | 1268.93 | 3863.25 | 1395.21 |

`=1` is -0.12% on syn for +7.0 KB: not worth the size. `=2` trades.

### The idea

Wave 6 left "partial inlining of fail-fast prefixes (-3.7% by hand)" for
syn. proc-macro2's `literal_nocapture` tries `string`, `byte_string`,
`float` and `int` in turn on every token; each is 1,300 to 4,400 ops,
stays a call, and says no nearly every time. The same shape is all over
hand-written parsers.

The transform (`pliron-ir-opt/src/fastpath.rs`, inside `partinline::run`):
a callee's *fast-path region* is the blocks, reached from its entry, that
only read memory and write the callee's own slots, and from which a
`return` is reachable without entering a block twice. The region is cloned
in front of the call (`inline::inline_prefix`: `inline_call` with a block
subset; edges out of the subset, and edges that would close a cycle, go to
a block holding the original call). A clone that reaches a `return` has the
call's result and skips it; one that leaves the region runs the call, which
starts over. Exact for any region; picking regions and sites is cost only.

### What it took to get a win (each measured)

1. First version: regions cut down to the cheapest entry-to-`return` paths
   under a raw op budget of 160, every caller with two sites. syn -1.03%,
   but regex +1.25% and (every site) flate2 +12.4%.
2. Lexer-only probe (`PLIRON_FASTPATH_FNS=proc_macro25parse`): the rewritten
   callers were partly xcgu *copies*, which are discarded; in the caller's
   home CGU a big callee has no body. With proc-macro2 at
   `codegen-units = 1` all eight lexer sites were real and syn moved only
   -0.39%: a region cut short (`string`: its nearest `return`) answers
   "no" only for the first of the callee's several tests and then calls it
   anyway.
3. **Whole regions or none**, sized by what is left after the passes
   behind this one (`fastpath::weight`: slot traffic, markers, address
   arithmetic and casts free). The four scanners are 72, 291, 347 and 817
   such ops (285 to 2,507 raw). Found by a walk *back* from the `return`s:
   forward from the entry the walk took every block up to the first call
   on each path and ran out of its block budget inside `float`.
   Lexer-only, budget 2,000: syn 2369.92 -> 2309.77 (-2.5%).
4. Sites: the regressions were all sites where the callee usually does its
   work. regex-automata's `search_imp` calls `LookMatcher::is_word_*` from
   the arms of a `match` in its loop (two sites, same arguments, each
   reached from the other only round the loop); miniz_oxide's
   `compress_inner` calls `compress_fast`/`compress_normal`. The shape that
   is likely to fail is the *alternation*: two sites of one caller that
   take the same argument (a load is the address it reads), the second
   tried only after the first and only sometimes. First cut: one reached
   from the other without a loop back edge. Final rule (below): the
   first's block dominates the second's, and the function can return from
   the first without passing the second.

Also fixed on the way, with the unit test extended and checked to fail
without the fix: the cleanup after a clone erased lifetime markers in the
caller's own continuation block (it was handed that block along with the
clones).

### Numbers (Linux x86-64, exact instructions, M; `.text` bytes)

Final shape. Modes: `=1` alternation sites, `=2` any caller with two
sites, `=3` every site. sha256 4823.07, tiny_skia 205.85 and hashbrown
(105.2 to 105.6 run to run) are the same in every row but the last, where
tiny_skia is 205.94. Every build's eight checksums match LLVM's.

| | text | syn | serde | toml | regex | flate2 |
|---|---|---|---|---|---|---|
| default | 3,257,815 | 2369.49 | 694.48 | 1258.42 | 3585.51 | 1358.61 |
| `=1`, `OPS=100` | 3,262,071 | 2366.79 | 694.49 | 1258.42 | 3585.51 | 1358.61 |
| `=1`, `OPS=200` | 3,264,695 | 2347.91 | 694.48 | 1258.42 | 3585.51 | 1358.61 |
| `=1`, `OPS=400` (and 600) | 3,270,279 | 2336.37 | 694.48 | 1258.42 | 3585.51 | 1358.61 |
| **`=1`, `OPS=1000`** (and 3000) | 3,270,087 | 2328.49 | 694.48 | 1258.42 | 3585.51 | 1358.61 |
| `=1`, `OPS=1000`, `SITES=8` | 3,296,663 | 2328.36 | 694.48 | 1258.42 | 3585.51 | 1357.40 |
| `=2`, `OPS=400` | 3,312,919 | 2322.96 | 700.07 | 1261.80 | 3806.55 | 1357.99 |
| `=3`, `OPS=400` | 3,333,351 | 2324.07 | 700.66 | 1263.24 | 3806.74 | 1527.05 |

`=1` with the 1,000-op budget: syn_parse -1.73% (1.032x -> 1.014x LLVM),
nothing else moves, `.text` +12.3 KB (+0.38%). `=2` and `=3` trade
(regex +6.2%, flate2 +12.4%) and stay probes.

### The flip that was not made

`PLIRON_FASTPATH_X64=1` was put in `DEFAULT_VALUES` and checked as a
default. Linux (15 reps, minimum, 8/8 checksums): syn_parse 2369.46 ->
2328.49 (-1.73%), the other seven identical or within hashbrown's
run-to-run noise; the default build byte-identical to the swept `=1`
build and `PLIRON_FASTPATH=0` byte-identical to the build before the
flip. Windows `gate.py` 152 of 156 jobs ok, the three failures (`loopvec`,
`poison:loopvec`, `fuzzreg` seed 202817) the same as main's;
`rafuzz.py quick` passed.

Windows wall time said no. X/LLVM, median of 31 interleaved trials, three
runs (`off` is `PLIRON_FASTPATH=0`; `lex` and `rx` limit the sites to
callees in proc-macro2 and in the regex crates with
`PLIRON_FASTPATH_FNS`; `dom` is the final alternation rule below):

| run | variant | syn | serde | toml | regex | flate2 | hashbrown | geomean |
|---|---|---|---|---|---|---|---|---|
| 1 | off | 0.963 | 0.935 | 1.018 | 0.989 | 1.061 | 1.087 | 1.019 |
| 1 | `=1` | 0.958 | 0.926 | 1.021 | 1.015 | 1.063 | 1.066 | 1.018 |
| 2 | off | 0.961 | 0.989 | 1.018 | 0.994 | 1.064 | 1.075 | 1.027 |
| 2 | `=1` | 0.959 | 0.974 | 1.028 | 1.027 | 1.063 | 1.077 | 1.031 |
| 2 | `=1` lex | 0.965 | 0.980 | 1.039 | 0.989 | 1.058 | 1.144 | 1.036 |
| 2 | `=1` rx | 0.961 | 1.001 | 1.066 | 1.020 | 1.068 | 1.061 | 1.037 |
| 3 | off | 0.965 | 0.949 | 1.025 | 0.984 | 1.063 | 1.086 | 1.018 |
| 3 | `=1` | 0.960 | 0.943 | 1.025 | 1.010 | 1.067 | 1.064 | 1.020 |
| 3 | `=1` dom | 0.972 | 0.958 | 1.032 | 1.019 | 1.073 | 1.067 | 1.025 |

* syn_parse gains nothing measurable (0.5% at best, inside the spread of
  one variant across runs), against -1.73% of its instructions on Linux.
* regex_search is 2.6 to 3.5% slower in every run with the regex crates'
  sites in (and not with proc-macro2's alone), minima too. Linux counts
  the same instructions for it to the last digit, so the sites do not run
  in the search; what changes is where the search loop lands. That is the
  placement sensitivity already on the x64 lane's list, but a default has
  to be judged on what it measures, and this one measures a loss on the
  host where time is the metric.

So no default. The rule was then tightened on the theory that
`search_imp`'s sites were the cause: its two inlined copies of the
look-around `match` follow one another without a loop, so every arm of the
first "reaches" every arm of the second. An alternation is now two sites
sharing an argument where the first's block *dominates* the second's and
a `return` is reachable from the first without entering the second
(`fastpath::alternation`, `returns_avoiding`; budgets `ALT_SITES`,
`ALT_PAIRS`, `ALT_WALK`). `a(x); b(x)` in a row and the arms of a `match`
are out. Sites on the 8 apps 113 -> 71, none left in `search_imp`. Linux:
syn_parse 2328.26 (-1.74%), the other seven unchanged, `.text` 3,270,823
(+13.0 KB). Run 3's `dom` row is that rule: regex is still slow on
Windows, so the theory was wrong, and the remaining regex-crate sites
(regex-syntax's parser, `has_disjoint_class_separator`, `minimize`) only
run while the pattern is compiled. `PLIRON_FASTPATH` stays opt-in with
the tighter rule.

To make it a default: a Windows build where regex_search does not move
(the x64 lane's loop alignment work may settle it), or sites limited to
callers that are hot in a profile.

## Wave 8: a leaf under an inlined dispatch (`PLIRON_INLINE_SPECREF_LEAN`)

toml_roundtrip was 1.089x LLVM's instructions, +102.9M by callgrind. The
largest single piece: winnow's `take_till1::<take_while<BASIC_UNESCAPED
set>>`, 52.98M as a function of its own, called from toml_edit's
`basic_chars` for every run of plain string bytes. It reads its nine set
bytes through the closure pointer on each call. LLVM has the same loop
inlined (47.5M), with the same run-time compare chain.

### Why it was a call

`PLIRON_INLINE_SPECREF` (Wave 4) sizes a callee by the constants a site
passes by reference and takes it when 15% is left: the `take_while`
closure, a `match (start, end)` over four scan loops. That leaves the
chosen scan loop as a call inside the inlined dispatch:
`reject (score) n=878 calls=2 warm=0/867 cost=918 t=320 lean=310`. No
dispatch is left in it for a constant to fold, so the 15% rule says
nothing, and `ref_consts` did not even find the bytes: the call now sits
behind the dispatch's conditional branches, and the scan back stopped at
the first one.

Probes first (`PLIRON_INLINE_PROBE`, exact instructions, M):

| | toml | note |
|---|---|---|
| default | 1258.42 | |
| probe `take_till1` | 1257.78 | moves into `TryMap::parse_next`, still 51.3M |
| probe the whole `take_while` chain | 1238.70 | -1.57%, `.text` -2 KB |
| `PLIRON_INLINE_LEANCOST_FP=0` | 1251.40 | regex_search +6.7%, `.text` +20 KB |
| `PLIRON_XCGU_SIZE=100` / `200` | 1256.83 / 1258.48 | serde_json +2% |
| `PLIRON_INLINE_ONCE=2` / `3` | 1273.31 / 1272.17 | flate2 +3%, tiny_skia +37..50% |

### The rule

A callee with no warm call, at a site that passes it constants by
reference, is scored by its lean size at that site
(`inline_cost::lean_cost_ref`: slot traffic, markers and jumps free, the
site's constants folded) when its raw count missed the threshold. Under
the knob the constant scan (`ref_consts_in`) goes back through
single-predecessor blocks whose predecessor ends in a conditional branch,
and `PLIRON_INLINE_SPECREF_SCAN` ops (1024) instead of 256.

Three steps, each measured (Linux, exact instructions, M; with
`PLIRON_FASTPATH=1` on both sides for the first two rows, which changes
syn only):

| | text | toml | |
|---|---|---|---|
| base | 3,270,823 | 1258.42 | |
| accept when the constants fold at least 4 lean ops | 3,269,543 | 1258.42 | no site: `lean 124 -> 124` |
| accept when the lean size is under the threshold | 3,277,463 | 1253.00 | the hot sites are `reject (growth)` |
| and charge the caller's growth budget the lean size | 3,277,095 | 1233.69 | -1.97% |

* The estimate folds none of `take_till1`'s loads (its lean size is 124
  with the site's bytes and without), so a "must fold something" minimum
  refuses exactly the callee the rule is for. The constants are kept as the condition for
  a different reason: they say the caller built this callee's
  configuration, which is where the code after inlining and the estimate
  differ most. Without them the rule would be `PLIRON_INLINE_LEANCOST`
  with no floating-point floor, measured above at regex +6.7%.
* `basic_chars` and `mlb_content` had already taken the combinators
  around the call (`grown=1133` of 1,280), and growth was charged the raw
  878. A site this rule accepts is charged its lean size, the same number
  its caller is scored by afterwards.
* -1.97% is more than the probe's -1.57%: the probe put the chain in one
  caller, the rule also takes `take_till0`, `literal` (484 raw, 106 lean)
  and `digit` at their sites.

Callgrind on the final build: `take_till1` 52.98M -> 0, `basic_chars`
46.73M with the loop inside, total -24.7M.

Sites considered on the 8 apps: 53 trace lines. Accepted outside
toml/winnow: tiny-skia-path's `quad_perp_ray`/`cubic_perp_ray` (237 and
274 lean against `t=400`), regex-syntax's `escape_into` (174),
regex-automata's `ActiveStates::reset` (230). Refused on size:
`Key::hash` (518), adler2's `write_slice` (365).

### Numbers

Linux x86-64, 15 reps, minimum, on 7975a8c3 + this lane; `off` is
`PLIRON_INLINE_SPECREF_LEAN=0` and byte-identical to Wave 6's default.
Instructions in M, then X/LLVM:

| workload | LLVM | off | on | off/LLVM | on/LLVM |
|---|---|---|---|---|---|
| syn_parse | 2296.66 | 2369.47 | 2369.27 | 1.0317 | 1.0316 |
| serde_json | 701.59 | 694.48 | 694.48 | 0.9899 | 0.9899 |
| toml_roundtrip | 1155.78 | 1258.42 | 1233.69 | 1.0888 | 1.0674 |
| regex_search | 3455.46 | 3585.51 | 3585.51 | 1.0376 | 1.0376 |
| flate2_deflate | 1324.49 | 1358.61 | 1358.61 | 1.0258 | 1.0258 |
| sha256 | 4796.36 | 4823.07 | 4823.07 | 1.0056 | 1.0056 |
| tiny_skia_2d | 228.97 | 205.85 | 205.82 | 0.8990 | 0.8989 |
| hashbrown_100k | 97.14 | 105.19 | 105.23 | 1.0829 | 1.0832 |
| geomean | | | | 1.0186 | 1.0161 |

`.text` 3,257,815 -> 3,264,087 (+6,272 B). 8/8 checksums.

Cycles were taken with the sibling lane building (load 2.4 to 4.9) and do
not settle anything but toml. Two A/Bs the same evening, X/LLVM, off ->
on:

| | toml | serde | tiny_skia | hashbrown | regex | geomean |
|---|---|---|---|---|---|---|
| first (fastpath on in both) | 1.0695 -> 1.0557 | 0.9915 -> 0.9758 | 0.8988 -> 0.8782 | 1.0339 -> 1.0150 | 1.0040 -> 0.9865 | 1.0088 -> 0.9951 |
| second (final tree) | 1.0695 -> 1.0405 | 0.9741 -> 0.9999 | 0.8777 -> 0.9014 | 0.9853 -> 1.0190 | 0.9966 -> 0.9816 | 0.9951 -> 1.0009 |

toml is 1.3 and 2.7% faster; serde_json, tiny_skia and hashbrown move 2
to 3% in opposite directions in the two runs at instruction counts that
do not change, which is what their code's address does on a loaded host.

### The flip (`PLIRON_INLINE_SPECREF_LEAN` in `DEFAULT_ON`), and its checks

On 7975a8c3 + this lane, with the name in `DEFAULT_ON`:

* Linux: `cargo test --release -p pliron-ir-opt -p pliron-cfg` all pass
  (lib 117, `carbon_toml_syn` 20). The default build has the numbers of
  the table above; `PLIRON_INLINE_SPECREF_LEAN=0` is byte-identical to
  Wave 6's default. 8/8 checksums.
* Functions whose size differs between the two builds (71 symbols): toml_edit's
  parser, winnow, regex-automata's cache setup (`ActiveStates::reset`
  inlined into `new`, `reset_cache`, `which_overlapping_matches`),
  tiny-skia-path's stroker. Nothing in syn, proc-macro2, serde, flate2,
  sha2 or hashbrown.
* Windows `gate.py`: 152 of 156 jobs ok (`unit` and `rafuzz` among them);
  the three failures are main's (`loopvec`, `poison:loopvec`, `fuzzreg`
  seed 202817, an overflow in vendored `context.rs`). `rafuzz.py quick`
  passed.
* Windows wall time, X/LLVM, 31 interleaved trials, 8/8 checksums. `off`
  and `off (older build)` are two builds of the same code (the second is
  Wave 7's `PLIRON_FASTPATH=0` build):

| workload | off, median | on, median | off (older build), median | off, min | on, min | off (older build), min |
|---|---|---|---|---|---|---|
| syn_parse | 0.961 | 0.967 | 0.956 | 0.968 | 0.979 | 0.963 |
| serde_json | 0.930 | 0.943 | 0.930 | 0.978 | 0.984 | 0.986 |
| toml_roundtrip | 1.020 | 1.007 | 1.021 | 1.030 | 1.009 | 1.024 |
| regex_search | 0.986 | 0.993 | 0.990 | 0.972 | 0.985 | 0.982 |
| flate2_deflate | 1.062 | 1.070 | 1.064 | 1.070 | 1.075 | 1.064 |
| sha256 | 1.003 | 0.999 | 0.998 | 1.007 | 0.991 | 1.009 |
| tiny_skia_2d | 1.109 | 1.103 | 1.118 | 1.120 | 1.107 | 1.119 |
| hashbrown_100k | 1.090 | 1.037 | 1.120 | 1.089 | 1.043 | 1.069 |
| geomean | 1.018 | 1.014 | 1.023 | 1.028 | 1.021 | 1.026 |

**Iffy call, logged.** toml_roundtrip is 1.3% (median) and 2.0%
(minimum) faster, and the geomean is better in both. But syn_parse,
serde_json, regex_search and flate2_deflate read 0.5 to 1.4% slower with
the knob on, and hashbrown 4 to 5% faster, in code that is the same
bytes at another address (the symbol diff above; Linux counts the same
instructions for them). The two builds of identical code differ by up to
0.5% on syn, 1.0% on regex, 0.8% on serde and 3% on hashbrown, so those
deltas are inside what a build's layout does on this host, syn's minimum
(+1.1%) the only one just past it. Flipped on the exact counts and on
toml's and the geomean's time; if a later Windows run shows syn_parse
slower by more than a build's spread, `PLIRON_INLINE_SPECREF_LEAN=0` is
the first thing to try.

Not run for the flip: Linux `test.sh`, `harness/crates.py`, the held-out
programs, wasm, aarch64, compile time.

## Wave 9: the null test of a found `HashMap::get` (`PLIRON_NN_KOFF`)

hashbrown_100k was 1.083x LLVM's instructions, +7.6M, all of it inside
`appbench::bench_hashbrown` (everything is inlined into it on both
sides). Reading the two listings side by side, most of the difference
is in the x64 lane (see "For the x64 lane" below); one piece is not.
After a lookup that hit, our code tested the reference it had just
computed against null:

```
lea  -8(%r8),%rax      ; &bucket.as_ref().1
cmp  %rbx,%rax         ; == null ?
je   ...
```

`HashMap::get` is `self.find(k).map(|bucket| &bucket.as_ref().1)`.
`find` returns `Option<Bucket<T>>`, a pointer or 0; `bucket.as_ptr()`
is `ptr.sub(1)` (16 bytes here) and the field is 8 bytes in. In CLIF,
from the function as lowered:

```
block(v305: i64):                 ; the join of the bucket pointer and 0
    v318 = iadd v305, -16         ; derived v318:v305
    v320 = iadd v318, 8           ; derived v320:v318
    v324 = icmp eq v320, 0
```

`derived` records that an inbounds offset is null only if its base is,
and every proof in `jumpthread::NonNull` walks from the offset to the
base and asks about the base. Here the base is the `Option`: nothing
says it is non-null, and nothing should. The site-qualified facts were
the first suspect (`loadfwd` merges the table's `!nonnull` control
loads) and a late site-aware fold was written and thrown away: the
chain ends at `v305` with no fact of any kind.

No fact about the base is needed. `derived` gives `v320 == 0` only if
`v318 == 0`, and `v318 + 8` and `v318` are not both 0, so `v320` is not
0. That is all `PLIRON_NN_KOFF` adds (`NonNull::const_offset_of_base`):
`v = b + k` or `b - k`, `b` the live base `derived` records for `v`
(not one recovered by position after the base was deleted), `k` a
constant that is not 0 in `v`'s width. It is a consequence of the
contract the existing rules rest on, not a wider reading of `inbounds`;
LLVM's `isGEPKnownNonNull` reaches the same conclusion by walking an
inbounds GEP's indices. The constant has to be added to the recorded
base itself. The first version only asked for "a marked value that is
something plus a constant", which is wrong: a GEP by `i` that a pass
reassociates to `(b + j) + 8` is still marked with base `b`, and with
`b` null and `j == -8` it is null, legitimately. The unit test keeps
that shape.

Two modes, because the first measurement was a trade:

| | syn | serde | toml | regex | flate2 | sha256 | tiny_skia | hashbrown | `.text` |
|---|---|---|---|---|---|---|---|---|---|
| off | 2369.29 | 694.48 | 1233.69 | 3585.51 | 1358.61 | 4823.07 | 205.82 | 105.34 | 3,264,087 |
| `=1` | 2368.11 | 694.48 | 1233.69 | 3585.51 | 1358.61 | 4823.07 | 205.82 | 103.66 | 3,263,911 |
| `=2` | 2367.77 | 692.91 | 1239.78 | 3585.49 | 1358.61 | 4823.07 | 205.82 | 103.89 | 3,263,159 |

(Linux x86-64, `instructions:u` in millions, 7975a8c3 + lane; 8/8
checksums for both modes; the unset build is byte-identical to Wave 8's
default. hashbrown's count moves 0.3% between runs, the others 0.001%.)

`=2` uses the rule inside every proof, so block parameters become
non-null through it. toml_roundtrip's +6.1M is one function,
`toml_write::string::write_toml_value` (+6.24M, +11.7%), and the cause
is an ordering inside `jumpthread::run_rnn`, found with
`PLIRON_TRACE=pliron::jumpthread=trace` on the recorded function:

* The loop's `Option<&u8>` is a parameter `p = phi(0, cursor + 1)`.
  With the rule `cursor + 1` is non-null, so the parameter-null fold
  (`PLIRON_PARAMNULL`: "`p == 0` iff the zero edge was taken, and every
  edge comes through one `brif c`") rewrites the tests of `p` to `c`.
  That fold runs first, before any threading round.
* Without the rule the test stayed a test of `p`, and `round` threaded
  the edge that passes 0 past the join, straight to the loop exit. The
  join then has one predecessor and dissolves, and four null tests
  further down fold in the final fixpoint. With the tests rewritten to
  `c` there is no constant on the edge to thread on, the join stays,
  and `latchspec` then makes a different choice in the loop.

So the parameter-null fold takes a test the threader would have used
better. That is an ordering question in the threader (thread first, or
teach `round` the guard's side), not a property of the rule, and it is
open. `=1` applies the rule only to the value a null test compares
directly, which is the hashbrown shape and cannot reach a parameter.

Checked for `=1`: unit test (differential check included; it fails with
the rule widened to any base), `clif-check report --check` under
`PLIRON_VERIFY=full` on the 10,859-function appbench corpus, the same
rows with the knob on and off (9,711 ok, 1,122 inconclusive, 26 that do
not parse).

### For the x64 lane (not this lane's files)

What is left of hashbrown_100k's gap, from the listing of
`bench_hashbrown`:

* foldhash's folded multiply is `mul` and then a separate `imul` for the
  low half: `umulhi` and the `imul` of the same operands are not fused
  into one widening `mul` (LLVM: one `mulq`, then `xor`).
* The all-ones vector for the group match is reloaded from a stack slot
  in the probe loop instead of `pcmpeqd xmm, xmm`.
* `movzwl` after `pmovmskb` (the mask is already zero-extended), an
  eager `lea -1(mask)` for `mask & (mask - 1)` on the path that does not
  need it, the probe stride spilled to the stack, and register shuffles
  around `mul` (`rax`/`rdx`).

## Wave 10: the fourth channel of a blend stage (`PLIRON_INLINE_LOOPENG_LEAF`)

tiny_skia_2d was 1.08x to 1.14x LLVM's time on Windows all day and 0.90x
on Linux, from one source. The appbench `.exe` has no symbols, so the
comparison was made on the `libtiny_skia-*.rlib` each build leaves under
`release/build/tiny-skia/*/out` (`llvm-objdump -d -C`, instructions and
calls per function). Our Windows and Linux builds agree to 0.1% in total
instructions and in every hot function but one family:

| function | Windows, ours | Linux, ours | Windows, LLVM |
|---|---|---|---|
| `lowp::source_over` | 127 instr, 2 calls | 83, 1 | 82, 1 |
| `lowp::source_over::{closure#3}` | 130 instr | (inlined) | (inlined) |

and the same for `destination_out`, `source_out`, `xor`, `darken`,
`source_atop`, `destination_atop`: on Windows one closure of each stage
is a function. A lowp blend stage is

```rust
p.r = f(p.r, p.dr, p.a, p.da);  p.g = f(..);  p.b = f(..);  p.a = f(..);
```

with `f` a closure over `u16x16` (`[u16; 16]`), one instance per channel
after monomorphization. Out of line it takes four vectors by reference
and returns one through memory, on every pixel run.

### Why it was a call

`PLIRON_REMARKS` on Windows:

```
source_over <- source_over::{closure#3}
    reject (score) n=753 calls=0 warm=0/753 cost=753 t=320 size=2436
```

A private function with one call site, which the single-caller rule
takes whatever it scores. The rule has a guard (Wave 3) against merging
two looping bodies of over 500 ops into a frame of over 2,500: it keeps
miniz_oxide's `compress_inner` from absorbing its three engines. The
closure's "loops" are sixteen-lane loops (`loopvec` turns each into one
vector op later), the stage had already taken three closures (its size
is 2,436 by then), and the fourth met the guard.

Linux compiles the same crate and does not hit it: there the remarks
show the closures arriving with their `u16x16` `Mul::mul` / `Add::add`
still calls (`reject (fanin)` at that point), so they are under the 500
ops. The two hosts partition the crate differently, and the inliner's
order follows the partition. On Linux the knob below changes 37 symbols,
all in tiny-skia's `lowp` (24) and `highp` (13) pipelines, none on the
bench's path.

### The rule

An engine is something that calls out: `compress_normal` calls
`record_match`, `flush_block`, the hash chain. A callee with no call at
all (`ci.ncalls == 0`) is leaf arithmetic; its loops cannot hide a frame
the guard cannot see. `PLIRON_INLINE_LOOPENG_LEAF=1` exempts those from
the guard and nothing else (the big-frame guard next to it counts warm
calls and never fired for them). `PLIRON_INLINE_LOOPENG_LEAF_X64` is the
same knob read on x86-64 when the first is unset.

Test `inline_loopeng_leaf_exempts_a_call_free_looping_leaf_from_the_engine_guard`
(`pliron-ir-opt/tests/carbon_toml_syn.rs`): a 600-op looping private
callee with one site in a 2,200-op looping caller stays a call without
the knob, is inlined with it, and stays a call with it when it makes a
call of its own.

### Numbers

Linux x86-64, exact instructions (M): identical on seven programs
(syn_parse 2368.11 -> 2368.03), `.text` 3,263,911 -> 3,252,583 (-11.3
KB: 37 functions, mostly closures that are gone). Checksums `525b168f`.

Windows, 31 interleaved trials, X/LLVM:

| | median, off | median, on | min, off | min, on |
|---|---|---|---|---|
| syn_parse | 0.968 | 0.970 | 0.976 | 0.964 |
| serde_json | 0.951 | 0.948 | 0.991 | 0.982 |
| toml_roundtrip | 1.015 | 1.009 | 1.020 | 1.011 |
| regex_search | 0.992 | 0.988 | 0.995 | 1.000 |
| flate2_deflate | 1.066 | 1.070 | 1.058 | 1.063 |
| sha256 | 0.995 | 0.997 | 0.987 | 0.999 |
| tiny_skia_2d | 1.084 | 0.969 | 1.105 | 0.970 |
| hashbrown_100k | 1.059 | 1.073 | 0.980 | 1.025 |
| geomean | 1.015 | 1.002 | 1.013 | 1.001 |

tiny_skia_2d -10.6% by median, -12.2% by minimum. The other seven
programs' code is the same in both builds apart from its address
(hashbrown's minimum moved 4.6% the wrong way on unchanged code; its
median and minimum have moved that much between two runs of one binary
all day).

### The flip (`PLIRON_INLINE_LOOPENG_LEAF_X64` in `DEFAULT_ON`), and its checks

* Linux: the default build is byte-identical to the opt-in build, and
  `PLIRON_INLINE_LOOPENG_LEAF=0` to Wave 9's default. 8/8 checksums
  against LLVM's. `cargo test --release -p pliron-clif-opt -p pliron-cfg
  -p pliron-ir-opt`: 312 suites, no failure.
* Windows, a second 31-trial run (`off` is the new build with
  `PLIRON_INLINE_LOOPENG_LEAF=0`, `opt-in` the build of the table above):

  | X/LLVM | median, off | median, default | median, opt-in | min, off | min, default | min, opt-in |
  |---|---|---|---|---|---|---|
  | syn_parse | 0.965 | 0.969 | 0.966 | 0.954 | 0.966 | 0.966 |
  | serde_json | 0.941 | 0.950 | 0.946 | 0.962 | 0.962 | 0.976 |
  | toml_roundtrip | 1.009 | 1.015 | 1.013 | 1.044 | 1.014 | 1.042 |
  | regex_search | 0.986 | 0.989 | 0.988 | 0.982 | 0.988 | 0.982 |
  | flate2_deflate | 1.064 | 1.071 | 1.069 | 1.063 | 1.070 | 1.072 |
  | sha256 | 1.001 | 1.000 | 1.002 | 0.995 | 0.997 | 0.998 |
  | tiny_skia_2d | 1.101 | 0.947 | 0.942 | 1.141 | 0.991 | 0.985 |
  | hashbrown_100k | 1.063 | 1.066 | 1.044 | 1.030 | 1.107 | 1.102 |
  | geomean | 1.015 | 1.000 | 0.995 | 1.020 | 1.011 | 1.014 |

  8/8 checksums. `gate.py`: 152 of 156 rows ok; the failures are main's
  (`loopvec`, `poison:loopvec`, fuzz seed 202817). `rafuzz.py quick`
  passed.
* Logged as an iffy call: hashbrown_100k's *minimum* is 4% to 7% worse
  in both runs with the knob on (12.7 ms against 11.8 to 12.2 ms), its
  median unchanged (1.059 -> 1.073, 1.063 -> 1.066 / 1.044). To see
  whether the knob reaches hashbrown's code on this host, the appbench
  was built twice with `PLIRON_REMARKS`, knob off and on, and the two
  sets of refusals compared (57,509 and 57,480 distinct records): the 29
  that differ all have a tiny-skia `lowp`/`highp` stage as the caller.
  No inlining decision outside tiny-skia changes, so hashbrown's
  instructions are the same and only their address moved (the `.exe` is
  17.9 KB shorter ahead of it). The flip was made on that.
* Not run: Linux `test.sh`/gate, `harness/crates.py`, the held-out
  programs, wasm, aarch64 (the default is x86-64 only), compile time.

### After Wave 10: three things measured and not landed

**The two frame guards and proc-macro2's lexer.** The debug trace now
names the guard (`guard=bigframe|loopeng`). Every single-call-site lexer
helper is `single=true local=true` and is kept out by one of them:
`token_stream -> leaf_token` and `-> doc_comment`, `literal_nocapture ->
float / int / raw_c_string` by `loopeng`; `literal -> literal_nocapture`,
`literal_nocapture -> string / byte_string / character` by `bigframe`.
Linux exact instructions (M) against the default (syn 2368.01, toml
1233.69, flate2 1358.61, tiny 205.82):

| probe | syn | serde | toml | flate2 | tiny |
|---|---|---|---|---|---|
| `loopeng` off (a probe knob, removed) | 2362.34 | 692.35 | 1258.49 | 1456.39 | 211.25 |
| `loopeng` frame bound 2500 -> 4500 | 2443.49 | 692.35 | 1238.56 | 1358.61 | 205.82 |
| `PLIRON_INLINE_FREEFRAME=1000000` (`bigframe` off) | 2382.13 | 694.46 | 1221.60 | 1356.27 | 205.81 |
| `PLIRON_INLINE_PROBE=11proc_macro25parse` | 2449.88 | 694.48 | 1233.69 | 1358.61 | 205.82 |

Neither guard is what keeps syn behind: with each off syn moves by
+0.6% / -0.24% and something else pays (flate2 +7.2%, toml +2.0%), and
merging the lexer by force is +3.5%. `bigframe` off is toml -0.98% and
flate2 -0.17% for syn +0.6%, the trade the cap was set on. The sites it
blocks (140 in the syn and toml crates) do not separate by size: toml's
table parsers and syn's `parse_delimited` closures sit in one range
(1,600 to 2,400 joined ops).

**`ws` across CGUs (`PLIRON_REPART_WHY`, `PLIRON_REPART_CUTCLOSURE`).**
toml_edit's `ws` (`take_while(0.., WSCHAR)`, a 26-instruction loop once
its dispatch is inlined) is `reject (external (no body in this CGU))` at
126 sites, 86 of them in toml_edit's own CGUs, and runs 510k times a
round trip (14.9M instructions, LLVM 1.8M in its out-of-line copy).
`PLIRON_REPART_WHY=6trivia2ws` with `PLIRON_TRACE=pliron::stats` (new)
says why the repartitioner made no cut-edge copy: `ws` is eligible (16
MIR statements) in four slots, and each batch dies on the closure budget,
`312 > 240` at winnow's `take_till_m_n` instance (an arm of
`take_while`'s dispatch that `ws` never takes).
`PLIRON_REPART_CUTCLOSURE=<stmts>` (new, default unchanged: three times
`PLIRON_REPART_CUTCOPY`, at least 240) sets that budget:

| budget | `.text` | syn | serde | toml |
|---|---|---|---|---|
| 240 (default) | 3,252,583 | 2368.01 | 694.48 | 1233.69 |
| 360 | 3,272,887 | 2364.14 | 694.48 | 1231.66 |
| 480 | 3,276,727 | 2364.17 | 696.58 | 1231.66 |
| 720 | 3,287,047 | 2363.77 | 696.58 | 1231.66 |

-0.16% on syn and on toml for +20.3 KB at 360, and serde_json +0.30%
from 480: no default. The copy is made and `ws` is inlined, but into
`Span<ws>::parse_next`, which then stops being inlined into the key
element parser: the call moved up one level (6.0M + 3.8M in two new
out-of-line wrappers for the 8.3M `ws` lost).

**Where toml's parse time is.** Inclusive costs (callgrind) put +68.7M of
the +78.1M in `parse_document` (377.6M -> 446.3M); the serialize side is
within 10M. Under it `parse_keyval` is +51.7M: `key` +19.7M (45.9M ->
65.6M over 62,940 calls: the element parser `(ws.span(), simple_key,
ws.span()).map(..)` is a function of its own, 637 raw ops and 27 calls,
`cost=1177 t=700`, where LLVM has it inside `separated1_`), `value`
+11.4M, and the rest in `cut_err`/`line_trailing` wrappers. Still the
shape `docs/history/2026-12-13-toml-attribution.md` describes: layers that
LLVM flattens and we keep as calls, none of them large.

**hashbrown_100k on Windows** (1.04x to 1.07x there, 0.98x wall on
Linux): the inliner's refusals in `bench_hashbrown` and the hashbrown
instances under it are the same on both hosts (compared from
`PLIRON_REMARKS`, apart from the unwinder's symbols). Unlike tiny-skia
this one is not an inlining decision.

**`PLIRON_FASTPATH=1` again, on top of Wave 10.** Which functions it
changes was compared per host from the rlibs (instruction and call
counts per function, default against `=1`): 28 on Linux, 23 on Windows,
the same families on both (proc-macro2's `literal_nocapture`, syn's
`Lit::parse` and `FixupContext`, regex-syntax's pattern *parser* and
literal extraction, one function each in toml_edit and tiny-skia-path).
Nothing on regex_search's or hashbrown's hot path changes on either
host. `literal_nocapture` grows by 291 instructions on Linux and by 108
on Windows: Windows' partition had already inlined more of the
alternation's callees there (12 calls left against 16), so fewer sites
qualify.

| | Linux, 15 reps, cycles X/LLVM | Linux instr | Windows, 31 trials, median | Windows min |
|---|---|---|---|---|
| syn_parse | 1.0225 -> 1.0011 | -1.73% | 0.966 -> 0.957 | 0.970 -> 0.969 |
| regex_search | 0.9990 -> 1.0008 | same | 0.993 -> 1.001 | 0.987 -> 1.002 |
| flate2_deflate | 1.0592 -> 1.0713 | same | 1.069 -> 1.068 | 1.071 -> 1.075 |
| hashbrown_100k | 0.9814 -> 1.0198 | same | 1.074 -> 1.069 | 1.059 -> 1.050 |
| geomean | 0.9943 -> 0.9962 | | 1.008 -> 1.009 | 1.006 -> 1.008 |

syn_parse gains 2.1% in cycles on Linux and at most 0.9% on Windows, and
on both hosts programs whose code did not change move by more than that
in the other direction with their address (regex_search +0.8% to +1.5%
on Windows again, as in Wave 7's three runs; hashbrown +3.9% and flate2
+1.1% on Linux). The geomean does not move on either host. Still opt-in.

## Next

* Windows after Wave 10: geomean 1.000x to 1.008x by median over four
  31-trial runs of the same code (1.002, 1.000, 0.995, 1.008), 1.001x to
  1.014x by minimum. What is over 1 there: flate2_deflate 1.07x (Linux
  instructions 1.026x, cycles 1.06x), hashbrown_100k 1.03x to 1.07x,
  toml_roundtrip 1.01x to 1.04x. The first two are not inlining
  decisions (the refusals match Linux's); they need the backend.
* Linux after Wave 10 (15 reps): cycles 0.994x, wall time 0.995x;
  instructions 1.014x (syn 1.031x, toml 1.067x, regex 1.038x, hashbrown
  1.066x, flate2 1.026x). regex_search's +128M is `PikeVM::search_imp`
  (2,695M against 2,499M + 74M of `memcpy` LLVM calls and we expand).
* After Wave 9, Linux: syn_parse 1.031x LLVM's instructions,
  toml_roundtrip 1.067x, hashbrown_100k 1.066x, regex_search 1.038x,
  flate2_deflate 1.026x, sha256 1.006x, serde_json 0.990x, tiny_skia_2d
  0.899x; geomean 1.014. Cycles 0.997x and wall time 0.994x in the last
  15-rep run (a loaded host). Windows: geomean 1.014x to 1.025x by median
  across the day's runs of the same code, 1.02x by minimum.
* (Before Wave 10 this list said tiny_skia_2d's 25% swing between the
  two hosts "is not an inlining decision" and pointed at the ABI. It was
  an inlining decision: see Wave 10. A program that differs between
  hosts is first compared function by function between our own two
  builds, from the rlibs.)
* Measured and not landed (2026-12-14, Linux exact instructions): a lean
  wrapper may make two calls instead of one (a probe knob, since
  removed): syn_parse -0.24%, the other seven identical, `.text` +4.5 KB;
  with `PLIRON_INLINE_LEAN_FANIN=1` syn -0.36%, toml -0.07%, +12 KB;
  three calls: serde_json +1.3%. `PLIRON_INLINE_FANIN=16` / `32`:
  syn -0.3% / -0.9%, but regex_search +6.7% and tiny_skia_2d +10.3%
  both times. Every drop glue scored free (`PLIRON_INLINE_PROBE`): syn
  +2.2%, toml +3.5%.
* syn's remaining instructions over LLVM are mostly calls LLVM does not
  make: proc-macro2's `leaf_token`, `literal`, `literal_nocapture`,
  `string`, `byte_string`, `float`, `int` and `doc_comment` each have
  one call site, and LLVM (thin-local LTO makes them internal) merges
  all of them into `token_stream`. For us they are `reject (score)` at
  1,063 to 6,364 ops each: the single-caller rule needs `Linkage::Local`
  and these sit in other codegen units of the crate. About 45M
  instructions of prologue and epilogue (callgrind, by source line), the
  same code `PLIRON_FASTPATH=1` takes 41M from by another route.
* syn: `PLIRON_FASTPATH=1` (Wave 7, opt-in: see "The flip that was not
  made") takes 1.73 of the 3.7% the hand-written guards showed, in
  instructions. The rest: sites lost to cross-CGU bodies (a big callee
  has no body in the caller's home CGU; an `xcgu` rule for callees with a
  small fast-path region would be the fix), and a hand guard replaces the
  callee's several tests by one byte compare, which no clone does.
* toml (1.067x with Wave 8's knob, +78M): the `take_till1` loop is now
  46.7M inside `basic_chars`, against LLVM's 47.5M for the same loop.
  What is left is spread out: `RawVecInner::deallocate` is a call in
  every `String` drop glue
  (`reject (fanin)` at 1,234 sites: the lean-wrapper test runs only for
  callees the score refused); `toml_write`'s byte matches (+16M);
  `IndexMap::entry`/`insert_full` (+13M).
* `PLIRON_INLINE_SIMP` needs a build without line tables to be measured
  at all on this bench.
* regex_search's and hashbrown_100k's placement sensitivity (x64 lane).
