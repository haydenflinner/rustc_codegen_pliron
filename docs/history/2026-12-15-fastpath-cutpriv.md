# 2026-12-15: FASTPATH flip; repart `CUTPRIV` probe (private single-callee copies)

Lane `carbon/toml-syn-iropt`, rebased on `origin/main` `a15f05a8` (both
lanes merged; x64 `SW_SRET`/`ADDRPARAM`/`EH_FREQ`/`EGSAFE_LIVE`/`MASKZX`/
`MULHILO` now default). Hosts: Linux x86-64 (`big-vps`, `perf stat`
`instructions:u`/`cycles:u`, min of 8 interleaved runs, shared machine at
load 1..12) and Windows x64 (`win_appbench.py`, median of 5 interleaved
trials). Bench: the 8-app appbench; all variants printed the same eight
checksums as LLVM on both hosts.

## Fresh baseline on `a15f05a8`

Instruction geomean was already 0.9957x on the merged tree — the x64
lane's defaults fixed hashbrown_100k (0.958x) and flate2_deflate
(1.005x). Remaining instruction gaps: syn_parse 1.027x, toml_roundtrip
1.062x, regex_search 1.035x.

## Landed: `PLIRON_FASTPATH_X64=1` (commit `27737eee`)

The alternation-only fast-path clone (mode 1, `pliron-ir-opt/src/fastpath.rs`)
that was opt-in since the proc-macro2 lexer work: the x64 lane's JCCALIGN
landing fixed the regex_search placement regression that had kept it off.

Linux `a15f05a8`, `PLIRON_FASTPATH=1` vs unset (instructions, min of 8):

* syn_parse 2359.25M -> 2315.29M (-1.86%); all other apps within 0.4M
* `.text` 3,269,383 -> 3,282,583 B (+13,200); 8/8 checksums OK

Windows: geomean 1.009x -> 0.989x (syn 0.969x stays, toml 1.084x ->
1.027x, regex 1.001x -> 0.986x); 8/8 checksums.

Byte-identity both ways verified on big-vps: `PLIRON_FASTPATH_X64=0`
under the new defaults is byte-identical to the pre-flip build, and the
new default is byte-identical to `PLIRON_FASTPATH=1` before the flip.

## Measured and NOT landed

* `PLIRON_INLINE_LEAN_X64=80`: no instruction movement. `Box<str>::clone`
  (the +88.5M self-time item in syn) is `reject cost=443 t=320` at ~70
  sites with `lean_calls>1`; its `lean_n=72` was under the raised bar but
  the score path is what rejects it.
* `PLIRON_INLINE_GLUET=90`: toml_roundtrip +1.2% cycles — drop-glue
  looseness trades the same way it did before.
* `PLIRON_INLINE_LEANCOST=4,PCT=40,FP=0`: syn -18M but regex_search
  +242M, serde +26M, toml +17M. The broad lean waiver imports
  scaffolding that hurts outside the parser; the needed split is
  parser-vs-dispatch-loop shape, not thresholds.
* `PLIRON_INLINE_PROBE=10leaf_token` + `PLIRON_INLINE_GROWTH=6000`:
  forces `token_stream -> leaf_token` (the single-caller `loopeng`-
  guarded merge LLVM does). syn +59M (2359 -> 2418) — the `loopeng`
  guard is vindicated: two loop nests in one regalloc frame really do
  cost. Lexer-chain avenue dead.
* `PLIRON_INLINE_SPECLEAF=3`: toml -3.1M (-0.25%) only on this base;
  previously cycle-sensitive, still marginal.

## `PLIRON_REPART_CUTPRIV` (probe, in progress)

Rule: a root with exactly one direct call site in a slot — a private
helper split from its sole caller by the CGU cut — is eligible for a
cut-edge copy up to `<stmts>` MIR size regardless of inline hint. The
inliner's single-caller free rule then decides the merge; unused copies
erase to home imports.

`PLIRON_REPART_CUTPRIV=160` (all copies, no loop gate): toml
1226.96 -> 1220.41M (-6.55M) — the serde/toml dispatch chain
(`visit_*`/`encode_*`/`next_key_seed`/`check_recursion` delegation
bodies) absorbs its sole callees — BUT serde_json +5.46M: `serialize_str`
absorbed `format_escaped_str`'s scan loop into its hot escaping loop
(+58M self), the same two-loop-nests hazard at n<=500 that the inliner's
`loopeng` guard cannot see.

Gate iteration:

* depth-0 `mir_loopy` (callee MIR loop-free): serde STILL +5.47M —
  `format_escaped_str` is MIR-loop-free; its scan lives in
  `format_escaped_str_contents`' `for` loop, merged by the callee's own
  inlining round. toml kept -4.25M (some winners were themselves loopy).
* depth-1 `mir_loopy_shallow` (callee loop-free AND no loopy
  `Item|Shim` call dep with MIR available and `size_estimate <= 160`,
  needs `tcx.is_mir_available` or `size_estimate` ICEs on cross-crate
  deps like `RangeError::report`): serde STILL +5.47M, toml -4.25M,
  hashbrown back to baseline — instruction geomean 0.9940x, IDENTICAL to
  the base build.

Why the gate can't fix serde: the repart *plans* are identical between
the base and `CUTPRIV=160` builds (`format_escaped_str_contents` is a
local-copy at appbench-cgu.05 + root at cgu.06 in both; the
`format_escaped_str` wrapper copy is `inlined=true` in both). The +5.5M
is indirect — the extra copies change the inliner's `callers()`/`solo`
bookkeeping in appbench's CGUs and flip a merge decision inside
cgu.06's own `serialize_str -> format_escaped_str -> contents` chain.
Not a callee-shape property, so no candidate-side gate can select it.
Verdict: wash; knob stays default-off (`PLIRON_REPART_CUTPRIV`,
`PLIRON_REPART_CUTPRIV_LOOP=0` re-admits loopy callees).

* `PLIRON_INLINE_PROBE=3BoxeE` (force-inline `Box<str>` callees) +
  `GROWTH=9000`: syn_parse +2.7% instructions (WORSE). The +88.5M
  self-time gap vs LLVM inside `Box<str>::clone` is copy-loop *codegen*
  (LLVM lowers the str clone to a memcpy-grade sequence), not call
  overhead — inlining the slow copy into `TokenTree::clone` just spreads
  it. Backend-side issue (x64 lane), not an inline/repart knob.

toml remains diffuse: `ptr/mod.rs` +36.9M call boundaries,
`toml_write/string.rs` +15.9M, `alloc.rs` +12.4M, winnow/indexmap/
drop-glue spread. `basic_chars`'s callers are n=2008-3291 combinators
(cost<=4291 vs t=320) — a region-level problem, not a knob.

## Lane status

After the FASTPATH flip the 8-app instruction geomean is 0.9940x
(min-of-8, vs LLVM) — under parity — with syn_parse 1.008x, toml
1.062x, regex 1.035x the remaining instruction-side gaps and serde
0.986x / hashbrown 0.963x / tiny_skia 0.897x ahead. Windows geomean
0.989x (median wall time). The known residual items are
codegen-quality (copy loops, call boundaries, regalloc) rather than
partition/inline misses.
