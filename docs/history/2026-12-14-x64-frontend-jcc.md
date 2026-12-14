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
