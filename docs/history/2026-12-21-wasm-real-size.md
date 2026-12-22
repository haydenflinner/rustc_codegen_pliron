# 2026-12-21: what the real.sh wasm module's 1.24x is made of

`tests/wasm/real.sh` builds `tests/wasm/real` (sha256, base64+crc,
mandelbrot, nbody, word counts, records, matmul, sorts, binary search) as
a cdylib on both sides with `-Zbuild-std=std,panic_abort`, neither side
remapping paths. At `ad4ec614` (WCOAL_VAL on): pliron 175,574 B, LLVM
141,321 B, **1.242x**; run time geomean 1.18x, no mismatches.

The same tools as the bench module (`2026-12-21-wasm-module-size.md`):
`wasm-objdump -h`, per-function and per-family sizes with names
normalized, an opcode histogram, the branch-target classes and the
edge-copy shapes, plus a size sweep over pass switches (pliron side only,
each a fresh target dir).

## Sections

| section | LLVM | pliron | delta |
|---|---:|---:|---:|
| Code | 98,656 | 126,640 | +27,984 (82%) |
| name (custom) | 19,566 | 23,764 | +4,198 (12%) |
| Data | 22,322 | 24,347 | +2,025 (6%) |
| Type, Function, Global, Elem, ... | | | +46 |

**Code is op count, not op encoding.** 66,193 ops against 48,732
(**+36%**; the bench module is +19%), at 1.90 bytes per op against LLVM's
2.01. At LLVM's op count with our encoding the section would be ~92.7 KB,
smaller than LLVM's. By op: `local.get`/`local.set` +14.2 KB, `block`/
`br`/`end`/`br_if` +7.9 KB, `i32.const`/`i64.const` +3.2 KB, `call`
-2.4 KB (we inline more). These are the same op types as the bench module's
excess, but there `local.get` stayed at the same share of ops. Here the
whole excess follows from having more ops.

**Names** (+4.2 KB): 229 functions against 203, and longer names
(`sha256`, `b64_encode`, `b64_decode`, dlmalloc's `sys_alloc`,
`prepend_alloc`, ... kept as functions where LLVM inlined them; LLVM keeps
`dlmalloc::malloc` at 4,191 B and we keep it at 1,510 B plus its pieces).
Shipping builds usually strip this section.

**Data** (+2.0 KB): 33 panic-location path strings against 16. Nine are a
second copy of a path that is already in the module, about 1 KB:
`pliron-wasm-ld` does not merge equal strings across objects (wasm-ld
merges `.rodata.str*`). Eight files have panic sites that LLVM removed
and we keep: `dec2flt/decimal.rs`, `dec2flt/lemire.rs`, `fmt/num.rs`,
`ptr/mut_ptr.rs`, `sort/stable/drift.rs`, `sort/unstable/quicksort.rs`,
`str/pattern.rs`, `thread/local.rs`.

## Families (Code)

| family | LLVM (fns) | pliron (fns) | delta |
|---|---:|---:|---:|
| program (`wasmreal::real`, its closures and sort instances) | 24,038 (27) | 33,175 (40) | +9,137 |
| dec2flt (`f64::from_str`) | 6,393 (10) | 11,267 (6) | +4,874 |
| hashbrown | 2,114 (4) | 5,900 (9) | +3,786 |
| core::fmt | 12,328 (51) | 14,951 (45) | +2,623 |
| flt2dec / dragon / grisu | 19,325 (11) | 21,881 (11) | +2,556 |
| slice::sort (std instances) | 16,206 (18) | 17,882 (24) | +1,676 |
| core::str | 2,457 (2) | 3,724 (6) | +1,267 |
| alloc shims, hash, vec, dlmalloc, other | | | +2,415 |
| panic | 1,999 (21) | 1,548 (22) | -451 |

The two clusters examined in detail:

- **sha256**: LLVM's `run_sha256` (sha256 inlined) is 1,634 B, ours is 518 +
  2,366 = 2,884 B (1.77x, 1,630 ops against 783). Both unroll the 16
  big-endian word loads. LLVM reads each word with one `i32.load`. We do
  that for word 0 only. Words 1-15 are `i32.load16_u` plus two
  `i32.load8_u` with shifts and ors (+30 `load8_u`, +15 `load16_u`, +61
  `shl`, +56 `or`). The byte-load combine stops at the half word, so this
  is a missed load combine and not an encoding cost. wasm loads may be
  unaligned.
- **dec2flt**: 55 loops against LLVM's 29 for the same source (5,951 ops
  against 3,223). This is loop copies. We inline the slow path
  (`parse_long_mantissa`, `left_shift`, `right_shift`) into `from_str`,
  which is fine, but the loops arrive there duplicated.

## Size by pass switch (module bytes; base 175,574)

| switch | module | delta | run-time geomean vs LLVM (2 runs) |
|---|---:|---:|---|
| `PLIRON_PUNROLL=0` | 168,797 | -6,777 | 1.205, 1.208 (base 1.180, 1.187) |
| `PLIRON_WBRIF=0` | 172,100 | -3,474 | 1.179, 1.176 |
| `PLIRON_UNSWITCH=0` | 173,692 | -1,882 | |
| `PLIRON_LICM=0` | 174,118 | -1,456 | |
| `PLIRON_UNROLL=0` | 174,599 | -975 | |
| `JUMPTHREAD,PUNROLL,UNSWITCH,UNROLL=0` | 165,179 | -10,395 | 1.235, 1.243 |
| `PLIRON_LOOPROT=0` | 185,318 | +9,744 | |
| `PLIRON_INLINE_ONCE_WASM=0` | 181,117 | +5,543 | |

`PLIRON_JUMPTHREAD=0` is the category switch over `punroll`, `unroll` and
`loopdel` too (`pipeline::JT`): 167,875, the same as with `PUNROLL=0` as
well. Unchanged (within 150 B): `BUNROLL`, `UNROLL2`, `LOOPROT2`,
`TAILDUP`, `MERGETHREAD`, `BRTHREAD`, `SWITCH_GCC`, `EDGECONST`,
`WASM_INLINE`, `WASM_SMALLFN=120`.

punroll's loop copies are 6.8 KB, the largest single item, and they buy
about 2% run time. `WBRIF` (the `if` -> `block`+`br_if` rewrite kept for
the bench's `parse_only`) costs 3.5 KB here with no run-time effect on
these programs.

## Control flow (`brs.py`, `copies.py`)

| branch class | LLVM | pliron |
|---|---:|---:|
| `br` -> loop | 65 | 470 |
| `br_if` -> loop | 288 | 19 |
| `br` -> block | 521 | 1,277 |
| `br_if` -> block | 1,640 | 2,131 |
| `br`/`br_if` -> `br` (threadable) | 2 | 246 |
| `br`/`br_if` -> `end`; ... | 58 | 348 |
| `br` to the fall-through | 0 | 42 |

Edge copies (`local.get; local.set` pairs on edges): 2,604 against 1,336;
`set; br` 1,306 against 356.

## Verdict

The real.sh gap has the bench module's control-flow genus at about the
same scale per loop: 470 back edges closed with `br` against LLVM's 65,
and 246 threadable branches. On top of that it has a larger op-count genus
that the bench module does not show:

1. loop copies, which buy speed (punroll 6.8 KB, unswitch 1.9 KB, unroll
   1.0 KB);
2. a missed 4-byte load combine (sha256's word loads);
3. 1 KB of duplicate path strings, which is a linker string-merge fix;
4. panic sites that LLVM proved dead.

The back-edge `br_if` and branch-threading work (items 2 and 3) applies to
both modules.

## Back edges as one `br_if` (`PLIRON_WBACKBRIF`)

Most loop latches compute a header-parameter transfer on the back edge
and branch back with `br`, after a `br_if` out. That is 303 loops in the
bench module and 470 in real.sh, against LLVM's 46 and 65. Across the
whole std build, the `if` at a latch has the back edge on the true side
in most cases. The exit arm carries moves or code more often than not,
so the rewrite has to know what the exit path reads.

Waffle's stackify now forms `c; <moves>; br_if H; <exit>` when the locals
the moves write are dead on the exit path: not read by the exit edge's
arguments (rematerialized ones followed to their operands), and not live
on entry to the exit block. localify exports that live-in set. Details
are in `vendor/waffle/PLIRON_PATCH.md`.

The random-CFG test (`back_edge_brif_random_cfgs`) found the
rematerialized-argument case. Waffle rematerializes an edge argument such
as `i32.xor p, x` at the edge, so it reads `p`'s local after the moves
had rewritten it. Without the live-in check the same test hangs at seed
28.

| | bench module | real.sh module |
|---|---:|---:|
| before | 107,379 | 175,574 |
| `PLIRON_WBACKBRIF=1` | 106,554 (-825) | 174,410 (-1,164) |
| `br` -> loop (LLVM) | 303 -> 50 (46) | 470 -> 96 (65) |
| `br_if` -> loop (LLVM) | 10 -> 263 (222) | 19 -> 393 (288) |

Speed (the guardrail):
- Kernels with `--perturb=8`: geomean 0.896 -> 0.894 against LLVM, with
  every kernel's interval overlapping. parse_only 5.9% -> 4.1%, strwork
  1.5% -> 0.2%, hashmap 2.3% both.
- real.sh, four interleaved runs: geomean 1.181/1.217/1.188/1.184 off,
  1.178/1.181/1.200/1.203 on.

No divergence between bytes and cycles showed up, so there was no
hot/cold decision to bring back.

## Branch threading (`PLIRON_WTHREAD`)

The `br`/`br_if` -> `br`/`end` classes are the other control-flow excess.
The stackify tree knows where every `block` ends, so threading runs there:
each label moves to the outermost label that is the same place, and a tail
`br` that goes where the body falls anyway is dropped
(`vendor/waffle/PLIRON_PATCH.md`). wpeep's unused-block elision then
removes the blocks nobody names.

| | bench module | real.sh module |
|---|---:|---:|
| with `PLIRON_WBACKBRIF` | 106,554 | 174,410 |
| `PLIRON_WTHREAD=1` | 105,660 (-894) | 172,693 (-1,717) |

Bench branch classes: `br` -> `end` 69 -> 3, `br_if` -> `end` 113 -> 51,
`br`/`br_if` -> `br` 108 -> 33, tail `br`s that only fall through 16 -> 0.
What is left is mostly made by wpeep after the tree (its `if` rewrites).

Speed:
- Kernels with `--perturb=8`: geomean 0.895 both ways, every interval
  overlapping.
- real.sh, two runs each: 1.182/1.181 against 1.184/1.185, 0 mismatches.

The waffle test `cold_br.rs::coldbr_makes_err_arm_bare` checks a shape: an
`if` arm that is a bare `br`. Threading drops that `br` because it only
goes where the `if` falls, so the test pins `PLIRON_WTHREAD=0`, as it
already pinned `PLIRON_WBRIF=0`.
