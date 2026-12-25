# 2026-12-25: fdeflate's lookup chain and spill pairing (`PLIRON_A64_NARROWADD`, `PLIRON_EDITPAIR_SORT`)

Both default on for aarch64 since the same day (`=0` off each).

After the Paeth chain (`2026-12-25-paeth-chain.md`), image's largest
cycles excess was fdeflate's `read_compressed`: macOS samply put it at
11.6% of our time and 8.8% of LLVM's (inlined into `read` there). Exact
counts: 20.29M against LLVM's 19.24M.

## The chain

The literal fast path does three dependent table lookups, each shifting
the bit buffer by the bits consumed so far:

    e1 = t[(bits >> n) & 4095]; n1 = n + e1 as u8;
    e2 = t[(bits >> n1) & 4095]; ...

The CLIF is `iadd.i8 (ireduce.i8 e1), (ireduce.i8 n)` feeding `ushr.i64
bits, _`. The aarch64 `ireduce` rule (PLIRON) materializes every narrow
`ireduce` as `uxtb`, so each lookup was `ldr; uxtb; uxtb; add; lsr; and;
ldr`. LLVM's is `ldr; add; lsr; and; ldr`. The two `uxtb`s are on the
chain: one cycle per lookup.

**`PLIRON_A64_NARROWADD=1`** (vendored lowering, rules `iadd_narrow_src`
and `isub_narrow_src`): an `i8`/`i16` add or sub with an `ireduce` operand
of an `i32`/`i64` adds the wide registers. A sum's low bits depend only on
its operands' low bits, and `wide_uext_clean` never calls an add clean, so
whoever reads the narrow result extends it as before (a `uextend` of it
folds into the next add's `UXTB` operand). Constants, shifts, multiplies
and extensions keep their own operand rules. A first version also read
`i8`/`i16` sources: png's `Avg` unfilter, `ireduce.i8 (ushr.i16 s, 1)`,
went from one `ubfx` to `uxth; lsr` (`unfilter` +21.6k), so only
`i32`/`i64` sources are read.

Repro (`$S/fdd`: fdeflate 0.3.7 decompressing a fixed buffer, 200 iters,
macOS `/usr/bin/time -l`, four runs each):

| build | m0 instr | m0 cycles | m1 instr | m1 cycles |
|---|---:|---:|---:|---:|
| LLVM | 3108M | 889-892M | 5101M | 1464-1468M |
| pliron | 3538M | 977-980M | 5806M | 1604-1606M |
| `NARROWADD=1` | 3416M | 884-887M | 5602M | 1448-1452M |
| both knobs | 3416M | 883-887M | 5603M | 1448-1453M |

## A regalloc lottery, and the pairing behind it

On its own, NARROWADD cost zstd +0.09% exact (`decode_sequences_without_rle`
+282k). The code it changed was the expected `uxtb; add` -> `add`, but the
function's register assignment moved: a call's spill group in the decode
loop went from 5 `stur` + 3 `stp` to 7 `stur` + 2 `stp`. Both builds' groups
had adjacent slots (`[sp, #0x50]`, `[sp, #0x58]`, ...) in an order
`EDITPAIR` could not use: it fuses only neighbouring edits, and regalloc2
emits a group in its own order. Sorted by slot, the 11 stores are 6
instructions.

**`PLIRON_EDITPAIR_SORT=1`** (vendored emission, `pliron_epsort_runs`):
a run of consecutive spills to distinct slots, or of consecutive reloads
into distinct registers, has no dependence inside it and is sorted by slot
index. Reg-reg moves, slot-to-slot moves and instructions end a run; runs
stop at the tail-dup copies and over 32 edits stay; only on a backend whose
`fuse_with_next` pairs (`PLIRON_PAIRS_EDITS`: aarch64).

The first version sorted after EMITCSE had recorded the positions of the
reloads it drops (`mirror_dead`), so the wrong reload was dropped: regex,
rust-compression and sha2 segfaulted under callgrind. It runs ahead of
EMITCSE now. The corpora would not have shown it (`clif-check report`
interprets CLIF, not machine code); the held-out runs did.

Alone, the sort changes no function for the worse in either corpus: std
60 functions, -63 static instructions, -6.8k weighted; clcg 413, -692,
-158k (-0.19%).

## Measurements

Exact counts (callgrind, aarch64-linux-musl), against the default:

| | `NARROWADD` | `EDITPAIR_SORT` | both |
|---|---:|---:|---:|
| image | 0.9716x -> 0.9686x | 0.9715x | **0.9684x** |
| image `read_compressed` | 20.29M -> 19.56M | 20.28M | 19.54M (LLVM 19.24M) |
| zstd | +0.09% | -0.17% | -0.17% |
| other 7 popular | = | = | = (tokio -10) |
| held-out 7 | within 0.02% | within 0.01% | within 0.012% |
| blind-sig | +0.02% | +0.02% | +0.06% (allocator and RNG functions; `montgomery` -8.7k) |
| std corpus static / weighted | -9 / -2 | -63 / -6.8k | -72 / -6.3k |
| clcg static / weighted | -16 / +9.7k | -692 / -158k | -707 / -148k |

clcg's +9.7k under NARROWADD alone is one function,
`Context::affine_const_select` (2,500 instructions, weighted 768k): one
`uxtb` goes, and the rest of the function's allocation moves (edge-move
shuffles in depth-3/4 blocks). Accepted as a lottery; with the sort it is
absorbed.

macOS image (`bench/popular/run.py image`), two runs at load average
13-28 (other agents), ratios to LLVM:

| side | instr | cycles | ms |
|---|---:|---:|---:|
| default | 0.9767 / 0.9768 | 0.9900 / 0.9975 | 0.9916 / 0.9930 |
| `NARROWADD` | 0.9726 / 0.9736 | 0.9757 / 0.9816 | 0.9790 / 0.9782 |
| `EDITPAIR_SORT` | - / 0.9767 | - / 0.9966 | - / 0.9901 |
| both | 0.9740 / 0.9736 | 0.9856 / 0.9916 | 0.9830 / 0.9793 |

Both knobs read 1% more cycles than NARROWADD alone in each run, with the
same instructions in the second; the sort changes only `read_compressed`
in image (-27k instructions), and on the repro both builds run the same
cycles. Taken as placement under load, not measured further.

Tests: `pliron-clif-opt/tests/aarch64_narrowadd.rs` (the chain and an
`i16` sub, run on 20k random inputs each; the shape checks fail with the
knob off), `pliron-clif-opt/tests/editpair_sort.rs` (runs the vendored
`pliron_epsort_selftest`: which runs move; fails when the distinctness
check is dropped).
