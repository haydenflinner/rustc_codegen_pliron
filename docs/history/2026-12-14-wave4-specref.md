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

## Next for toml_roundtrip (1.097x instructions)

Sampled, ours minus LLVM's, before this change: `take_till1<take_while<..>>`
39.7M against 35M, `simple_key::{closure#1}` 13.7M (one site, n=4165, 50
calls), `IndexMap::entry` + `insert_full` 17.8M, `TomlStringBuilder::new`
38.0M against 28.9M, `cfree`/`malloc` +8.4M, `drop_glue::<RawVec<u8>>`
5.8M, `drop_glue::<Decor>` 4.6M. `memmove` and `core::fmt::write` are
already below LLVM's.
