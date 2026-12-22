# wasm size: pure wins, a peephole bug, punroll and WBRIF data (2026-12-21/22)

Follows `2026-12-21-wasm-real-size.md`. Sizes are the linked modules:
the wasm bench (`harness/v8/variant.sh`, LLVM `98,561 B`) and
`tests/wasm/real.sh` (LLVM `141,321 B`). Times are `bench/wasm/run.mjs
--perturb=8` medians against LLVM (8 layouts per kernel, ranges in
brackets) on a busy machine (load 5-27), and `tests/wasm/real.mjs`
(two interleaved rounds).

## 1. `PLIRON_LDMERGE_MASK`: sha256's word loads (default on)

`u32::from_be_bytes([c[4i], c[4i+1], c[4i+2], c[4i+3]])` reaches
`ldmerge` as slotprom's byte inserts into a promoted word:

    v25 = band v83, -65281          ; clear byte 1 (already 0)
    v26 = bor v25, (v86 << 8)
    v31 = band v26, -16711681       ; clear byte 2 (already 0)
    ...

Each mask clears only bits no byte already in can set, but `collect`
stopped at the `band`, so only word 0 and some half-words merged. With
`PLIRON_LDMERGE_MASK` the walk goes through a constant `band x, K` when
the bits the tree under it may set (`leaf_bits`: a shifted narrow load
sets its own bytes, anything else every bit) are inside `K`; trees under a
`band` that is not the identity are roots of their own in a second pass.
`term` also refuses volatile loads and big-endian wide terms now (the
merged load is little-endian).

- real.sh sha256: 30 `i32.load8_u` -> 0 (16 `i32.load` + bswaps),
  module `-270 B`; the wasm bench module is byte-identical (no such
  shape).
- Native has the same miss: in a scratch `from_le_bytes` copy of a
  `[u8; 64]` aarch64 went from 30 `ldrb` + 15 `ldrh` to 16 `ldr` (LLVM: 2
  `ldp`/`stp`); `chunks_exact(4)` + `from_be_bytes` 24 `ldp` + 16 `rev`
  and no byte loads. The eight held-out binaries are byte-identical with
  and without the knob, so no held-out program has the shape.
- Filetest `ldmerge_mask` (diffchecked): fails without the knob (no word
  load) and with an unguarded walk (diffcheck: semantics broken on the
  second word, whose mask clears a byte that is in).

## 2. `PLIRON_WASM_DATAMERGE`: identical constants (default on)

real.sh carried 33 `.rs` path strings where LLVM has 16: every CGU emits
its own copy of each anonymous constant it uses (`static_addr_of`
dedupes within a CGU only), mostly panic `Location`s and their file
names. The emitter now flags rustc's anonymous constant allocations
(`__rcg_alloc.N`, local, immutable, not TLS, `#[used]` or sectioned) as
`MERGEABLE` (bit 4 of the `pliron.link` data flags); `pliron-wasm-ld`
(`datamerge.rs`) gives live flagged objects with the same alignment,
bytes and relocation targets one address. Targets compare by class,
refined from "all distinct" in rounds (at most 8), so a `Location`
merges once its string has; statics are never flagged.

- real.sh `172,423 -> 170,751 B` (`-1,672 B`), bench `-32 B`, no
  mismatches. `PLIRON_WASM_LD_VERBOSE=1` prints the count.
- Test `tools/pliron-wasm-ld/tests/datamerge.rs` (two objects' copies of
  a location merge, `Location` included; a static and a constant of
  another alignment with the same bytes keep their own; fails with the
  flag test removed).
- **Native has it too**: duplicate `.rs` path bytes in the held-out
  binaries, ours vs LLVM's: regex 5,898 vs 553, html-rewriter 3,403 vs
  712, pulldown-cmark 1,643 vs 193. ld64 does not merge `__const` data;
  LLVM's lower count comes from its own module-level merging. A native fix
  would intern anonymous constants across a crate's CGUs in the backend
  (all CGUs run in one process) or emit them into a mergeable section; not
  done here.

## 3. A wpeep `btr` bug that `PLIRON_WBRIF=0` exposed

Timing `PLIRON_WBRIF=0` showed `chars_alpha` and `chars_mixed`
returning 0. Bisected: `PLIRON_WTHREAD=0` or `PLIRON_WASM_BTR=0` fixes it,
`PLIRON_WASM_PEEP=0` too. `btr_pass` (branch-tail fold) models which code
is dead after an unconditional branch and deletes dead branches without
any check; it resumed liveness at a construct's `end` only when the
branch's target was that construct or a branch to it was seen. An `if`'s
end is also reached by falling off its first arm, or, with no `else`, by
a false condition. After `if { } else { ...; br out } end; br 1` (a
`continue`) it took the `br 1` for dead and deleted it: the loop exited
instead of continuing. Before WTHREAD the first arm ended in its own
`br` to the end, which put that end in the resume set. Fixed (`a6d7c13c`):
per open `if`, whether the opener ran live, whether it has an `else`,
and whether the first arm fell off live. Default modules byte-identical;
gate --full under `PLIRON_WBRIF=0` clean (after `blk_hoist`, a shape
test of WBRIF's form, pinned its knob). Tests `btr_if_end_live_*`.

## 4. WBRIF: narrowed to `=lean`

real.sh decomposition said WBRIF costs `3.5 KB` with no run-time effect
there. On the bench it is not free:

| `PLIRON_WBRIF` | bench B | real.sh B | bench geomean | moved |
|---|---|---|---|---|
| default (all) | 105,628 | 170,751 | 0.895 | |
| `=0` | 103,099 | 167,118 | 0.902 | hmget -5.0 -> -3.1%, fib -7.3 -> +3.0% |
| `=exit` | 104,398 | 169,322 | 0.901 | hmget -2.9%, hashmap +2.7%, fib +1.7% |
| `=loop` | 104,467 | | 0.899 | fib -7.0 -> +1.6% |
| `=lean` | 104,543 | 169,352 | 0.894 (0.895) | none |

(each row timed against default in its own run; the default's geomean in
that run in parentheses where it differs.) `fib` is no loop but its body
is `if n < 2 {} else { loop }`: the guard of a loop. `=lean` rewrites
the `if`s inside loops and, outside loops, an `if` with one arm that has
no code of its own (moves at most and one `br`) and a `loop` in the other.
Every kernel inside its range; real.sh times unchanged (no WBRIF variant
moved a real.sh workload outside noise). It keeps 57% of WBRIF's bytes on
the bench and 62% on real.sh, against all the speed. Test
`wcoal_edge::wbrif_modes_random_cfgs` (all modes compute what `=0` does,
`=lean` no bigger than the full rewrite).

## 5. punroll: the data (no decision taken)

Existing size knobs: `PLIRON_PUNROLL_MAX` (transforms per function,
default 2), `PLIRON_PUNROLL_FNMAX` (skip functions over N instructions,
unset), `PLIRON_PUNROLL_GROWTH`/`_GROWTH_MIN` (growth budget per function,
opt-in, floor 256), `PLIRON_PUNROLL_COUNTED_WASM` (4) with `_FNMAX` (800)
and `_FNMIN` (opt-in).

Bench: module bytes and the 16-kernel geomean against LLVM; each
variant's run also timed the default or another variant, and the default
read 0.894-0.896 in every run. real.sh: module bytes and the workloads
that moved in two or three interleaved rounds (geomean 1.18-1.22 in every
row, nbody, sha256 and mandelbrot bimodal).

| knob | bench B | saved | bench geomean | bench kernels that lose | real.sh B | saved | real.sh that lose |
|---|---|---|---|---|---|---|---|
| default | 105,628 | | 0.895 | | 170,751 | | |
| `PUNROLL=0` | 101,993 | 3,635 | 0.930 | contains_rng +0.1 -> +12.7%, iterw -22.5 -> -5.2%, matmul -52.2 -> -38.0%, sortw -1.6 -> +1.9% | 164,061 | 6,690 | matmul 1.14x -> 1.43x |
| `PUNROLL_COUNTED_WASM=0` | 104,172 | 1,456 | 0.918 | contains_rng +12.4%, matmul -38.0%, sortw +2.9% | 167,251 | 3,500 | matmul 1.42x |
| `PUNROLL_COUNTED_WASM_FNMIN=100` | 105,046 | 582 | 0.903 | contains_rng +12.5%, sortw +2.7% | 170,116 | 635 | none |
| `PUNROLL_GROWTH=25`, `_MIN=32` | 105,316 | 312 | 0.894 | none | | | |
| `PUNROLL_GROWTH=10..50` (floor 256) | 105,628 | 0 | | | | | |
| `PUNROLL_MAX=1` | 104,440 | 1,188 | 0.895 | none | 169,292 | 1,459 | none |
| `PUNROLL_FNMAX=800` | 104,133 | 1,495 | 0.896 | none | 168,124 | 2,627 | none |
| `PUNROLL_FNMAX=400` | 103,384 | 2,244 | 0.896 | none | 165,312 | 5,439 | matmul 1.14x -> 1.42x |
| `MAX=1` + `FNMAX=800` | 103,821 | 1,807 | not timed | (kernel code unchanged but `k_iterw` +19 B) | 167,643 | 3,108 | none (3 rounds) |

The Pareto read: punroll's speed is in four bench kernels (contains_rng,
iterw, matmul, sortw) and real.sh's matmul, all from loops in functions
under 800 instructions, most of them `COUNTED_WASM`'s 4-wide unroll. Its
bytes are half there and half in big std functions no benchmark times
(dragon's `format_shortest`/`format_exact`, 5-6 KB each). `FNMAX=800`
takes the second half on both modules with every measured time kept;
`MAX=1` takes a smaller slice; `FNMAX=400` goes into real.sh's matmul.
Both caps are target-independent knobs today (`PUNROLL_MAX` is 2 on
every target, `PUNROLL_FNMAX` unset): a wasm-only setting would be a
`_WASM` value, and native was not measured here. Not changed: the
decision is the coordinator's.

Where the bytes are (bench, `PLIRON_PUNROLL=0` against default, per
function): dragon `format_shortest` +906, `format_exact` +573, bignum
`mul_digits` +639 (2,118 B: std's float formatting), then the kernels'
loops: `k_iterw` +415, `k_sortw` +206, `ipnsort` +198, `matmul` +188,
`k_contains_rng` +181, dlmalloc `add_segment` +112, `write_formatted_parts`
+110, `Chars::count` +90. The speed is in the second group; strwork, which
runs dragon, is no slower without the first.
