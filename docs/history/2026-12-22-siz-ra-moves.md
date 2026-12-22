# 2026-12-22: SIZ re-measured per crate; the RA move genus

Two questions. First, where does the SIZ axis stand per crate after
`PLIRON_MERGEFN`, `PLIRON_MEMFAST_BARE`, `PLIRON_RA2_MOVEHINT` and
`PLIRON_MEMFAST_LEAF`? Second, is the register-move excess (the largest
genus left in the size census) an architectural cost of SSA destruction
and regalloc2, or does LLVM really emit fewer moves for the same code?

## 1. SIZ at `642a59cd` (macOS aarch64, `ctime.py --runs 1`)

Machine-code bytes (`__text`, or the wasm `CODE` section), `ctime-v3`
inputs:

| input | LLVM B | pliron B | SIZ |
|---|---:|---:|---:|
| num-bigint | 121,428 | 168,380 | 1.387x |
| aho-corasick | 120,824 | 151,424 | 1.253x |
| regex-automata | 503,816 | 629,058 | 1.249x |
| serde-json | 60,048 | 73,904 | 1.231x |
| kernels | 29,468 | 35,436 | 1.203x |
| miniz-oxide | 37,756 | 44,184 | 1.170x |
| unicode-norm | 3,852 | 4,500 | 1.168x |
| regex-syntax | 218,052 | 242,830 | 1.114x |
| regex-wasm | 207,567 | 223,294 | 1.076x |
| kernels-wasm | 27,483 | 28,376 | 1.032x |
| futures-util | 3,692 | 3,732 | 1.011x |
| serde-derive | 1,865,008 | 1,793,264 | 0.962x |
| gimli | 60,348 | 49,656 | 0.823x |
| syn | 1,013,504 | 676,596 | 0.668x |
| total | 4,272,846 | 4,124,634 | 0.965x |

The geomean of the 14 inputs is 1.079x (the `707d74c5` card read 1.080x).
With the wasm bench module (1.029, carried over) the card is about 1.076,
rating 95, unchanged. The same run gave CMP 1.070x and MEM 1.042x. The
v1/v2 subsets are 0.999 and 1.031.

num-bigint is still the worst input at 1.387x (it was 1.424x before
MergeFunctions). The rest of the list is as before: aho-corasick,
regex-automata and serde-json are all near 1.25x. Seven inputs are
within 1.17x, and three are smaller than LLVM's. As a total, pliron is
3.5% smaller.

## 2. RA moves: census

The census compares register-to-register `mov`s (aarch64, sizgenus
`lib.cls`) in functions present in both builds, matched by symbol.

Encoding is not the issue. Every aarch64 instruction is 4 bytes, so the
"x64 2-byte mov" explanation does not apply on the platform of the card:
a move is a whole instruction on both sides.

Much of the raw excess is code volume: many of our matched functions are
2 to 4 times larger (inlining, unrolling). To separate volume from
allocation quality, functions were bucketed by size ratio. In functions
of about the same size (ratio 0.9 to 1.11), at `642a59cd`:

| crate | fns | insns | moves (LLVM vs ours) |
|---|---:|---:|---:|
| regex-automata | 139 | 1.002x | 1,295 vs 1,631 (1.26x) |
| num-bigint | 16 | 0.968x | 489 vs 688 (1.41x) |
| serde-json | 17 | 1.056x | 89 vs 89 (1.00x) |

So the conclusion is that LLVM emits materially fewer moves for code of
the same size, which makes the excess attackable. The like-for-like
excess has three parts:

- **Call arguments copied out of callee-saved registers.** A
  `stack_addr` (or a cheap constant) used by several calls is computed
  once and lives across the calls between them in a callee-saved
  register. Each call then copies it into the argument register: `add
  x20, sp, #K` once, then `mov x8, x20` per call. LLVM rebuilds the frame
  index at every use (`add x8, sp, #K`) and has no stack-address source
  among its argument moves. Ours has 1,948 + 796 B of such moves in
  regex-automata and 800 + 348 B in num-bigint, and constants add another
  320 / 268 B.
- **Identical move groups ahead of every jump into a join.** For example,
  num-bigint's `biguint_shl2` has `if .. { x = f() } else { x = g() }`,
  and each arm does `mov x21, x0; b join`. LLVM puts one copy after the
  join. Such groups (sites / bytes) are rare in LLVM's code and common in
  ours: regex-automata 500 / 1,576 B, num-bigint 147 / 384 B, serde-json
  100 / 320 B, miniz 35 / 96 B.
- **The rest:** shuffles at block boundaries where regalloc2's split
  pieces disagree. `POTTS` and `MOVEHINT` already work on these, and the
  existing RA knobs measured on the census only grow it.

No coalescing pass is missing between regalloc and emission:
`POTTS_COPY`, `RELOADCOPY` and the emitter's copy propagation already run
there. The first part above is an IR-level choice (what lives across
calls), and the second is a placement choice that no per-edge pass
makes.

## 3. Two passes

- **`PLIRON_ARGREMAT`** (vendored Cranelift, `Context::arg_remat`,
  compile path after `step_sink`). It targets call arguments that are a
  `stack_addr`, or an integer `iconst` with a one-instruction encoding,
  and that have more than one use. Such an argument gets its own copy of
  the defining instruction right before the call, and an original left
  without uses is removed. Test `tests/aarch64_argremat.rs`.
- **`PLIRON_RA2_EDGESINK`** (vendored regalloc2, `postopt::edge_sink`).
  It applies to a block every predecessor of which ends in the same move
  group ahead of an operand-free jump into it. The block takes the group
  once at its start, and each path still runs exactly one copy. Labels
  (`edit_vregs`) must match on stack moves, because they decide
  rematerialization and dead spill stores. A register move whose labels
  differ sinks unlabelled, and each predecessor keeps a labelled self-move
  (emitted as nothing), so that `PLIRON_CSETBR`'s use count still sees the
  value.

  The first version had two bugs. Its `edit_vregs` was not rebuilt in
  step with the edits, which tripped an emission assert (a float move
  rematerialized as an integer constant). It also turned a whole group's
  edits into self-moves, which gave a stack-to-stack move. Test
  `tests/aarch64_edgesink.rs`, run under `PLIRON_RA_CHECK=1`.

Size (`__text` bytes) on the four genus crates:

| | serde-json | miniz | num-bigint | regex-automata | total |
|---|---:|---:|---:|---:|---:|
| base | 73,904 | 44,184 | 168,380 | 629,058 | |
| ARGREMAT | -248 | -192 | -1,024 | -3,744 | -5,208 |
| EDGESINK | -272 | -32 | -800 | -1,932 | -3,036 |
| both | -552 | -240 | -1,872 | -6,012 | -8,676 (-0.95%) |

Held-out exact instructions, non-nop (callgrind, one copy):

| program | EDGESINK | both |
|---|---:|---:|
| blake3 | 0.000% | -0.071% |
| blind-sig | -0.054% | -0.034% |
| pulldown-cmark | -0.044% | -0.126% |
| regex | -0.034% | -0.066% |
| rust-compression | -0.005% | +0.007% |
| rust-html-rewriter | +0.007% | -0.131% |
| rust-json | -0.007% | -0.185% |
| rust-protobuf | +0.001% | -0.023% |

ARGREMAT alone gave json -0.179%, html -0.138%, blake3 -0.071%,
blind-sig -0.056%, pulldown -0.055%, regex -0.046%, protobuf -0.026% and
compression +0.010%. compression's +0.010% (BrotliHistogramCombine
+2.8k, HqZopfli +1.9k, ClusterHistograms -0.9k: a different register
assignment) is logged as accepted.

After both passes, the move ratio against LLVM is:

| crate | like-sized functions | all matched |
|---|---|---|
| regex-automata | 1.26x -> 1.15x | 1.18x -> 1.09x |
| num-bigint | 1.41x -> 1.32x | 1.91x -> 1.64x |
| serde-json | | 1.42x -> 1.32x |

Gate: passes at the default and with both knobs on. Two shape checks
needed a pin, `PLIRON_ARGREMAT=0`, because their spill or reload shape
no longer exists under it:

- the `spills` stanza's frame-info legs;
- `repro_serde_json`.

Crates tier 2 with both on: 34/34, no pliron-only failure. Both knobs
were flipped in `0966df53`. `ARGREMAT` is on for aarch64 only, where it
was measured (`=1` turns it on for any target). `EDGESINK` is on for
every target, but it was not measured on x86-64.

`ctime.py --runs 1` at `0966df53` gives SIZ (14 inputs) 1.079x ->
1.073x, a total of 4,088,954 B (-35.7 KB). The card with the wasm module
is 1.070, rating 95.1 (was 94.7). The inputs that moved:

| input | LLVM B | pliron B | SIZ | delta B |
|---|---:|---:|---:|---:|
| num-bigint | 121,428 | 166,508 | 1.371x | -1,872 |
| aho-corasick | 120,824 | 150,184 | 1.243x | -1,240 |
| regex-automata | 503,816 | 623,046 | 1.237x | -6,012 |
| serde-json | 60,048 | 73,352 | 1.222x | -552 |
| kernels | 29,468 | 35,356 | 1.200x | -80 |
| miniz-oxide | 37,756 | 43,944 | 1.164x | -240 |
| regex-syntax | 218,052 | 240,870 | 1.105x | -1,960 |
| futures-util | 3,692 | 3,700 | 1.002x | -32 |
| serde-derive | 1,865,008 | 1,778,544 | 0.954x | -14,720 |
| syn | 1,013,504 | 667,612 | 0.659x | -8,984 |

The wasm inputs did not change, because neither pass runs there.

The same run's CMP read 1.152x, but that number is not usable: `kernels`
read 8.84x, a cold step cache after the release rebuild.

## 4. What is left

- **Partial join groups.** 469 identical-group sites remain in
  regex-automata (1,496 B at most). These are joins where only some
  predecessors share the group, or where a predecessor ends in a
  conditional branch. Sinking them needs a new landing block shared by
  those predecessors, which saves (N-1)·k moves for one jump. regalloc2
  cannot add blocks; this would be emission-level block surgery.
- **Volume.** num-bigint's like-for-like moves are still 1.32x, but its
  whole-crate excess is mostly size: matched functions have 1.26x LLVM's
  instructions. The size axis is now mostly a code-volume question
  (inlining and unrolling decisions), not an allocation question.
