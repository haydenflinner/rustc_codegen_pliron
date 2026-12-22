# 2026-12-22: SIZ closing statement

This closes the code-size round of 2026-12-22. It gives the final
per-crate table, an account of what the remaining excess is made of
(tradeoff, waste or structural), and where the axis's floor lies at the
current speed choices.

Rounds before this one:

- `2026-12-22-native-siz-genus.md`, the genus method;
- `2026-12-22-native-siz-attack.md`, MergeFunctions;
- `2026-12-22-memcpy-frontier.md`, BARE, MOVEHINT and the leaf copy
  helper;
- `2026-12-22-siz-ra-moves.md`, ARGREMAT and EDGESINK.

## 1. Final table

The card is measured on macOS aarch64 with `ctime.py --runs 1` at
`0966df53`. Later commits change only x86-64 code.

| input | LLVM B | pliron B | SIZ |
|---|---:|---:|---:|
| num-bigint | 121,428 | 166,508 | 1.371x |
| aho-corasick | 120,824 | 150,184 | 1.243x |
| regex-automata | 503,816 | 623,046 | 1.237x |
| serde-json | 60,048 | 73,352 | 1.222x |
| kernels | 29,468 | 35,356 | 1.200x |
| unicode-norm | 3,852 | 4,500 | 1.168x |
| miniz-oxide | 37,756 | 43,944 | 1.164x |
| regex-syntax | 218,052 | 240,870 | 1.105x |
| regex-wasm | 207,567 | 223,294 | 1.076x |
| kernels-wasm | 27,483 | 28,376 | 1.032x |
| futures-util | 3,692 | 3,700 | 1.002x |
| serde-derive | 1,865,008 | 1,778,544 | 0.954x |
| gimli | 60,348 | 49,668 | 0.823x |
| syn | 1,013,504 | 667,612 | 0.659x |
| total | 4,272,846 | 4,088,954 | 0.957x |

The geomean is 1.073x. With the wasm bench module (1.029) the card is
1.070, rating 95.1. It was 1.134x (rating about 91) this morning, before
MergeFunctions.

**Rating arithmetic.** Rating 96 needs a card of 1.057, which is 1.2%
off every input on average. Rating 97 needs 1.043.

## 2. What the excess is made of now

The breakdown is on the four genus crates. sizgenus ablations are run
at `7c1f87a9` (the same code as the table): `harness/sizgenus/genus.sh`,
with the results under `SIZGENUS_OUT`. Each row is the bytes that one
ablation removes. The ablations overlap a little: all of them together
remove 97,816 B (53% of the excess), against 113,220 B for their sum.

| genus | serde-json | miniz | num-bigint | regex-automata | sum | share | morning |
|---|---:|---:|---:|---:|---:|---:|---:|
| excess over LLVM | 13,304 | 6,188 | 45,080 | 119,232 | 183,804 | 100% | 233,228 |
| runtime-size copy expansion (`MEMFAST=0`) | 7,400 | 1,728 | 5,328 | 33,244 | 47,700 | 26.0% | 56,720 |
| pass copies (8 duplicators off) | 1,808 | 1,924 | 7,696 | 21,984 | 33,412 | 18.2% | 33,400 |
| padding: entry and loop alignment | 2,212 | 1,216 | 3,448 | 15,620 | 22,496 | 12.2% | 24,776 |
| inliner warm calls (`INLINE_WARMCALLS=0`) | -196 | -704 | 128 | 10,384 | 9,612 | 5.2% | 11,420 |
| **residual, all of the above off** | 2,904 | 1,680 | 29,488 | 51,916 | 85,988 | 46.8% | 125,040 |
| ⋯ register moves + stack in the residual | 2,520 | 348 | 7,084 | 22,284 | 32,236 | 17.5% | 51,724 |
| ⋯ tables in `__text` (LLVM: `__const`) | 436 | 148 | 816 | 1,716 | 3,116 | 1.7% | |
| ⋯ standalone extends | 176 | 600 | 460 | 1,228 | 2,464 | 1.3% | |

The ablation notation, in the same order as the table:

- `MEMFAST=0` turns off the runtime-size copy expansion.
- The pass copies are the eight duplicators: `JUMPTHREAD`, `PUNROLL`,
  `UNSWITCH`, `PEEL`, `UNROLL`, `UNROLL2`, `TAILDUP`, `BCHECK`.
- The padding row is `FNALIGN=4` with `ALIGN=0`.
- The "residual, all of the above off" build turns all of these off
  together.

Since the morning the excess on these four crates fell by 49.4 KB (21%).
Most of the fall is in the residual: −39 KB, of which MergeFunctions is
about 20 KB. The register-allocation part fell by 19.5 KB.

### Tradeoff: about 53% of the excess (the ablations together)

These bytes buy speed, and each was measured as a speed win when it went
in.

- **Copy expansion (26%).** This is the memcpy inline tiers, ahead of or
  instead of calls into libc. `MEMFAST_BARE`, `MEMFAST_STRIDE` and
  `MEMFAST_LEAF` already took what was free. `MEMFAST_DROP` (the
  measurement probe) shows each remaining tier costs 0.1-0.8% executed
  instructions on json, protobuf, pulldown and html (`memcpy-frontier`).
- **Pass copies (18%).** These are unrolling, jump threading,
  unswitching, taildup and bounds-check versioning. LLVM at `-O3` does the
  same kinds of copying, but less of it in these crates. jumpthread
  *shrinks* serde-json.
- **Padding (12%).** Loop alignment pads are a speed choice.
  `PLIRON_FNALIGN_LOOPONLY=1` (entry alignment only where a loop asks for
  it) gives −25 KB on the eight sizgenus inputs, but held-out cycles move
  both ways (compression −1.0%, json +1.7%): measured mixed, opt-in.
- **Warm-call inlining (5%).** This is regex-automata only, and it is
  where the speed is.

### Waste: what was found and what is left

Pure size waste found this round, all of it now taken:

| change | size |
|---|---|
| MergeFunctions (`MERGEFN`) | −53 KB |
| `MEMFAST_BARE` | −9 KB |
| `MOVEHINT` | −10.5 KB |
| the leaf copy helper | −3.5 KB |
| ARGREMAT + EDGESINK | −35.7 KB |

What is left, about 6.5 KB on these four crates (3.5% of the excess):

- **Identical edge-move groups at joins (~1.4 KB).** These are joins
  where some but not all predecessors share a move group (§3).
- **Standalone extends (~2.5 KB).** These are `uxtb`/`sxtw` with no
  folding consumer. `EXTCLEAN` and `CMN_NARROW` took the common shapes;
  the rest are scattered.
- **Jump tables and literals in `__text` (~3.1 KB).** This is an
  accounting difference, not waste: Cranelift emits them in the
  function, LLVM in `__const`. Moving them would change which section
  the bytes are counted in, not the binary.

### Structural: the rest of the residual (about 43% of the excess)

**Register allocation (17.5%).** This is regalloc2 against LLVM's greedy
allocator: split placement, plus stack traffic where we spill and LLVM
rematerializes or splits. On functions of the same size our moves are
1.15x LLVM's (regex-automata) and 1.32x (num-bigint). Existing RA knobs
measured on the census grow it (`native-siz-genus`). What is left is
allocator quality, a regalloc project, not a size lever.

Of the residual's 47%, register allocation is 17.5% and waste about 3.5%.
The other 26% is mostly which functions exist, and num-bigint's
branch/compare shapes.

**Which functions exist.** At the
default, regex-automata's excess splits as:

| part | bytes |
|---|---:|
| matched functions | 422,368 -> 482,658, +60.3 KB |
| functions only we emit, net | 520 at 140.4 KB vs 421 only LLVM emits at 81.4 KB, +58.9 KB |

With the ablations on, the matched part is only +3.4 KB. Inlining moves
bytes between functions, so this part is decided by the inliner, not
by the code generator.

**num-bigint.** It is the worst input (1.371x), and its residual is the
largest share of its own excess: 29.5 KB of 45.1 KB. It is +5.4 KB in
branches and +4.8 KB in compares. These are carry and `i128` shapes:
the `i128`-egraph arc on the other lane (`PLIRON_EGSAFE_I128` and the
carry chains) owns it. This round did not touch it.

## 3. Partial join groups (scoped, not built)

After EDGESINK, regex-automata still has 469 jump sites whose move group
matches another jump into the same join (`edgedup2.py`, in this round's
scratch). They split two ways:

| kind | regex-automata | num-bigint | serde-json | miniz |
|---|---:|---:|---:|---:|
| the join's fall-through predecessor ends in the same group: retarget the jumps into it | 225 sites, 1,096 B | 50, 224 B | 15, 64 B | 10, 48 B |
| a new landing block (net of its jump) | 324 sites, 396 B | 103, 96 B | 80, 140 B | 29, 28 B |

The landing-block half is not worth anything (about 0.6 KB in all).

The first half is LLVM's tail merging: a jump into the middle of the
fall-through block's tail. In our emitter that is a new entry point
inside a block. Several emission-time analyses assume a block is entered
only at its top, and would each need a reset at the new label:

- the copy-propagation classes (`mcp` / `vclass`);
- the flag state `CSETBR`/`FLAGDUP` track;
- `EMITCSE`'s sole-entry facts;
- reload folding's live-out;
- `DEADCONST`'s overwrite scan.

regalloc2's output cannot express it either, because it cannot add
blocks. That is the interaction the task named as the stopping point: at
most 1.4 KB, at a correctness risk in emission. Not built.

## 4. x86-64 check of the two RA passes

This was measured on big-vps (i7-7700, Linux), with exact
`instructions:u` on the 8-app bench and appbench-ext. The build is at
`7c1f87a9`, where ARGREMAT was still aarch64-only. Checksums are equal in
every run.

**ARGREMAT scoping.** The default build and `PLIRON_ARGREMAT=1` differ
(`.text` hashes differ), so ARGREMAT was off on x86-64, as landed.

| workload | `EDGESINK=0` (cost of turning it off) | `ARGREMAT=1` |
|---|---:|---:|
| hashbrown_100k | +1.010% | +0.042% |
| regex_search | +0.341% | -0.029% |
| syn_parse | +0.239% | -0.134% |
| flate2_deflate | +0.129% | -0.038% |
| petgraph_alloc | +0.126% | +0.004% |
| tiny_skia_2d | +0.071% | -0.124% |
| toml_roundtrip | +0.057% | -0.199% |
| serde_json | +0.020% | -0.441% |
| lz4_roundtrip | 0.000% | -0.077% |
| bigint_modpow | +0.004% | -0.014% |
| `.text` (8-app + ext) | +11,520 B | -10,336 B |

- **EDGESINK holds on x86-64,** and its speed effect is larger there than
  on aarch64. On x86-64 a register move is 3 bytes, so the size win per
  move is smaller, but there are more of them. Joins whose predecessors
  then hold only a jump are threaded away at emission.
- **ARGREMAT also wins on x86-64.** It has been the default there since
  `d260f8b3`, with hashbrown +0.042% logged as accepted. Windows was not
  measured; its argument registers differ but the rewrite is the same.

## 5. Floor

At the current speed choices the card sits at 1.070 (rating 95), and
pure size waste is down to about 6.5 KB on the four genus crates. That
6.5 KB is under 0.3% of the card's bytes, so the floor at these speed
choices is about 95. Getting past it takes one of these:

- **Trade speed for bytes.** The table below lists each lever with what
  it is worth, if taken whole (rough estimates).

  | lever | if taken whole |
  |---|---|
  | entry alignment (`FNALIGN_LOOPONLY`) | about +0.4 rating, mixed cycles |
  | dropping the copy tiers | costs 0.1-0.8% instructions per tier |
  | less unrolling | |

  The project's rule is not to trade measured speed wins for size, so
  none of these is proposed.
- **Retune the inliner for size where it buys nothing.** regex-automata's
  function-set excess (+58.9 KB) is the largest single block. It is an
  inliner cost-model project (which single-site bodies stay out of line,
  which warm calls go in), and every change there has to be measured for
  speed.
- **num-bigint's carry and `i128` code,** which the other lane owns.
  Every 10% off num-bigint is about 0.7% off the geomean (one input in
  14).
- **Register allocation quality,** a regalloc project: the residual's
  17.5%, about 1.15-1.3x LLVM's moves on like-sized code.

SIZ can be declared done at 95 for this phase. The excess left is either
speed bought on purpose or structural work owned by another lane or
project.
