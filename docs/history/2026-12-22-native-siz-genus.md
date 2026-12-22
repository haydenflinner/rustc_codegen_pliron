# Native SIZ by genus: where the `.text` excess over LLVM is (2026-12-22)

Task `task_f23cc82084b4`. This applies the wasm op-genus method
(`2026-12-22-wasm-op-genus.md`, `2026-12-22-wasm-edge-copies.md`) to
native `__text` bytes. Host: macOS aarch64, release dylib at `f35b7ab1`,
the pinned `ctime-v3` inputs (`harness/ctime.py`), and
`PLIRON_STEPCACHE=0`. All sizes are exact `__text` bytes of the rlib
objects.

Tools: `harness/sizgenus/` (README there). `genus.sh NAME` builds LLVM,
the default and the ablations, then prints the residual class table.
`icf.py`, `dup.py` and `sites.py` give the census numbers below.

## Answer

- **The wasm insight transfers only in part.** Pass copies (jump
  threading, unrolling, unswitching, taildup, `bcheck` versioning) are
  14% of the excess on these four crates. On wasm they were the largest
  genus.
- **The largest genera are:**
  - the runtime-size `memcpy` expansion (24%);
  - register allocation: extra register moves and stack traffic in the
    residual (22%), mostly copies into call-argument registers and copies
    on jump/return edges;
  - emission padding (11%).
- **Machine outlining is not something LLVM has and we lack.**
  - LLVM's objects contain no `OUTLINED_FUNCTION_*`. At `-O`, rustc's
    LLVM runs the outliner only on `minsize` functions.
  - Our code repeats instruction sequences *less* than LLVM's does (8.7%
    vs 13.3% outlinable on regex-automata), because registers differ
    between copies.
  - An outliner would therefore be a lever beyond LLVM: about 6% of our
    bytes on all code (a speed trade LLVM declines at `-O`), and under 1%
    on cold code only. It is not the structural size project.
- **LLVM does have two size wins that we lack, both pure size:**
  - **MergeFunctions.** rustc runs it by default as
    `merge-functions=aliases`. Identical bodies in one CGU become aliases.
    Ours keep 30.7 KB of identical same-CGU bodies on seven inputs
    (regex-automata 16.8 KB, syn 9.8 KB). LLVM keeps 6.4 KB.
  - **Local-ThinLTO internalization.** Hidden globals that nothing calls
    any more get deleted. We keep 7.8 KB of uncalled global bodies on the
    four crates (regex-automata 6.8 KB).
- **Entry alignment.** LLVM does not pad function entries; we align every
  function to 16 bytes. On eight inputs that costs 35.7 KB of gaps, of
  which 26.9 KB sits ahead of functions that have no padded loop head, so
  that padding aligns nothing.

## The genus table (bytes over LLVM)

Each row is a knob-off delta or a census on that crate. Rows (a)-(c) are
single ablations and overlap a little: turning all of them off together
saves 108,188 B, against 114,896 B for their sum.

| genus | serde-json | miniz-oxide | num-bigint | regex-automata | sum | share |
|---|---:|---:|---:|---:|---:|---:|
| LLVM | 60,048 | 37,756 | 121,428 | 503,816 | | |
| pliron | 81,900 | 44,844 | 172,952 | 656,580 | | |
| **excess** | **21,852** (1.364x) | **7,088** (1.188x) | **51,524** (1.424x) | **152,764** (1.303x) | **233,228** | 100% |
| (a) pass copies, 8 duplicators off¹ | 1,252 | 1,812 | 7,764 | 22,572 | 33,400 | 14.3% |
| ⋯ jumpthread / punroll / unswitch / taildup / bcheck alone | -564 / 1,248 / -16 / 568 / 1,488 | 916 / 1,616 / 800 / 352 / 0 | 5,524 / 3,856 / 672 / 1,464 / 0 | 8,560 / 6,368 / 7,968 / 5,268 / 2,912 | | |
| (a') inliner warm calls (`INLINE_WARMCALLS=0`) | 1,468 | -704 | 192 | 10,464 | 11,420 | 4.9% |
| (b) runtime-size copy expansion (`MEMFAST=0`) | 9,376 | 2,272 | 7,444 | 37,628 | 56,720 | 24.3% |
| (c) padding: entry + loop alignment (`FNALIGN=4`, `ALIGN=0`) | 2,388 | 1,240 | 3,496 | 17,652 | 24,776 | 10.6% |
| ⋯ entry gaps / ahead of loop-free functions | 1,500 / 1,160 | 444 / 272 | 1,968 / 864 | 11,096 / 8,036 | 15,008 / 10,332 | |
| **residual with (a)+(b)+(c) off** | 9,620 | 2,072 | 33,368 | 79,980 | 125,040 | 53.6% |
| (e) ⋯ register moves + stack (RA) | 4,640 | 716 | 11,212 | 35,156 | 51,724 | 22.2% |
| ⋯⋯ moves into call-argument registers | 1,956 | 452 | 5,528 | 10,760 | 18,696 | |
| ⋯⋯ moves before a jump/return (edges) | 748 | 428 | 2,220 | 6,584 | 9,980 | |
| (d) ⋯ identical same-CGU bodies (MergeFunctions), ours minus LLVM's remainder | 264 | 44 | 676 | 14,464 | 15,448 | 6.6% |
| (d) ⋯ uncalled global bodies (internalization) | 500 | 320 | 212 | 6,764 | 7,796 | 3.3% |
| (c) ⋯ tables/literals in `__text`, epilogues beyond EPIMERGE, peephole shapes² | 1,328 | 1,144 | 2,892 | 7,664 | 13,028 | 5.6% |
| ⋯ the rest: branch/compare/memory shape, single-site bodies kept out of line³ | ~2,900 | ~0 | ~18,400 | ~15,900 | ~37,000 | ~16% |
| (d) outlining potential, ours (LLVM's own code)⁴ | 4,412 (4,728) | 1,284 (2,028) | 8,600 (15,252) | 40,924 (52,424) | | not excess |
| ⋯ cold sequences only, ours | 1,104 | 16 | 468 | 6,208 | 7,796 | |

1. `JUMPTHREAD`, `PUNROLL`, `UNSWITCH`, `PEEL`, `UNROLL`, `UNROLL2`,
   `TAILDUP`, `BCHECK` all `=0`. Jump threading *grows* serde-json when
   it is off.
2. Data islands: Cranelift puts `br_table` byte tables and literals at
   the function's end in `__text`; LLVM puts them in `__const`.
   Epilogues: `epi.py`. Peephole shapes (`pat.py`): `b.cc; b`
   two-way branches (+1,884 B on regex-automata), standalone extends
   (+1,344), and `cmp #0; b.eq` where `cbz` would do.
3. The residual less the measured items. On matched functions (same
   symbol on both sides) the residual is still led by moves:
   - serde-json +2,740 moves, +1,072 branches;
   - num-bigint +9,036 moves, +3,944 branches, +3,596 compares;
   - regex-automata +9,364 moves, +6,800 stack.

   Functions only we emit: regex-automata keeps 57 local functions with
   a single call site out of line (76.6 KB of bodies), which LLVM
   inlines. Native single-caller inlining is already on
   (`PLIRON_INLINE_ONCE=1` changes nothing); the inliner's guards
   refuse these. The bytes move rather than vanish, so the net saving
   is unknown.
4. Greedy repeated-sequence estimate (`dup.py`), LLVM-outliner-like
   legality: no LR/FP use, no SP writes, a call per site, and a `ret`
   unless the sequence ends in a tail jump.

The class view of the excess (serde-json, default build):

| class | excess B |
|---|---:|
| memory | +5,256 |
| register moves | +3,308 (after the `mov x, xzr` fix below) |
| branches | +3,248 |
| compute | +2,676 |
| compares | +1,992 |
| entry gaps | +1,500 |
| stack | +1,364 |

`MEMFAST=0` removes most of memory, compute and branches.

## Reading notes

- **Zeroing is a constant, not a move.** We zero a register with
  `mov xN, xzr` and LLVM with `mov xN, #0`. A first table counted ours as
  register moves (regex-automata +13 KB "fewer constants" on LLVM's
  side). `lib.py` counts both as constants.
- **Aliases.** LLVM's objects have symbols at one address
  (MergeFunctions). The loader counts an alias as a function of size 0,
  so `Builder::new` reads as matched, not as "only ours".
- **`PLIRON_FNALIGN=0` is a no-op.** The value must be a power of two, so
  the `0 B` in `2026-12-19-round10-endgame-attribution.md` measured
  nothing. `=4` is LLVM's layout.
- **num-bigint is 1.424x on the pinned inputs** (121,428 vs 172,952), as
  in `2026-12-21-pgo-size-scoping.md`. The `1.15x` in `PARITY.md`'s SIZ
  row is stale.
- **Same-symbol copies across CGUs.** These are local copies of
  `#[inline]` functions that stay out of line: num-bigint 9,824 B (LLVM
  3,240; `BigDigits::normalize` six times). `PLIRON_XCGU=0` does not
  change them. regex-automata is at LLVM's level.
- **Register-allocator knobs do not shrink the move genus.**
  - `PLIRON_ARGCOPY=0` grows serde-json by 1,856 B and num-bigint by
    4,300 B.
  - `ARGPARAM=2` grows them by 912 B and 520 B.
  - `RA2_COPYHINT=1` changes ±32 B.
  - `X30=0` changes ±112 B.

## Attack plan, ranked by bytes per unit of risk

1. **Native MergeFunctions at emission. Pure size, no speed cost.**
   - **What:** in each CGU, after code generation, hash every function's
     bytes together with its relocations. Emit an identical one as an
     alias symbol at the first one's offset. rustc already sanctions
     this for LLVM (`merge-functions=aliases`), so function address
     identity is not promised.
   - **Size:** about -30 KB on seven inputs. That is regex-automata
     1.303x -> about 1.270x and serde-json -1.2 KB, about 0.7% of the
     card's bytes.
   - **Scope:** one `cranelift-object` change plus the unwind entry
     (one FDE for both names). It lands default-off, then flips.
   - **Next step:** extend it to LLVM's thunk form (bodies equal up to
     the callee), measured before building.
2. **Entry alignment only where a loop is padded. Size, speed to
   measure.**
   - **What:** a function with no padded loop head gets 4-byte entry
     alignment, as LLVM's code has everywhere. The 16-byte rule exists
     so loop pads mean something (`function_alignment()`'s comment), and
     a function without pads has nothing to keep aligned.
   - **Size:** -26.9 KB on eight inputs (syn -11.1 KB, regex-automata
     -8.0 KB, regex-syntax -3.3 KB).
   - **Speed:** must be measured with held-out exact counts and
     `harness/placement.py`, since entry alignment moves every function.
3. **Internalize, then delete, uncalled hidden globals. Pure size.**
   - **What:** LLVM's local ThinLTO deletes bodies that no CGU calls any
     more; we keep them.
   - **Size:** -7.8 KB on four crates.
   - **Scope:** it needs the crate-wide reference set after the last CGU
     is compiled, and objects are emitted per CGU. That means either a
     post-pass over the emitted objects in `cgupool` or a decision
     before stage B. Medium.
4. **The register-allocation move genus (22%). The largest residual,
   structural.**
   - **Where:** 18.7 KB of the moves are copies into argument registers
     at calls, and 10.0 KB are edge/return copies. On matched functions
     the move excess holds like for like.
   - **First step:** a census of argument moves whose source dies at the
     call, which regalloc could have placed in the argument register
     directly. That census sizes a coalescing change before anyone
     writes one. It is the regalloc lane's item (memory note: regalloc
     is a standing priority).
5. **`memcpy` expansion (24%).** Already scoped as B5, a cheap helper
   calling convention (`2026-12-21-pgo-size-scoping.md`). It is the
   biggest single genus, but it trades speed until helper calls cost
   about two instructions.
6. **Pass copies (14%) and warm-call inlining (5%).** These are measured
   speed trades (`2026-12-20-ctime-v3-siz-attribution.md`). Leave them,
   unless a static cold rule finds copies that never run.
7. **Machine outliner.** A post-regalloc outliner saves at most about 6%
   of our bytes on all code, a speed trade LLVM itself declines at
   `-O`, and under 1% on cold code. It ranks below items 1-4. Revisit
   only for an `opt-level=s/z` story.
