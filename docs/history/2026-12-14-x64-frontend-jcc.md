# 2026-12-14 — x86-64 Linux: the flate2 and regex cycle gaps are front-end, not code quality

Lane `carbon/flate2-regex-x64`. Host: `big-vps`, Intel i7-7700 (Kaby Lake,
microcode with the jump-conditional-code erratum fix). Windows host: i7-12700K
(Alder Lake, not affected).

## What was measured

`flate2_deflate` ran 1.07x LLVM's cycles with 1.026x its instructions. Exact
counts (callgrind, `--dump-instr=yes`, joined with the disassembly per basic
block) for `miniz_oxide::deflate::core::compress_inner`:

| | LLVM | ours |
|---|---|---|
| instructions | 1150.1M | 1157.4M |
| in the hash-chain probe loop | 616.8M | 587.2M |
| outside it | 533.2M | 570.2M |
| stack loads / stores | 79.9M / 24.4M | 81.5M / 47.2M |
| conditional branches | 218.4M | 225.0M |

So the function is within 0.7% of LLVM's instruction count, the probe loop is
shorter than LLVM's (11 instructions a probe against 12), and the per-position
path is longer (126 instructions against 105, mostly spill stores that
EDGEHOIST puts ahead of two branches in a row: `PLIRON_EH_FREQ` of Wave 9).
None of that explains 7% of the cycles. The counters do:

| flate2_deflate, per run | LLVM | ours |
|---|---|---|
| cycles | 835M | 902M |
| uop slots the front end did not deliver (`idq_uops_not_delivered.core`) | 414M | 588M |
| uops from the legacy decoders (`idq.mite_uops`) | 931M | 948M |
| uops from the decoded-uop cache (`idq.dsb_uops`) | 694M | 666M |
| branch mispredicts | 7.29M | 7.44M |
| L2 misses | 0.9..1.5M | 0.9..1.5M (noise) |

Both builds decode most of their uops with the legacy decoders: the probe
loop has ten branches, and a `jcc` (or the compare fused with it) that crosses
a 32-byte boundary or ends on one keeps its window out of the uop cache on
this CPU. Four of ours and three of LLVM's do. The undelivered-slot count
moved with every relink (`PLIRON_RA2_FIXDETACH=3`: 465M, the build with
`PLIRON_RA2_HOLEVICT=0`: 520M), and flate2's cycles moved with it: part of
what earlier waves measured on flate2 as wins and losses was where the
branches fell.

How to repeat it: `perf stat -e cycles:u,idq_uops_not_delivered.core:u,
idq.dsb_uops:u,idq.mite_uops:u,dsb2mite_switches.penalty_cycles:u`; a
`perf record` there needs `-c 400009` or so, the default period is throttled
(13,000 samples a second) and sample totals of two builds do not compare.
`clif-check vcode` replays an x86-64 Linux build's allocation only with
`CLIF_CHECK_FP=0` (the build omits frame pointers: one more register).

## `PLIRON_X64_JCCALIGN=1` (opt-in)

The buffer pads ahead of a `jcc`, a compare fused with a `jcc`, or a `jmp`
that would cross a 32-byte boundary or end on one
(`vendor/cranelift-codegen/PLIRON_PATCH.md`, entry 177). GCC and LLVM have
the same as an assembler option (`-mbranches-within-32B-boundaries`) and
leave it off by default.

Linux, i7-7700, cycles against LLVM (min of 12):

| workload | default | `=1` |
|---|---|---|
| syn_parse | 1.0552x | 1.0501x |
| serde_json | 0.9896x | 0.9789x |
| toml_roundtrip | 1.0956x | 1.0929x |
| regex_search | 1.0045x | 0.8760x |
| flate2_deflate | 1.0830x | 1.0206x |
| sha256 | 0.9738x | 0.9707x |
| tiny_skia_2d | 0.8957x | 0.8654x |
| hashbrown_100k | 0.9954x | 0.9925x |
| geomean | 1.0097x | 0.9781x |

Legacy-decoder uops: flate2 948M -> 20M, regex 1905M -> 66M. Instructions
+2.3% (NOPs), `.text` +2.6%.

Windows, i7-12700K (not affected), wall time against LLVM, four interleaved
runs of 9 or 11 rounds (`win_abc.py`), medians:

| | default | `=1` |
|---|---|---|
| geomean, the four runs | 1.018x 1.024x 1.018x 1.008x | 1.026x 1.021x 1.021x 1.006x |
| regex_search | 1.007x 1.019x 1.017x 1.027x | 1.000x 1.008x 1.004x 1.006x |
| tiny_skia_2d | 0.959x 0.948x 0.942x 0.933x | 1.000x 0.993x 0.968x 0.960x |
| flate2_deflate | 1.058x 1.069x 1.066x 1.069x | 1.058x 1.069x 1.063x 1.072x |

No geomean change there; regex about 1% better and tiny_skia_2d about 3%
worse in every run (a 12 ms workload, but four of four). A build with every
function aligned to 32 bytes and no padding (`PLIRON_FNALIGN=32`) shows the
same tiny_skia_2d (0.955x, 0.955x), so that part is where the functions
land, not the NOPs. 8/8 checksums equal on both hosts.

Checked with the knob on: the Linux gate (the same five rows fail as
without it: `nopcopy`, `debuginfo`, `loopvec`, `poison:loopvec` and rafuzz's
smoke-corpus replay of a 256-bit vector constant, all of them failing on the
tree before this lane's Wave 8), the 8-program appbench checksums, and the
new unit test. With the knob off the appbench binary is byte-identical to
the one built before the change.

## The call, logged

Opt-in, not a default. On the affected CPU it is the largest single step of
this lane (the Linux geomean goes under LLVM's). On the unaffected one the
geomean does not move, tiny_skia_2d loses about 3% (a win of earlier waves:
"no trading gains"), `.text` grows 2.6%, and LLVM's own numbers on the
affected CPU would move the same way with its flag, which it leaves off.
The honest reading of the Linux appbench is therefore: at parity or better in
instructions-decoded terms once both sides' branches are kept off the
boundaries, 1.01x as built by default. Whether the x86-64 default should
follow the CPU the benchmark host happens to have is a decision for the owner
of the numbers.

What it leaves open: a function that has emitted an island before `finish`
skips `relax_short_branches` and gets no guards; `call`, `ret` and indirect
jumps are not padded; `=2` (blocks hotter than the entry) keeps a third of the
gain for a fifth of the size (geomean 0.9887x, `.text` +0.6%).

## hashbrown_100k: the egraph never ran on any foldhash caller

Same day, same lane. hashbrown_100k was the last workload with a plain
instruction gap on Linux (1.083x LLVM's, exact). Per-block counts of
`bench_hashbrown` (callgrind joined with the listing) showed two local
shapes: `pmovmskb; movzwl` on every probe, and foldhash's folded multiply as
`mul` (high half) plus `imul` (low half) where LLVM has one `mul`. An egraph
rule for the first fired in a reproduction and not in the benchmark. The
function reached lowering with the same `bitcast` in two blocks and several
copies of one constant: no egraph step had run on it.

`Context::egraph_safe` keeps functions with a value wider than 64 bits away
from the egraph (the ISLE prelude's masks are `u64`). It walked the value
table, and the table keeps the results of instructions that have left the
layout. `wide128` had split the `i128` multiply long before, the dead `i128`
values stayed, and the function failed the test in every egraph step of the
pipeline and on the compile path. Any function that inlines foldhash's hash
is in that state, on every target.

Three knobs (`vendor/cranelift-codegen/PLIRON_PATCH.md` #178-#180):
`PLIRON_EGSAFE_LIVE` (only values in the layout count), `PLIRON_MASKZX` (a
16-lane mask narrowed to `i16` is widened and compared for free),
`PLIRON_X64_MULHILO` (one `mul` for both halves).

Linux, exact instructions against LLVM (min of 9; the other six workloads
are unchanged to four digits in every column):

| | default | `EGSAFE_LIVE` | + `MASKZX` | + `MULHILO` |
|---|---|---|---|---|
| hashbrown_100k | 1.0829x | 1.0528x | 1.0417x | 1.0079x |
| syn_parse | 1.0703x | 1.0671x | 1.0671x | 1.0671x |

150 interleaved runs of hashbrown_100k (whole process, about 60M cycles;
min / 10th percentile, in M cycles): LLVM 51.0 / 53.2, default 51.4 / 53.3,
`EGSAFE_LIVE` 49.1 / 50.7, + `MASKZX` 50.6 / 52.8, all three 50.5 / 53.1.
Instructions (median): 97.6M, 105.7M, 102.2M, 102.2M, 98.6M.

Things that are not what they look like:

- `MASKZX` after `EGSAFE_LIVE` removes no instruction here: once the egraph
  runs, its own rules already drop the `movzwl`, and the knob only turns
  four `test %cx, %cx` into `test %ecx, %ecx`. The 1.0528x -> 1.0417x of
  the first table is hashing-seed luck in a min of 9 (the 150-run medians
  are equal). And the 3% between those two builds' cycles is therefore
  placement: that is the noise floor of a cycle comparison on this function.
- `MULHILO` alone (no `EGSAFE_LIVE`) made the function 3.2% longer: the low
  half now live in `rax` moved three spills into the loops of a function no
  egraph had cleaned. With the egraph it is -3.5%.
- Windows (i7-12700K, four runs of 11): geomean 1.004x/1.008x/1.023x/1.009x
  default, 1.005x/1.005x/1.020x/1.020x `EGSAFE_LIVE`, 1.000x/1.012x/
  1.009x/1.015x all three; hashbrown_100k moves between 0.96x and 1.16x
  run to run on every build. No change can be read from it.

### The call, logged

All three are on by default for an x86-64 build (`=0` off), opt-in elsewhere
(`=1`). `EGSAFE_LIVE`: instructions and cycles both better, nothing worse.
`MULHILO` and `MASKZX`: fewer instructions or shorter encodings, cycles
inside the placement noise above on both hosts; taken on the exact counts,
which is what this repository judges by, and because without them the next
person finds the same two shapes in the listing. If hashbrown cycles are
later shown to be worse with `MULHILO`, it is the one to turn off.

`EGSAFE_LIVE` and `MASKZX` are target-independent and are **not** default
on aarch64 or wasm: nothing was measured there (this lane has x86-64 hosts
only), and the first changes every function with a dead `i128` in its table,
which on the held-out programs is every foldhash user (lol_html). The
default follows a flag the backend sets from the session target
(`cranelift_codegen::pliron_set_x64_target`), a gate that records where the
knobs were measured. Worth one `irdiff.py` round on the aarch64 held-out set
with `PLIRON_EGSAFE_LIVE=1`: the `WIDE128_MULUNLOCK` work of 2026-11-22
assumed those functions get the egraph once no `i128` instruction is left,
and they may not have.

### What still goes without the egraph

`PLIRON_EGSAFE_DEBUG=1` prints one `egsafe:` line per function the compile
path's egraph skips (symbol, instruction count, wide values in the layout,
the first of them). The eight-program appbench build has 171 after the
flip: these hold a live value wider than 64 bits (first offender `iconcat`
62, `load.i128` 54, `uextend.i128` 30, an `i128` block parameter 13,
`sextend.i128` 12). Joined with exact per-function counts of the eight
workloads, two matter at all: regex-automata's `hybrid::search::find_fwd`
(15,857 instructions, about 5% of regex_search; its `i128`s are the
quit-set test `set[b >> 7] & (1u128 << (b & 127))`, eight sites, in a
function far over `PLIRON_WIDE128_FNMAX`) and `find_rev` (0.4%). tiny-skia's
`RasterPipelineBlitter::new` is 0.5% of its workload. Nothing in syn, toml,
serde_json, flate2, sha256 or hashbrown. Not pursued: the gain is bounded by
those shares, and the ways to get it are `wide128` taking a variable-shift
bit test in a large function (not this lane's file) or an egraph that
tolerates wide values (the prelude's `ty_mask` family would have to become
partial).

## `PLIRON_EH_FREQ=1` on by default for x86-64

Wave 9 left the EDGEHOIST frequency gate opt-in because regex_search lost
1.2..1.4% cycles on Linux in three runs. Re-measured on today's tree
(after HOLEVICT, `EGSAFE_LIVE`, `MULHILO`), it is an exact-instruction win
on seven of the eight Linux workloads and unchanged on the eighth:

| instructions vs LLVM | default | `EH_FREQ=1` |
|---|---|---|
| syn_parse | 1.0671x | 1.0660x |
| serde_json | 0.9953x | 0.9913x |
| toml_roundtrip | 1.1153x | 1.1094x |
| regex_search | 1.0377x | 1.0351x |
| flate2_deflate | 1.0258x | 1.0215x |
| sha256 | 1.0056x | 1.0056x |
| tiny_skia_2d | 0.8992x | 0.8973x |
| hashbrown_100k | 1.0079x | 0.9919x, 0.9944x |
| geomean | 1.0175x | 1.0131x |

Cycles (min of 7), geomean, three runs: 1.0087x -> 1.0036x, 1.0036x ->
0.9963x, 1.0080x -> 1.0014x. regex_search in the last: 1.0122x -> 0.9978x.
Windows, four tables of 11 trials, old default -> new: geomean 1.009x ->
1.015x, 1.005x -> 1.002x, 1.006x -> 1.008x, 1.016x -> 1.017x;
flate2_deflate 1.076x -> 1.067x, 1.083x -> 1.059x, 1.066x -> 1.062x, 1.076x
-> 1.064x. The default build is byte-identical to the `PLIRON_EH_FREQ=1`
build of the previous tree and `PLIRON_EH_FREQ=0` to its default, on both
hosts; 8/8 checksums.

### The call, logged

- The earlier regex_search cycle loss did not reproduce (1.0122x ->
  0.9978x now; 0.9857x -> 0.9987x then). On the i7-7700 that workload's
  cycles move 1..3% with code placement alone (the JCC erratum note above),
  and the instruction count improves, so the old reading is taken as
  placement. If regex_search cycles on Linux are worse in a later table,
  `PLIRON_EH_FREQ=0` is the first thing to try.
- One Windows table of an earlier build read syn_parse and regex_search
  about 1% slower with the knob (0.983x -> 0.992x, 0.974x -> 0.989x). The
  rebuilt pair, timed twice more, does not show it (syn 0.995x -> 1.004x,
  1.019x -> 1.010x, 0.989x -> 1.001x, 0.984x -> 0.989x; regex equal in all
  four). Taken as noise; logged because it is the one reading against.
- The default is per target (`cranelift_codegen::pliron_x64_target`):
  nothing was measured on aarch64 or wasm, where the knob stays opt-in.

## `PLIRON_RA2_LOOPTRIM=1|2` (opt-in), and what the Windows flate2 gap is not

A sampling profiler for the Windows build (`target\tmp\wsamp.py`: suspend
the thread, read `Rip`, join with the linker map) puts the whole flate2 gap
in `compress_inner`'s hash-chain walk: about 28.9k samples for LLVM's loop
against 31.6k for ours, everything else in the function equal. Pinned to
one core the gap is 6.5..8.5% on a P-core (Golden Cove) and 0 +- 3% on an
E-core. Our loop reloaded the `next` table pointer twice per trip: the hole
eviction cut that value at the compare loop's entry, and the split trimmed
the piece ahead to its last use in block order, which is not the end of
the loop. `PLIRON_RA2_LOOPTRIM=2` keeps such a piece to the last block that
jumps back into it; the reloads go, and the timing does not move by more
than 1% (tables in `vendor/regalloc2/PLIRON_PATCH.md`). So the reloads
were not the gap. `=1` (every split) costs Linux regex_search 1.1%
instructions. Left opt-in.

Also measured and dropped: `PLIRON_ALIGNFT=1` and `=0` for x86-64 (the pad
ahead of a loop header that the hot path falls into is covered by a `jmp`,
1,658 sites, 0.23% of toml's and 0.13% of syn's executed instructions).
Dropping pad and jump (`=1`) lowers every instruction count (regex_search
1.0351x -> 1.0265x) but costs toml_roundtrip 2.8% and hashbrown_100k 14%
cycles on the i7-7700, three runs agreeing; running the pad (`=0`) is
worse still (hashbrown 1.25x). The default stays.

## `PLIRON_X64_ADDRPARAM=1`: what the Windows flate2 gap is

With `LOOPTRIM=2` our probe loop in `compress_inner` and LLVM's differ in
one thing: LLVM's header loads `movzwl (%r8,%r13,2)`, ours computes that
address on the latch (`leaq (%r8,%r10,2), %r10`) and loads through it. The
samples put the gap on the first probe of a trip. None of
`PLIRON_BUMPHOIST=0`, `BUMPEDGE=0`, `AMODESHARE=0`, `LSR=0`, `AMODESPLIT=0`
removes the `lea`; a dump after every step shows the pipeline's `paramsink`
makes it (the header's index parameter becomes an address parameter, each
edge computing `iadd(iadd(x, x), base)`). `paramsink` takes no target, and
on x86-64 the sum it sinks is free in the load.

`PLIRON_PARAMSINK=0` on Linux, exact instructions against LLVM (min of 5),
default -> off: flate2_deflate 1.0215x -> 1.0022x, regex_search 1.0351x ->
1.0300x, hashbrown_100k 0.9944x -> 0.9849x (noisy), toml_roundtrip 1.1094x
-> 1.1102x, the rest equal; geomean 1.0134x -> 1.0092x. `paramsink.rs` is
not this lane's file, so the address case is undone on the Cranelift side
instead (`Context::x64_addr_param`,
`vendor/cranelift-codegen/PLIRON_PATCH.md` #183): flate2 1.0215x ->
1.0048x, nothing else moves. On Windows, where the gap was measured,
flate2_deflate goes from 1.051..1.063x to 1.009..1.013x of LLVM's time in
four tables of 11 and the geomean of the eight sits at 0.998..1.006x.

For the owner of `pliron-clif-opt`, what `PLIRON_PARAMSINK=0` gains beyond
that on x86-64:

- regex_search -0.6% instructions is one function,
  `LookMatcher::is_word_unicode` (22.8M of 368M): the final `cmp; setne`
  of the two word tests is sunk onto the edge ahead of the error branch,
  its result lands in a callee-saved register (one more `push`/`pop`
  pair) and is moved to `eax` in the return block. Three instructions a
  call. The other edges pass constants, which is the case the pass is
  for, so `ADDRPARAM=2` (every edge an `icmp`) does not see it.
- flate2's last 0.26% was not looked at.

### The calls, logged

- Opt-in in its first commit, as every new transform, and the x86-64
  default in the next: one workload gains on both hosts (flate2_deflate,
  the largest gap left on Windows), no instruction count rises, and the
  Windows rows that move with it move as much between two tables of one
  binary. What speaks against: serde_json's median is higher with the knob
  in two of the four Windows tables (0.990x -> 1.010x, 0.979x -> 0.997x)
  and lower in one (1.019x -> 1.009x), with none of its functions changed
  on Linux; taken as noise of a 23 ms run and logged here.
- The first version of the pass also rewrote parameters whose edge sums
  had other uses. Windows showed regex_search 1.2..1.7% slower with it in
  three tables while Linux counted 0.4% fewer instructions there: the
  rewrite saved nothing in `PikeVM::search_imp` and shifted its register
  allocation. Narrowed rather than argued with.
- Linux cycles in the plain build are placement: toml_roundtrip reads
  1.080x -> 1.101x with one instruction of its code different, and
  1.0872x -> 1.0852x once both sides align their branches
  (`PLIRON_X64_JCCALIGN=1`). Logged because a plain-build table on this
  host shows a toml loss that is not the pass.
