# x86-64 appbench-ext attribution and the platform-knob audit (2026-12-22)

The 2026-12-21 re-rating (`2026-12-21-x64-rerating.md`) left
appbench-ext at **1.150x** LLVM's exact instructions on x86-64, the worst
x64 runtime row. The same five programs are **1.076x** on macOS
(aarch64). This note:

- audits the default-on knobs that were tuned on aarch64 and never
  measured on x86-64;
- splits the gap by program and by function;
- lands three x64-only fixes, which take the row to about **1.128x**.

It does not edit `PARITY.md`.

## 0. Method

- Host: `big-vps` (i7-7700, shared, load 7 – 30 during this work).
- Measure: Linux `perf stat -e instructions:u`, the minimum of 2 runs per
  workload. Exact instruction counts do not move with load. Cycles were
  not read.
- Builds: the 8-app bench (`bench/appbench`) and appbench-ext
  (`bench/appbench-ext`) were built per variant against one dylib, with
  `/root/x64-sweep.py SPECFILE WORKER NWORKERS`. When a variant's
  `.text` hash equals the base's, the workloads are not run. The script
  also records every workload's checksum; all variants below match the
  base's checksums.
- Per-function work used:
  - callgrind (`--dump-instr=yes`) on both binaries;
  - `clif-check vcode` with `CLIF_CHECK_TRIPLE=x86_64-unknown-linux-gnu
    CLIF_CHECK_FP=0` on an appbench-ext corpus (4,278 functions);
  - inliner remarks (`PLIRON_REMARKS`);
  - perf uprobes (`perf probe -x BIN -a 'name=FILEOFF'`; the address is
    a file offset, vaddr minus 0x1000 for these binaries) to count block
    executions in native runs.

## 1. Per-program split

Exact instructions, ratio to LLVM, main at `0aa722f9`:

| program | x86-64 | aarch64 (macOS) | after this note (x86-64) |
|---|---|---|---|
| lz4_roundtrip | 1.067 | 1.127 | 1.067 |
| fft_f64 | **1.293** | 1.060 | 1.275 (`TWOADDR_F` -1.42%) |
| petgraph_alloc | **1.202** | 1.121 | 1.193 (`SELCARRY` -0.74%) |
| bigint_modpow | **1.240** | 1.062 | 1.150 (`IVPTR_X64IDX` -7.32%) |
| chacha_arx | 0.979 | 1.012 | 0.979 |
| geomean | 1.150 | 1.076 | ~1.128 |

The x86-64-only damage is in fft, bigint and petgraph. lz4 is worse on
aarch64.

## 2. The knob audit

### 2.1 Static: which defaults were ever measured on x86-64

A default is platform-scoped only when its code says so. Two forms do
that:

- a pass reads `Target` (`is_x64`, `is_aarch64`, `post_index`, ...);
- a knob name carries a target suffix (`_X64`, `_WASM`, `_NATIVE`), or a
  vendored knob is read in one ISA's lowering.

Everything else in `DEFAULT_ON` (290 entries), `DEFAULT_VALUES` (65) and
the 69 `Gate::Env` pipeline steps is on for every target.

The AGENTS.md knob notes and the history notes were mined for x86-64
evidence. Most of the default-on knobs from 2026-11-13 to 2026-11-25
were measured with aarch64 callgrind on the held-out programs and with
wasm kernels, and never on x86-64. Among them:

- every `PLIRON_RA2_*` except `REGION` and `HOLEVICT`;
- `LOOPROT_MULTI`, `LATCHSPEC_LIVE`;
- `PARTINLINE(_WIDE)`, `MERGETHREAD(2)`, `JOINCMP`, `BRTHREAD`, `EQTREE`;
- `SWITCH_GCC=3`, `SELARGS_EXT`, `AMODESPLIT`, `ARGPARAM`, `DEADCONST`,
  `CSE_SYM`, `TAILARGCOPY`, `SLOTCOMB`;
- `MEMCPYOPT_SRCFWD`, `SCOPED_NOALIAS`, `CLOSELATCH`;
- `INLINE_WARMCALLW`, `COUNT_SWAP`;
- the loop/IV steps `ivptr`, `ivdown`, `postinc`, `bumpedge`, `bumphoist`,
  `looprot`, `latchspec`, `punroll`, `unroll2`, `ivmerge`, `demanded`.

`VEC_LOADFWD` was the first of these found to invert on x86-64 (§4 of
the re-rating note).

### 2.2 Empirical: every off switch on x86-64

Each `K=0` variant (or `K=<old value>`) was built and run on the 8 apps
plus appbench-ext, against the base dylib (`0aa722f9`). Rows show
changes of at least 0.05% (exact instructions, the variant against the
base; **positive means turning the knob off costs instructions**, so the
default helps).

Wave 1 (regalloc, inliner, CFG, memory knobs; all 79):

| off switch | .text app / ext | changes |
|---|---|---|
| `RA2_REGION=0` | +28.3 / +13.3 KB | petgraph +6.53%, tiny_skia +4.18%, flate2 +2.82%, regex +2.54%, lz4 +1.08%, toml +0.97%; hashbrown -2.83% |
| `UNROLL2=0` | -1.9 / -2.0 KB | flate2 +30.5%, fft +14.9%, regex +8.65%, sha256 +2.26% |
| `IVMERGE=0` | +1.2 / +5.1 KB | fft +10.6%, lz4 +5.86%, flate2 +0.40%, toml +0.40% |
| `DEMANDED=0` | +3.9 / +0.1 KB | regex +3.18%, petgraph +1.73%, lz4 +1.46% |
| `LUCARRY=0` | +1.1 / +0.7 KB | bigint +3.13% |
| `PUNROLL_DWLATCH=0` | +1.4 / +0.6 KB | fft +2.82% |
| `RA2_MAXSPLITS=2` | -1.3 / -0.9 KB | regex +1.75%, hashbrown +1.15%, petgraph +0.38%; bigint -0.40%, sha256 -0.38%, lz4 -0.29% |
| `RA2_REGION_CAP=1` | +0.9 / +1.2 KB | lz4 +1.75%, toml +0.44%, tiny_skia +0.37% |
| `RA2_POTTS=0` | +13.3 / +2.1 KB | petgraph +0.67%, sha256 +0.32%, toml/tiny_skia/lz4 +0.2% |
| `RA2_POTTS_PIECES=0` | +10.6 / +1.4 KB | petgraph +0.71%, sha256 +0.32% |
| `RA2_POSTOPT=0` | +8.6 / +3.2 KB | petgraph +0.48%, syn +0.20% |
| `RA2_RELOADCOPY=0`, `RA2_NOPINMERGE=0` | +4.5 / +1.2 KB | hashbrown +1.2..1.3% |
| `LATCHSPEC_LIVE=0` | -0.1 / +0.7 KB | hashbrown +0.72%, petgraph +0.32%, flate2 +0.26% |
| `LICM_INNERPRESS=1` | +0.7 / +0.2 KB | chacha +1.88%; petgraph -0.97% |
| `LOOPROT_MULTI=1` | -8.9 / -0.2 KB | lz4 +4.58%, flate2 +2.16%, syn +0.48%; bigint -3.72% |
| `COUNT_SWAP=0` | +1.2 / -3.6 KB | petgraph +0.45% |
| `MERGETHREAD2=0` | +0.4 / 0 KB | toml +0.35% |
| `PARTINLINE=0` | -11.3 / -0.9 KB | syn +1.94%, toml +0.66%; hashbrown -0.76%, petgraph -0.28% |
| `PARTINLINE_WIDE=0` | -3.4 / -0.4 KB | toml +0.66%; hashbrown -1.08%, petgraph -0.32% |
| `SWITCH_GCC=2` | +2.2 / 0 KB | serde +0.63%; hashbrown -0.42% |
| `RA2_SLOTPAIR=0` | +2.8 / +13.7 KB | hashbrown -1.10%, regex -0.31% |
| `RA2_SRCVREG=0` | +1.7 / +0.3 KB | hashbrown -0.62%; lz4 +0.21% |
| `RA2_USESPLIT=0`, `RA2_REMATW=0`, `EQTREE=0`, `SWITCH_BITTEST=0` | small | hashbrown -0.1..-0.4% only |
| `SCOPED_NOALIAS=0` | +5.6 / -0.3 KB | flate2 +30.6%, serde +0.33%; bigint -3.23%, petgraph -1.25% |
| `CHAINJOIN=0` | -1.4 / +1.2 KB | flate2 +15.8%, lz4 +4.66%, serde +0.37%; petgraph -4.16%, bigint -0.60%, tiny_skia -0.37% |
| `REMAT_SADDR=0` | +13.5 / +1.0 KB | hashbrown +8.01%, regex +2.88%, syn +0.76%, toml +0.58% |
| `ELABPOP=0` | +7.2 / +4.8 KB | regex +7.11%, lz4 +3.56%, hashbrown +0.90%; petgraph -1.64%, tiny_skia -1.35% |
| `WIDE128_PHI=0` | +0.4 / +0.7 KB | petgraph +5.24%; hashbrown -0.95% |
| `MEMCPYOPT_SRCFWD=0` | +40.7 / +0.1 KB | chacha +5.08%, toml +3.84%, tiny_skia +0.86%, syn +0.75%, regex +0.68%; sha256 -2.03% |
| `TMPARAM_DEDUP=0` | +6.8 / +0.6 KB | flate2 +4.64%, petgraph +0.81%, lz4 +0.63% |
| `JOIN_PROJ=0` | +0.1 / 0 KB | flate2 +3.56% |
| `INLINE_FANIN=0` | +4.4 / +68.8 KB | serde +2.78%; syn -1.05%, toml -0.47%, tiny_skia -0.27%, petgraph -0.25% |
| `MEMFAST_SMALLFN=0` | -14.7 / -0.3 KB | serde +2.00%, syn +1.33%, toml +0.56%, tiny_skia +0.41% |
| `ELABKEEP_WIDE=0` | 0 / -0.1 KB | lz4 +1.67% |
| `SIBCALL=0` | +5.0 / -0.6 KB | syn +1.63%, toml +0.99%, serde +0.75%, tiny_skia +0.37% |
| `UNREACH_PHI=0` | +5.3 / 0 KB | syn +0.86% |
| `ARGDIRECT=0` | +0.1 / +1.6 KB | regex +0.65% |
| `MCPBB=0`, `TAILARGCOPY=0`, `CSE_SYM=0`, `CMPCANCEL_SUB=0`, `DEADSLOT_WRITEONLY=0`, `CLOSELATCH=0`, `SLOTCONST=0`, `EDGEDEDUP=0` | small | under 0.3% outside hashbrown |
| `SLOTCOMB=0`, `IMMSYNTH=0`, `NARROWEXT=0`, `CONSTSINK_V=0`, `SLOT_VECALIGN=0` | 0 | no workload change |
| `RA2_POTTS_COPY=0`, `RA2_EDITPAIR=0`, `RA2_XBLOCK=0`, `LINDIS=0`, `INLINE_WARMCALLW=0`, `EDGECONST=0`, `MERGETHREAD=0` | 0 | byte-identical or no workload change |

How to read the table:

- **Every default measured so far holds on x86-64.** The large rows all
  cost instructions when turned off.
- The only "off wins" are on hashbrown_100k, which moves ±1% with code
  placement and allocator state (its loop is a few dozen instructions).
  None of those rows wins on another program without losing one (the
  `PARTINLINE` pair costs syn and toml).
- `INLINE_FANIN=0` is the other trade: syn -1.05% and toml -0.47%
  against serde +2.78%, for appbench-ext `.text` +68.8 KB. `fanin`
  refuses callees with many callers; the wave-5 `LEAN_FANIN` probe
  (AGENTS.md) is the narrow form of the same question.
- `CHAINJOIN=0`, `ELABPOP=0` and `SCOPED_NOALIAS=0` each win petgraph
  (1.3 to 4.2%) and lose flate2, lz4 or regex by more. Together with
  `LOOPROT` (§2.3) they say that petgraph's Dijkstra loop is
  pressure-bound: every transform that lengthens a live range in it
  costs spills there.
- `LOOPROT_MULTI=1` is the trade worth remembering: bigint -3.72%
  against lz4 +4.58% and flate2 +2.16%. It is §3.1's IV problem seen
  from another side.

Wave 2 (the loop and IV steps): see §2.3.

### 2.3 Wave 2: loop, IV, addressing, layout and inliner steps

These are 40 off switches with the same base, method and sign convention
as §2.2 (positive: turning the knob off costs instructions). Rows show
changes of at least 0.05%.

| off switch | .text app / ext | changes |
|---|---|---|
| `UNROLL=0` | +14.7 / +5.1 KB | fft +55.3%, flate2 +30.5%, regex +8.65%, sha256 +2.26% |
| `INLINE_ONCE=0` | +114.8 / +6.5 KB | flate2 +26.7%, sha256 +10.0%, tiny_skia +6.25%, syn +3.66%, toml +3.49%, serde +2.70% |
| `PUNROLL=0` | -11.1 / -6.1 KB | fft +18.4%, flate2 +0.43% |
| `BRIFSEL=0` | +0.2 / +0.8 KB | bigint +17.2%; lz4 -1.67% |
| `ADDRDIST=0` | -0.9 / +2.7 KB | fft +12.2%; regex -1.08% |
| `SELARGS=0` | +1.0 / +2.9 KB | fft +10.8% |
| `LATCHSPEC=0` | -0.9 / +1.3 KB | fft +9.12%, bigint +5.67%, petgraph +1.94%, flate2 +1.78%, chacha +1.15%; hashbrown -4.04%, lz4 -1.05% |
| `X64_ANYMEM=0` | +9.7 / +7.0 KB | chacha +6.72%, petgraph +2.63%, regex +0.83%, fft +0.76% |
| `IVPTR=0` | 0 / +0.2 KB | bigint +6.51% |
| `PANICSTUB=0` | +0.1 / -0.1 KB | lz4 +5.23% |
| `SPLINK=0` | -0.8 / +0.8 KB | bigint +3.56%, chacha +1.23%, serde +1.01%, syn +0.55% |
| `TAILDUP=0` | -13.2 / -3.6 KB | regex +3.41%, syn +1.36%, toml +0.96% |
| `DEM64=0` | +4.6 / -1.8 KB | flate2 +3.44%, regex +2.44%; lz4 -0.63% |
| `POSTINC=0` | 0 / +0.1 KB | bigint +3.24% |
| `RETEST=0` | +0.4 / +0.4 KB | petgraph +3.06%, hashbrown +1.32%, fft +1.06% |
| `X64_SUAMODE=0` | +7.1 / -0.2 KB | regex +2.55%, lz4 +0.55%; bigint -3.54%, serde -0.29%, tiny_skia -0.22% |
| `X64_TWOADDR=0` | +0.2 / +0.1 KB | hashbrown +2.41%, petgraph +0.79% |
| `LOOPROT2=0` | -9.1 / +0.6 KB | serde +1.63%, syn +0.71%; tiny_skia -0.41% |
| `LOOPROT=0` | +26.7 / +5.5 KB | regex +1.84%, hashbrown +1.23%, lz4 +0.93%, flate2 +0.92%, serde +0.54%; **bigint -6.44%, petgraph -3.93%** |
| `INLINE_TWOPASS=0` | +50.0 / -10.9 KB | sha256 +2.73%, toml +0.70%; syn -0.86%, lz4 -0.49%, flate2 -0.26% |
| `EPIMERGE=0`, `EDGEMERGE=0` | +32.1 / +7.5, +43.0 / +8.2 KB | under 0.5% either way: these are size passes |
| `PLACE_OPT=0` | -10.1 / 0 KB | petgraph +0.53%, syn +0.17%; hashbrown -0.93%, tiny_skia -0.16%, regex -0.15% |
| `LSR=0` | -0.7 / 0 KB | hashbrown +0.49%; regex -0.38% |
| **`MINTRIP=0`** | **-1.5 / -1.2 KB** | **tiny_skia -1.27%, lz4 -0.28%, hashbrown -0.18%; nothing worse** |
| `IVCMP=0`, `ULOAD32=0`, `SEXTLOAD=0`, `CMPCANCEL=0`, `FUSE=0`, `EDGESEL=0`, `IVDOWN=0`, `BUNROLL=0` | small | at most ±0.5% outside hashbrown, all the default's way |
| `BUMPEDGE=0`, `BUMPHOIST=0`, `IVALIGN=0`, `FASTCC=0` | 0 | byte-identical or no change: aarch64 post-index and ELF/Mach-O-aarch64 work, not run on x86-64 |
| `LOOPVEC=0`, `LOOPALIGN=0`, `ELABLOOPS=0` | 0 | not off switches: loopvec's gate is `PLIRON_VEC`; `LOOPALIGN` takes a power of two and fell back to 16; `ELABLOOPS` is off by default |

How to read it:

- **`MINTRIP=0` looked free and is not.** It was measured on aarch64
  (blind-sig's `SmallVec` fills), and on the 13 x86-64 workloads it only
  costs instructions. It was switched off on x86-64 in `b3a055f9` and
  reverted the same day: the x86-64 gate's `loopvec` stanza fails
  without it. That stanza's bounds-checked matmul inner loop is
  vectorized only through mintrip's counted pre-loop (8 packed f64 ops
  with mintrip, none without), and no appbench workload has such a loop.
  What mintrip costs tiny_skia and lz4 is open: a fix gates the pre-loop
  on whether loopidiom/loopvec then take it, not on the target.
- **`LOOPROT` is subsumed for bigint.** Its -6.44% on bigint is the
  three-IV loop of §3.1. `clif-check codegen` on `montgomery`, weighted
  by loop depth: 3,826 at the default, 3,632 with `LOOPROT=0`, 3,292 with
  `IVPTR_X64IDX` (now the default), and 3,632 with both
  (`run_index` needs the rotated loop). With `IVPTR_X64IDX` on,
  turning looprot off makes bigint worse.
- **`LOOPROT` on petgraph is a lead.** In petgraph's
  `dijkstra::with_dynamic_goal`, the edge loop inlines a hashbrown
  probe. With looprot on, it spills and reloads about three more
  values per edge at the loop head (`movq %rax, 0x60(%rsp)`; ...). The
  vcode of both forms, depth 3, is 100 against 93 instructions. This is
  regalloc pressure after rotation, not rotation itself, and looprot
  off costs four other programs, so it is not a knob to scope.
- `X64_SUAMODE=0` repeats §3.1's trade: bigint against regex. The fix
  that keeps both is `IVPTR_X64IDX` plus a `search_imp` look
  (`SUAMODE_LEA`).
- `LSR=0` (regex -0.38%) and `INLINE_TWOPASS=0` (syn -0.86%) are
  single-program wins against a loss elsewhere. They were not flipped.
- Two of the 40 rows (`LOOPVEC`, `LOOPALIGN`) need a correct spec to say
  anything. `PLIRON_VEC=0` was not rerun: loopvec off costs the
  vectorized kernels by construction.

## 3. Programs

### 3.1 bigint_modpow: three IVs where LLVM keeps one

94% of the program is `num_bigint::biguint::monty::montgomery`. Its two
inner limb loops are 13 and 14 instructions against LLVM's 11. There
were three causes.

1. **`ivptr` (with `ivdown`) builds aarch64's shape.** Two zipped slices
   indexed by one counter become two pointer parameters stepped by 8 plus
   a count-down. On aarch64 that is post-index addressing
   (`ldr x, [p], #8`), and the step notes call it "LLVM's shape" from
   blind-sig. On x86-64 every pointer is a register and an `add` per
   iteration, while LLVM keeps one index and addresses `(a, i, 8)`.
   - Fix: `ivptr::run_index` (`PLIRON_IVPTR_X64IDX`, x86-64 only). When
     two or more pointer header parameters step by one element of a
     shared index (`p = base + i*s`, `s` in 1/2/4/8, one base leaf, a
     single entry edge), they are dropped. At the header top they are
     rebuilt as `base + (i << log2 s)`, and the access folds the sum into
     its addressing mode.
   - Loop 1: 13 -> 11 instructions (`movq -8(%rdi,%r9,8)` ... `leaq
     1(%r9); cmpq; jnz`), LLVM's count.
   - bigint -7.32%; the 8 apps byte-identical; ext `.text` +80 B.
   - The appbench-ext corpus `clif-check report --check` under
     `PLIRON_VERIFY=full` is unchanged: ok 3,799, inconclusive 478,
     mismatch 1 (pre-existing, §5).
   - Tests: `pliron-clif-opt/tests/ivptr.rs`, `x64_index_mode_*` (a
     two-slice zip, differentially checked; a single pointer left alone).
     Checked: the zip test fails when the rebuilt offset is off by one
     element.
2. **`PLIRON_X64_SUAMODE` refuses a fold that costs nothing.** It does
   not fold `v = a + i` into a load when `v` has a non-address use.
   Here that use is the end test's `v + 8`, which lowers to its own
   `lea 8(a, i)` and folds `v` as well.
   - `PLIRON_X64_SUAMODE_LEA=1` (opt-in) does not count a use as `iadd
     v, K`.
   - Loop 2: 14 -> 13.
   - bigint -3.53%, hashbrown -0.77%, serde_json -0.28%, but
     **regex_search +0.54%**. Under callgrind all of regex's +19M is in
     PikeVM `search_imp` (inlined `ptr`/`pikevm` lines, not
     investigated). Left opt-in.
   - With `IVPTR_X64IDX`: bigint -10.65% in total.
3. One regalloc `mov`, and a pointer end compare (`lea 8(a, i); cmp
   end`) where LLVM compares the index. Not addressed.

### 3.2 fft_f64

Callgrind exact counts, ours 289.5M. LLVM's total is 355.0M under
callgrind, but 131.1M of that is `__memset_avx2_unaligned_erms`
executing `rep stosb`. Valgrind counts each iteration; the PMU retires
the string instruction in a few counts. The per-function gap:

| function | ours | LLVM |
|---|---|---|
| `Butterfly512Avx64::column_butterflies_and_transpose` | 95.8M | 85.1M |
| `Butterfly512Avx64::row_butterflies` | 63.4M | 55.2M |
| `MixedRadix8xnAvx::perform_column_butterflies` | 60.6M | 52.8M |
| `bench_fft` (the scaling loop) | 28.8M | 15.5M (`main`) |
| `<Complex<f64> as SpecFromElem>::from_elem` | 20.7M | memset |
| `MixedRadix8xnAvx::transpose` | 16.0M | 11.9M |

- **Scaling loop** (`v.re *= s; v.im *= s`, vectorized to one `f64x2`
  per iteration). The stock x64 rule `(fmul $F64X2 (sinkable_load x) y)
  => mulpd y, x` makes the load the memory operand. Without AVX a 128-bit
  memory operand folds only if the load is `aligned`, so it was emitted
  as `movdqu` anyway, and the destination was tied to the loop-invariant
  splat: `movdqu (p), a; movdqa c, t; mulpd a, t`.
  - Fix (`PLIRON_X64_TWOADDR_F`, vendored x64 lowering): for an
    unaligned load without AVX, keep the load tied when `y` lives on.
    That gives `movupd (p), a; mulpd c, a`, 7 -> 6 instructions per
    iteration.
  - Also in the knob: a scalar or vector `fadd`/`fmul` ties to the
    operand that dies at it.
  - fft -1.42%, hashbrown -0.63%, nothing worse, checksums equal.
  - LLVM's loop is still shorter: it unrolls by 4 (3.75 instructions an
    element).
- **`from_elem`**: rustfft's `Fft::process` does `vec![Complex::zero();
  scratch_len]` 2,000 times (4,096 elements).
  - LLVM inlines `from_elem` and the zero element turns the fill into a
    `memset`.
  - We reject the inline: `from_elem` is 558 IR ops, `cost=328 t=170`
    (remark from `Fft::process`, 44 ops). The fill loop that runs
    instead is already eight 16-byte stores per trip.
  - Most of the 20.7M is how the PMU counts `rep stosb` (a few retired
    instructions for 64 KB), not code. A real-time gap remains (64 KB by
    `movupd` against `rep stosb`), which instruction counts overstate.
  - Not chased. Options, if wanted: an inline bonus for a constant
    argument that a callee's fill loop stores (LLVM's simplification of
    the call site), or IPO specialization of `from_elem` on its constant
    element.
- **`transpose`**, 31 instructions a loop against 23.
  - We recompute `i << 5` and `i << 8` every iteration. That needs IV
    strength reduction for scales above 8; `ivsr` is aarch64-only
    (`PLIRON_IVSR`).
  - LLVM folds the second source loads into `vperm2f128`/`vinsertf128`
    memory operands, duplicating a load that has two uses. We keep the
    load in a register because it has two uses.
- **The three butterfly kernels** (+24.4M together) are AVX intrinsic
  code. They were not dissected here. Read the listings next to each
  other first (same `transpose` genus suspected: two-use loads not folded
  into `vperm2f128`, scaled index recomputation).

### 3.3 petgraph_alloc

Callgrind, ours 71.5M against 59.6M:

| function | ours | LLVM |
|---|---|---|
| `dijkstra::with_dynamic_goal` | 27.2M | 23.0M |
| `bench_petgraph` (inlined graph build) | 21.6M | 16.0M + 1.2M (`main`, `from_iter`) |
| `toposort` closure | 15.5M | 12.9M |
| `RawTable::reserve_rehash` | 3.39M | 2.63M |

- **Binary-heap sift-down** (`BinaryHeap::sift_down_to_bottom` in
  dijkstra): 13 instructions an iteration against 11.
  - `child += (data[child] <= data[child + 1]) as usize` is a `select`
    for us. We build both children with three `lea`s and a `cmovb`, and
    reload the spilled end bound from the stack.
  - LLVM does `cmp; sbb $-1, child`: the carry flag added to the index.
  - This is a platform genus. On aarch64 the `select` is one `csinc`
    (and `PLIRON_SELEQ_EXT` turns `zext(b) + K` into `select b, K+1, K`
    for that reason). On x86-64 the add of a compare's carry is the
    cheap form.
  - Fix: `PLIRON_X64_SELCARRY` (vendored x64 lowering). `select (icmp
    uCC a, b), x, y` with `y = x + 1` (or `b + k` and `b + k + 1`) goes
    through the existing `x + uextend(icmp)` `adc`/`sbb` rules. The loop
    is 12 instructions (`cmpl; sbbq $-1, %rdx`).
  - petgraph -0.74%, hashbrown -0.57%, regex -0.16%, nothing worse,
    checksums equal.
  - Test `pliron-clif-opt/tests/x64_selcarry.rs` JIT-runs every unsigned
    code, both arm orders and both successor forms on a value grid. It
    fails with the knob off.
- **The hashbrown probe count is a seed lottery under valgrind.**
  - The callgrind run showed our probe loop at 3x LLVM's iterations
    (358,802 groups for 119,857 lookups, against 122,977). That was
    about 4M of dijkstra's "gap" in the table above.
  - It is not code. foldhash derives its global and per-hasher seeds from
    addresses, and valgrind's fixed layout freezes one seed per binary.
    For sequential `u32` keys, some seeds spread badly. In a probe
    program that hashes the keys 0..400 with foldhash's `RandomState`,
    the LLVM build under valgrind put them into 110 and 193 distinct
    buckets of 512 on two runs (a random hash gives about 278), while
    ours gave 269 and 292. Natively both builds land at 266 – 301.
  - Natively (perf uprobes at the probe-loop head, three runs) ours runs
    122k – 127k groups, LLVM's count.
  - So **callgrind's per-function split of hash-heavy code needs a native
    check**. The dijkstra gap natively is the sift-down and the code
    around the lookups, not the probes.
- `bench_petgraph`'s graph build and toposort were not dissected.

### 3.4 lz4 and chacha

- lz4 (1.067) is worse on aarch64 (1.127) than on x86-64.
- chacha is ahead of LLVM.

Neither was looked at.

## 4. What landed

1. `f90497ed`: `PLIRON_IVPTR_X64IDX=1`,
   `PLIRON_X64_TWOADDR_F=1`, `PLIRON_X64_SUAMODE_LEA=1`, all opt-in, with
   tests, AGENTS.md knob notes and a `vendor/cranelift-codegen/
   PLIRON_PATCH.md` entry. Gate passed (161 jobs).
2. The flip: `PLIRON_IVPTR_X64IDX` goes into `DEFAULT_ON`. The step
   checks `is_x64`, so the default does not change other targets.
   `PLIRON_X64_TWOADDR_F` becomes default on (`=0` off) in the vendored
   x64 lowering.
   - Both together: bigint -7.32%, fft -1.42%, hashbrown -0.26%, no
     workload worse, checksums equal.
   - The gate was not re-run for the flip, which changes x86-64 code
     only. The macOS gate cannot exercise it.
   - Pushed together as `f9a5c806`.
3. `23b1fdcd` `PLIRON_X64_SELCARRY=1` (opt-in, with its test), and
   `3bcbd31b` default on: petgraph -0.74%, hashbrown -0.57%, regex
   -0.16%, nothing worse. The x64 parity tests (`carbon_x64_parity`, 48)
   pass with it on.
4. `b3a055f9` switched mintrip off on x86-64 without a gate run, and
   the retroactive x86-64 `gate.py --full` failed on it (`loopvec`,
   `poison:loopvec`; §2.3). It is reverted. §6 has the retroactive gate.

## 5. Open items found on the way

- **`slp` mismatch in rustfft's `Butterfly32<f64>`: a checker artifact,
  not a miscompile.** The appbench-ext corpus replay reports one mismatch
  at the `slp` step
  (`_RINvMsl_NtNtCs7mgscQFp8io_7rustfft9algorithm11butterfliesINtB6_11Butterfly32dE2_4465bf3e.36.clif`;
  it also shows up under aarch64 replay on macOS). Triage:
  - `PLIRON_DIFFCHECK_WATCH=2000020117 PLIRON_TRACE=pliron::diffcheck=info
    clif-check pipeline <file>`: trial 10 differs in one byte, the top
    byte of an `f64` at `0x2000020110`: `0x7f` before, `0xff` after.
  - Before the step, `v2685 = fadd (load v5+152), v2304` is stored there
    as `0x7ff8000000000000` (+NaN). After it, the store is lane 1 of
    `v4868 = fadd (load.f64x2 v5+144), (insertlane (splat v2303), v2304, 1)`:
    the same operands, stored as `0xfff8000000000000` (-NaN). Lane 0 is
    `+inf`, so the input is an `inf - inf` NaN.
  - The two runs differ only in the sign of a NaN that arithmetic made.
    Cranelift (like wasm and Rust) leaves that sign unspecified. The
    interpreter's scalar and vector `fadd` produce different default
    NaNs, and `slp` legitimately turns one into the other. No `fneg` or
    `fcopysign` is involved.
  - Fix direction, for the checker, not `slp`: compare an `f64`/`f32`
    NaN that an arithmetic op produced as "any NaN" (or canonicalize the
    NaNs the interpreter's float ops produce).
- **num-bigint `.text`**: `PLIRON_COUNT_SWAP` vectorizes `slice::reverse`
  as LLVM does (re-rating note §5). Honest parity, not a gap; documented,
  not chased.
- The x64 genera above, in order of expected value:
  1. Two-use load folding into `vperm2f128`/`vinsertf128` under AVX.
  2. IV strength reduction for scales above 8 on x86-64 (`ivsr` is
     aarch64-only).
  3. The scaling loop's ×4 unroll.
  4. `from_elem` constant-element inlining.

## 6. Retroactive gate for the x86-64 flips

The four x86-64 default changes (`IVPTR_X64IDX`, `X64_TWOADDR_F`,
`X64_SELCARRY`, mintrip off) were pushed without a gate run. That is
against the rule that a default flip needs a green gate before it is
pushed, scoped or not. Both checks ran afterwards.

- **x86-64, big-vps, `harness/gate.py --full` at `41ca081e`:** 162 jobs
  in 924 s. 160 passed. `loopvec` and `poison:loopvec` failed with
  `loopvec: no packed f64 emitted`.
  - The cause was mintrip-off. Built with `PLIRON_MINTRIP_X64=1`, the
    stanza object has 8 `mulpd`/`addpd`, against 0 at the default.
  - `PLIRON_X64_TWOADDR_F=0`, `PLIRON_IVPTR_X64IDX=0` and
    `PLIRON_X64_SELCARRY=0` each leave it at 0. The other three flips
    are not involved.
  - The mintrip flip is reverted. With the revert, `--only
    loopvec,poison:loopvec,unit` passes (5 jobs, `unit` includes
    `x64_selcarry` and `ivptr` on x86-64).
- **macOS (aarch64): the flips change no aarch64 output.**
  - Shared code changed: the `pliron-clif-opt` steps check
    `Target::is_x64`, and vendored `machinst/lower.rs` gained
    use-count queries that only the x64 ISLE calls.
  - Evidence: `bench/appbench-ext` built `--release` for
    aarch64-apple-darwin, once with the debug backend at `f90497ed^`
    (before the first flip commit) and once at `41ca081e`.
  - Both builds went through one dylib path, because cargo hashes
    `RUSTFLAGS` into crate metadata and so into symbol names.
  - `PLIRON_STEPCACHE=0 PLIRON_MEMCACHE=0`.
  - All 19 rlibs (rustfft, num-bigint, petgraph, lz4_flex, hashbrown,
    ...) and the `appbench-ext` binary are byte-identical. The macOS
    gate was therefore not re-run.

## 7. fft_f64, second pass; petgraph's rotation cost

Linux x86-64 (i7-7700, big-vps), appbench-ext, `perf stat -e
instructions:u` (exact; the host was shared, so no cycle numbers). At
`84b72131` fft_f64 is 285,371,453 against LLVM's 223,915,858 (1.274x),
checksums 363713 on both.

Each sub-item was measured on its own over all 13 workloads (8-app +
appbench-ext, `x64-sweep.py`: one build per knob set, `.text` hash per
suite, min of two runs per workload). A no-knob build of each test dylib
was byte-identical to main's in both suites.

| knobs | fft_f64 | other moves |
|---|---|---|
| `PLIRON_UNROLL_GUARD=1` | -1.62% | hashbrown_100k +0.33% (placement) |
| `PLIRON_PUNROLL_COUNTED_VEC=1` (float lanes) | -3.23% | none; the 8 apps byte-identical |
| both | -4.85% (1.274x -> 1.212x) | hashbrown_100k +0.58%, petgraph_alloc +0.19% (placement) |
| `PLIRON_PUNROLL_COUNTED_VEC=2` (any vector) | -3.23% | petgraph_alloc +2.68% |
| `PLIRON_PUNROLL_VEC=1` (existing) | 0 | - |
| `PLIRON_PUNROLL_VEC=1 PLIRON_PUNROLL_COUNTED=1` | -3.23% | petgraph +2.66%, lz4 +0.55%, serde_json +0.28%, toml +0.13%, bigint -1.81% |
| `PLIRON_PUNROLL_COUNTED=1` (existing) | 0 | lz4 +0.55%, serde_json +0.28%, toml +0.13%, bigint -1.81%, hashbrown -0.23% |
| `PLIRON_UNROLL2_INSTS=400` | -0.57% | hashbrown -0.17% |

"Placement" means no function that workload runs changed. Under
`UNROLL_GUARD` only two app functions differ (aho-corasick's
`sort8_stable` instance, miniz's `flush_block`), and only rustfft
functions in the ext binary. A bigger function moves the ones after it,
and the executed loop-alignment NOPs change.

### 7.1 The butterfly kernels: `for chunk in 0..4` stayed a loop

`Butterfly512Avx64::column_butterflies_and_transpose` (the hottest
function) runs a `for chunk in 0..4` inside each column set. The loop
applies twiddles `twiddle_chunk[4 * chunk - 1]` and transposes
`mid_uninit[4 * chunk + k]`, a `[__m256d; 16]` on the stack. LLVM unrolls
it fully, so the array lives in registers. 19 `vfmaddsub` in its listing,
against our 8 in a loop.

- `unroll` refused it: `undecided block61 brif v1128`. That is the bounds
  check of `twiddle_chunk[..]` against the chunk's length.
- The length is a block parameter of the `chunks_exact(15).enumerate()`
  loop. The iterator's `next` was if-converted into `select`s on `15 >
  remaining`, and the body is reached only when the returned pointer is
  non-null. So the length is 15 on every path into the body, but no
  pass connects the `select` join to the null test.
- **Fix, `PLIRON_UNROLL_GUARD`.** The trip walk keeps a branch it cannot
  decide when its other side leaves the loop into a block that only
  traps (no parameters, no branch, ends in `trap`: `call
  panic_bounds_check; trap`).
  - Each copy keeps the test and branches to a clone of that block, with
    the trip's values.
  - Emission then continues in a new block, so `trip` now returns the
    block it ended in.
  - At most 64 guards per unroll.
- The other `perform_column_butterflies` instances unroll the same way.
- Test `pliron-clif-opt/tests/unroll_guard.rs`: a `0..4` loop whose
  bounds check is against an unknown length. With the knob it unrolls
  to four guarded copies with four trapping blocks and agrees with the
  interpreter on 3,000 inputs. It fails without the knob.
- The root fix (thread the iterator's `select` join so the length is the
  constant 15 in the body, and the checks fold as in LLVM) is open.

### 7.2 The scaling loop: a vector loop of unknown length stays rolled

`for v in &mut buf { v.re *= s; v.im *= s }` after `slp` is one `f64x2`
load, `mulpd` and store per trip: 6 instructions an element. LLVM
interleaves 4 wide: 3.75.

- `punroll` refused it twice: `vector-typed loop`, then `counted loop of
  unknown length`.
- `PLIRON_PUNROLL_COUNTED_VEC=1` lifts both for loops with float-vector
  values. A float vector trip is a lane group's arithmetic, so the group
  guard pays back after fewer trips than a scalar loop's.
- The result is an 8-copy group: 3.4 instructions an element.
- `=2` also takes integer vector loops. That is a loss: fixedbitset's
  `union_with`/`intersect_with`, which `loopvec` vectorized, run a few
  trips on petgraph's small sets (petgraph_alloc +2.68%).
- Test `pliron-clif-opt/tests/punroll_counted_vec.rs` (fails without the
  knob).

Both are default on x86-64 only (`PLIRON_UNROLL_GUARD_X64`,
`PLIRON_PUNROLL_COUNTED_VEC_X64=1`; `=0` off), where they were measured.
The pipeline sets a per-thread x86-64 flag before `unroll`/`punroll`, so
aarch64 and wasm output cannot change.

### 7.3 Tried and parked: two-use load folding into `vperm2f128`

`MixedRadix8xnAvx::transpose`: LLVM folds each second-source load into
`vinsertf128 $1, mem` and `vperm2f128 $0x31, mem` (4 instructions a trip
fewer).

- A lowering rule that reads a 256-bit `notrap` load again as the memory
  operand, when nothing between writes memory, could not fire here.
- In our CLIF the `0x31` permutes come after the stores of the `0x20`
  results into `output`, and lowering does not know `output` (`&mut`)
  and `input` do not alias. LLVM has `noalias` there.
- About 2M instructions (0.7% of fft). It needs alias facts at lowering,
  or a step that orders both permutes of a pair ahead of the stores.
  The patch is not committed.

The other `transpose` item, `i << 5` and `i << 8` recomputed per trip
(an IV for scales above 8), is worth about 1.5M (0.5%). Not done.

Left in the kernels: after 7.1 the arithmetic mix still differs from
LLVM's (more `vsubpd`/`vshufpd`, fewer `vfmaddsub`/`vmovddup`), which
points at how `mul_complex`'s intrinsics lower. Not compared sequence
by sequence yet.

### 7.4 petgraph: rotation against register pressure

The question was whether `looprot`'s pressure cost in Dijkstra's edge
loop exceeds its arithmetic win, and whether that is systematic.

- **Per function.** `clif-check codegen` measures depth-weighted
  instructions (8^loop-depth), x86-64 flags, on the appbench-ext corpus
  (4,278 functions).
  - `with_dynamic_goal`: 79,036 with rotation, 74,837 with
    `PLIRON_LOOPROT=0`.
  - One of its five rotations makes the whole difference. It is
    hashbrown's group-match loop (`while bitmask != 0 { ctz; compare key;
    bitmask &= bitmask - 1 }`), inlined into the edge loop's map
    lookup. Skipping only that rotation (a temporary per-rotation mask,
    not committed) gives 74,789.
  - That rotation saves nothing in the loop itself (15 and 14
    instructions at depths 4 and 5 both ways).
  - It adds 7 stack accesses at depth 3 and 7 at depth 2. The bitmask is
    spilled inside the match loop (`andq 0x68(%rsp)`), and the edge loop
    gains five spill/reload moves. The nest is at x86-64's 15 GPRs.
- **Across the corpus rotation is a clear win.** Depth-weighted total
  -151,650 of 4.57M (-3.3%).
  - 287 functions better: lz4 `decompress` -22.8k, hashbrown
    `rehash_in_place` -18.5k, stable quicksort -15.2k.
  - 792 worse, mostly small. Dijkstra (+4.2k) and driftsort (+5.3k) are
    the largest.
- **A depth gate does not separate them** (probe
  `PLIRON_LOOPROT_MAXLVL=d`, not committed: no rotation at loop level
  `>= d`).
  - `d=2` fixes Dijkstra (-4,470) but the corpus is +165,724 (hashbrown
    `rehash_in_place` +23k, `miller_rabin` +33k).
  - `d=3`/`d=4` make Dijkstra worse.
- So the cost is not systematic in nesting depth. It is a regalloc
  interaction specific to an already-saturated nest. A gate would need a
  pressure model: max-live GPRs across the enclosing loop before and
  after the rotation, against `Target::int_regs_alloc`. Or an
  `ivsr::pick`-style compile of both forms, limited to functions where a
  rotated loop sits inside a loop that already spills.
- Not done. Removing or depth-gating the transform would lose more than
  petgraph's +4.2k.

### 7.5 Gate for the two x86-64 defaults

Run before the push, on the tree with both defaults on (`84b72131` +
the opt-in commit + the flip).

- **x86-64, big-vps, `harness/gate.py --full`:** 162 jobs in 812 s. 160
  passed, including `unit` (both new tests run on x86-64), `unroll`,
  `punroll`, `loopvec`, `poison:*` and `optin:*`.
  - `wasm_smoke` failed in the run: the smoke passed, but peepdiff found
    no `target/wasm-smoke/moddump`. The script deletes and recreates that
    directory, and the host was loaded (load 35, the job took 185 s
    instead of 3).
  - Rerun alone on the same tree, `--only wasm_smoke` passed in 3.1 s.
    The knobs cannot reach wasm: the pipeline sets the x86-64 flag from
    `Target::is_x64`.
- **No corpus replays ran in that gate** (this host has no recorded
  corpora). Instead, `clif-check report --check` (interpreter diff,
  `PLIRON_VERIFY=full`) ran on the appbench-ext corpus (4,278 functions)
  as x86-64, with and without the AVX flags.
  - Defaults on: 3,830 ok, 447 inconclusive, 1 mismatch.
  - Both knobs `=0`: 3,799 ok, 478 inconclusive, the same 1 mismatch
    (`Butterfly32<f64>` SSE `perform_fft`, a pre-existing report; fft's
    checksum matches LLVM's).
  - No function goes from ok to mismatch; 31 go from inconclusive to ok.
- **With no knobs set**, the flipped release build gives fft_f64
  271,534,609 (-4.85%), petgraph -0.06%, and lz4/bigint/chacha within
  0.01%, checksums equal.
- aarch64 and wasm: unchanged by construction (the flag is false off
  x86-64). The macOS `quick.py` (16 steps, unit tests included) passed
  on the opt-in commit.

## 8. bigint_modpow, second pass: the residual after `IVPTR_X64IDX`

Main at `5fea4836`, Linux x86-64 (i7-7700), exact `instructions:u`:
ours 530.18M, LLVM 461.21M, **1.150x** (checksums equal). Callgrind:

| function | ours | LLVM | delta |
|---|---|---|---|
| `num_bigint::biguint::monty::montgomery` | 509.29M | 444.73M | +64.56M |
| `division::div_rem_core` | 10.16M | 7.09M | +3.07M |
| `mac_digit` (LLVM: `mac3`) | 3.16M | 2.40M | +0.76M |

Inside `montgomery`, by execution count (`--dump-instr`, joined with
`objdump`):

| block | trips | ours | LLVM | delta |
|---|---|---|---|---|
| the two `add_mul_vvw` limb loops | 19,046,400 each | 25 | 22 | +57.14M |
| the outer loop | 595,200 | 45 | 39 | +3.57M |
| a saturated-end block on the outer path | 576,600 | 5 | (1) | +2.32M |
| setup and the rest | | | | +1.5M |

### 8.1 The genera the dispatch named

- **(a) The mul/adc chain is LLVM's.** Both limb loops are `mov; mul;
  add; adc $0; add; adc $0; mov` with no flag round trip, on both sides.
  The first loop (`block104`) is 11 instructions, as LLVM's. The whole
  gap is the second loop (`block419`), 14 instructions against 11, around
  the chain.
- **(b) Limb memory is not the shape here.** `z.data` is a heap `Vec`, and
  LLVM loads and stores every limb every trip too. Nothing would scalarize.
- **(c) `mul_pow2` and limb shifts are not hot in this workload.** They
  appear nowhere in either profile above 0.2%.
- **wasm overlap: none.** num-bigint uses `u64` digits only when
  `target_pointer_width = "64"`. On wasm32 the multiply-add is `u32 *
  u32 -> u64`, with no `i128`, so 8.3's cause does not exist there.
  `Big32x40` (core's `u32`-limb bignum behind strwork) has no `i128` on
  any target. 8.2's `indvars` rule is native-only (`amode_scale`).

### 8.2 Loop B: three extra instructions, three causes

```
ours (14)                              LLVM (11)
lea  (%r14,%r11),%rax                  mov  %rsi,%rax
mov  (%rax),%rax                       mulq (x,i,8)
mul  %r8                               add  (z,i,8),%rax
mov  %rdx,%r10                         adc  $0,%rdx
add  (%rcx,%r11),%rax                  add  %r8,%rax
adc  $0,%r10                           mov  %rax,(z,i,8)
add  %r9,%rax                          lea  1(%rbx),%rbx
adc  $0,%r10                           mov  %rdx,%r8
mov  %rax,(%rcx,%r11)                  adc  $0,%r8
lea  8(%r14,%r11),%rax                 cmp
add  $8,%r11                           jne
cmp  %rsi,%rax
mov  %r10,%r9
jb
```

1. **`indvars2` makes it a pointer loop, and the pointer does not stay.**
   - The second `indvars` round (inside `s_licm`, `PLIRON_INDUCT2`)
     turns both limb addresses `base + i*8` into stepped pointers. One
     reaches the conversion because `mem_addr_only` rejects it: the address
     is also passed to a block parameter, the slice iterator's position
     handed to the exit block, which no longer reads it (`sameargs` drops it
     later). The other base is evicted from the loop (the `evicts_base`
     exception).
   - The end test `i < n` becomes `p < select(ovf, -1, base + n*8)`.
   - `ivrefold` then rebases the pointer onto `base + off`. `base` is back
     in the loop, and the access no longer folds: `lea; mov (%rax)`, and
     `lea 8(..); cmp` at the end.
   - `PLIRON_INDUCT2=0`: bigint 530.18M -> 511.13M (-3.59%, exactly one
     instruction a trip). `X64_SUAMODE_LEA=1` (3.1 item 2) removes the same
     instruction from the other side (-19.05M).
2. **The step is computed at the top of the body.**
   - The function has a live `i128` (`(a as u128) * (b as u128) + c as
     u128 + carry as u128`, num-bigint's `mac_with_carry`). `egraph_safe`
     refuses it (`egsafe: insts 2030 wide 16 first v1090: i128 =
     uextend`), so `montgomery` gets **no egraph at all**, neither the
     pipeline's nor the compile path's.
   - Nothing then places `Range::next`'s `i + 1` at its use. On x86-64,
     `i` is still read by the scaled accesses after it, so the step is a
     `lea 1(%r), %r2` into another register and a `mov` on the back edge.
   - `wide128` would split the multiplies, but it leaves `montgomery` alone
     on purpose: aarch64 blind-sig +2.9..12.7%, in the module's notes.
     `WIDE128_FNMAX=100000` changes nothing either: there are `i128` adds,
     so `MULUNLOCK` does not apply.
3. **One regalloc copy of the high word.** The first loop keeps it in
   `%rdx` (`adc $0, %rdx`, one `mov` at the end). The second moves it to
   `%r8` right after `mul` and to the carry register at the end. Not
   attributed further.

### 8.3 `PLIRON_STEPSINK=1` (opt-in)

- Vendored compile path, after `lastuse_schedule`
  (`Context::step_sink`, `vendor/cranelift-codegen/PLIRON_PATCH.md`).
- `s = p +- k`, passed on an edge, moves down to its first use when every
  read of `p` comes before that use. A read through `p * {1,2,4,8}`,
  `p << {0..3}` or `base + p` counts at the last access that folds it
  into an addressing mode.
- Test `carbon_x64_parity::step_sink_moves_a_loop_step_below_its_folded_reads`:
  a reduced `add_mul_vvw` loop, 12 -> 11 instructions. It fails when the
  pass does nothing.

### 8.4 Measured (13 x86-64 workloads, exact instructions)

| spec | bigint | elsewhere | `.text` app / ext |
|---|---|---|---|
| `STEPSINK=1` | 0 | hashbrown -1.50%, petgraph +0.11% | +0 / +0 (code differs) |
| `INDUCT2=0` | -3.59% | hashbrown -3.35%, petgraph -1.88%, tiny_skia -0.80%, syn -0.08%, **lz4 +3.73%** | -7.8 / -1.9 KB |
| both | **-7.64%** (1.150x -> 1.062x) | as `INDUCT2=0`, **lz4 +3.73%** | -7.8 / -1.9 KB |

- `STEPSINK` alone does nothing for bigint: with `indvars2` on, the step
  is a pointer step.
- With the index kept, loop B is 12 instructions; LLVM's is 11. The
  12th is 8.2 item 3.

**What was tried for a narrow `INDUCT2` rule, and why it is not in.**
`PLIRON_INDVARS_KEEPSCALE` (scratch, not committed) dropped the
`evicts_base` exception and let `mem_addr_only` follow an address into
block parameters that nothing reads. The second `indvars2` conversion
went away, but the first `indvars` round (before licm) had already made
z's address a pointer. Its base was still computed inside the loop
then, so the keep rule did not apply. Result: bigint 546.8M alone and
511.1M with `STEPSINK`, against 489.7M for `INDUCT2=0` with `STEPSINK`.

### 8.5 What is left

- **Narrowing `INDUCT2` (`-3.6%` / `-7.6%` with `STEPSINK`).** Not
  flipped: lz4 +3.73% (no trading gains). Two things to look at:
  - which lz4 loop needs the second round;
  - whether the rule should be "no pointer conversion that `ivrefold`
    will rebase", decided where both are known.
  hashbrown -3.35% and tiny_skia -0.80% come with it.
- **No egraph for `i128` functions on x86-64.** `montgomery` and 171
  other functions in the appbench build (`PLIRON_EGSAFE_DEBUG=1`) skip
  every egraph step. Lowering the `mac_with_carry` add chain to i64
  halves with carries (what `wide128` refuses here) would let them in.
  It is a structural item: the aarch64 split losses have to be
  understood first.
- 8.2 item 3 (one copy a trip, 19.05M), the outer loop's saturated-end
  test, and `div_rem_core` (+3.07M) are not attributed further.

## 9. The egraph and `i128`; a narrow `indvars2` rule

### 9.1 Why `i128` skips the egraph

- `Context::egraph_safe` (vendored `context.rs`) refuses a function with
  any value wider than 64 bits. It came in on 2026-10-14, after a panic
  in rustc_ty_utils' `layout_of_enum` in the stage2 build; the rule that
  panicked was never named.
- It is conservatism, not a design limit:
  - The ISLE prelude's `ty_mask`, `ty_lane_mask`, `ty_smin` and
    `ty_smax` expect at most 64 bits. Every upstream rule that uses them
    is guarded (`fits_in_64`, `ty_int`).
  - `iconst` cannot be `i128`. The `iconst_u ty` / `iconst_s ty`
    extractors never bind `ty = i128`; the prelude builds wide constants
    by extension.
  - The pliron helpers (`pliron_ishl_clears`, `pliron_band_clears`,
    `pliron_field_clear`, `lowbits`) check the width or are correct
    modulo 2^128.
- Probe `PLIRON_EGSAFE_I128=1` (opt-in): a scalar `i128` no longer counts
  as wide. aarch64 std and clcg (41,140 functions), `clif-check report
  --check` under `PLIRON_VERIFY=full`: no panic, no mismatch, the same
  inconclusive rows as without it; 209 functions change.

### 9.2 What the egraph did to `montgomery` once it could see it

Sweep `egi` (`EGSAFE_I128=1` alone): bigint **+34.4%**.

1. **`ireduce` push-down.** `extends.isle` rewrites `ireduce (iadd x y)`
   as `iadd (ireduce x) (ireduce y)`, and the same for `imul`, `isub`,
   `ineg`, `bnot`, `band`, `bor`, `bxor`. With an `i128` source, the
   narrow copy was extracted while the wide value stayed live for its
   `isplit` high half: an `imul` for the low limb next to the `mulq`, and
   a `lea`. The rules now take sources of at most 64 bits. This is
   byte-identical without the knob. bigint +34% -> +4.53%.
2. **The egraph undoes `postinc_ne`.** `postinc_ne` puts a count loop's
   test on the stepped register, `i + 1 != n + 1`, with `n + 1` hoisted.
   Upstream `icmp.isle` (`a + k != b + k` -> `a != b`, subsumed) and
   `cprop.isle` (`x + K1 != y + K2` -> `x != y + (K2 - K1)`) cancel it
   again. The result is `lea 1(%i), %t; cmp %n, %i; mov %t, %i` on the
   back edge (aarch64: `add; cmp; mov`).
   - This is not specific to `i128`. It happens in every function the
     egraph sees, wherever `postinc_ne` fired with a runtime bound.
     `montgomery` met it only because no egraph ran there before.
   - `PLIRON_LFTR_KEEP=1` (opt-in, `pliron_cmp_cancel_ok`) keeps the
     compare when one side has another use (the back-edge argument) and
     the other is used once and available in a strictly dominating block.
     Alone: hashbrown -0.65%, the rest unchanged. aarch64 corpus: std
     -31, clcg -767 weighted.
3. **The entry guard.** The early egraph writes `0 <u n` as `n != 0`, so
   `postinc_ne` could not prove `p <= n` on entry ("entry not provably <=
   bound"). `PLIRON_POSTINC_NEZ=1` (opt-in) reads `n != 0` (and `0 != n`,
   `== 0` on the other side) as that guard. With all three, `montgomery`'s
   first limb loop is back to 11 instructions.

The cost outside x86-64: aarch64 std weighted +0.29% under `EGSAFE_I128`
(clcg -6.3%, nearly all in the generated `constructor_simplify`).
- core's `Big64x20::mul_digits` goes from 3,182 to 25,749 weighted, but
  its static count drops (200 -> 185). The egraph-on CFG gives the outer
  digit loop two headers: the `a == 0` `continue` re-enters at one, the
  other latches at the second. The static weight model then counts the
  inner limb loop at depth 3.
- In execution it is the same loop plus one extra end test per digit:
  the iterator's and the index's end tests are no longer merged.
- dragon's `mul_pow10` goes 730 -> 1,615 weighted.

No held-out aarch64 exact counts were taken: `EGSAFE_I128` stays a probe.

### 9.3 `indvars2`: what separates `montgomery` from lz4

- **montgomery** (`b[i] += a[i] * k + carry`, two arrays, one index).
  The second `indvars` round (after `slp`'s licm) keeps `b + i*8` (its
  base stays live in the loop) and makes `a + i*8` a pointer, because
  that evicts `a`. `ivelim` then moves the exit test onto the pointer
  (`p + 8 <u end`, with a saturating `end`). `ivrefold` rebases the
  pointer on `b`'s byte offset, which brings `a` back into the loop.
  What is left: two `lea`s a trip and a pointer end test.
- **lz4** (`compress_internal`): one base. Without `indvars2`, `input +
  cur` is computed, held across the loop and spilled. With it, the
  accesses fold `(base, idx)`.
- **Rule, `PLIRON_INDUCT2_SHARED=1`** (opt-in; scaled-addressing
  targets). A memory-only `base + i*K` (also allowed: passed out of the
  loop, or through a header param that carries it out) is not made a
  pointer when another `base2 + i*K2` of the same `i` keeps its
  `(base2, i, K2)` form. The loop keeps the index register either way,
  so the pointer is only a second induction variable. Test
  `tests/indvars_shared.rs` (fails with the knob off).
- A first version also counted a bare `i*K` key. That covers
  single-array loops too, which is not the shape: aarch64 clcg had 143
  functions changed (67 worse) against 20 (3 worse) for the final rule.

### 9.4 Measured (13 x86-64 workloads, exact instructions, checksums equal)

| spec | bigint | elsewhere | `.text` app / ext |
|---|---|---|---|
| `INDUCT2_SHARED=1` | **-3.82%** (530.15M -> 509.90M) | hashbrown -1.32%, none worse | -96 / -16 B |
| + `STEPSINK=1` | **-7.31%** (491.41M, about 1.066x LLVM) | hashbrown -0.84%, petgraph +0.11% | -96 / -32 B |
| `LFTR_KEEP=1` + `INDUCT2_SHARED=1` | -3.82% | hashbrown -0.97% | -176 / -32 B |
| `LFTR_KEEP=1` alone | 0 | hashbrown -0.65% | -80 / -16 B |
| `EGSAFE_I128=1 LFTR_KEEP=1` | +4.53% | hashbrown -1.17%, lz4 -0.40%, regex -0.15%, petgraph +0.33% | -8.5 / -6.0 KB |
| + `POSTINC_NEZ=1 INDUCT2_SHARED=1` | -6.59% | hashbrown -2.24%, lz4 -0.40%, regex -0.15%, petgraph +0.35% | -8.6 / -6.1 KB |

- x86-64 appbench-ext corpus, static weighted: `INDUCT2_SHARED` -0.04%
  (4 functions: hashbrown `rehash_in_place` x2 -2.7%, montgomery +20, one
  rustfft -2).
- aarch64 corpora: std unchanged, clcg -0.05% weighted (20 functions, 3
  worse, the worst +953 on 520k).
- With every knob off, the default is byte-identical (the base `.text`
  hashes match before and after).

### 9.5 What is left

- **`INDUCT2_SHARED` is the flip candidate.** On x86-64 it costs nothing
  measured. It needs an `_X64` scope (`indvars::run` takes `amode_scale`,
  not the target), an x86-64 `gate --full`, and the corpus.
- **`EGSAFE_I128` as a default.** Every `i128` function gets the egraph;
  the risks:
  - petgraph +0.35% is not attributed;
  - the remaining bigint gap, against `SHARED` + `STEPSINK`
    (-6.59% vs -7.31%): loop B at 13, the pre-increment compare against
    a bound `postinc_ne` does not take;
  - aarch64 `mul_digits`' two-header outer loop. Before any aarch64
    default, the held-out exact counts.
- **`div_rem_core`** (+3.07M) and the high-word copy (8.2 item 3): not
  attributed.

## 10. Landing §9: what is a fix, what is a knob

### 10.1 `INDUCT2_SHARED` on x86-64

- `indvars::run` now takes the `Target` (it took `amode_scale`). The rule
  reads `PLIRON_INDUCT2_SHARED_X64`, which is in `DEFAULT_ON`, and applies
  it on x86-64 only. `PLIRON_INDUCT2_SHARED=1|0`, set either way, overrides
  it on every target with scaled addressing.
- aarch64 is not flipped. Its corpus is neutral to slightly better (clcg
  -0.05% weighted), but it has no held-out run.
- Tests: `indvars_shared.rs` (knob forced on) and `indvars_shared_x64.rs`
  (no knob: x86-64 keeps the index, aarch64 does not).

### 10.2 The `ireduce` push-down: a cost-model tradeoff, not a 64-bit bug

- The upstream rules push `ireduce` through `iadd`/`imul`/... and let
  extraction pick. Extraction does not count sharing; it picks per e-class
  by cost.
- From a 64-bit source the narrow op costs the same as the wide one, so
  the wide op, which another use keeps anyway, is chosen. The low half of
  `a * b + c` read both as `ireduce.i32` and as `>> 32`: one `imulq; leaq`
  on x86-64 and one `madd` on aarch64. Nothing is duplicated, so there was
  no 64-bit bug to fix.
- From an `i128` the narrow op is cheaper (the wide multiply is a
  `mulq; adc` sequence), so the narrow copy was extracted even where the
  wide value stayed live for its high half. Both ran: montgomery +34%.
- The `fits_in_64` source guard of §9 also blocked the good case: an
  `i128` whose only use is the `ireduce`. The guard is now
  `pliron_reduce_push_ok`: always for 64 bits or less, and for a wider
  source only when that source has no other use. It is unconditional (it
  decides a cost, so a knob would only bring back the bad case), and the
  default is byte-identical because no live `i128` reaches the egraph
  without `PLIRON_EGSAFE_I128=1`.
- Tests, under `EGSAFE_I128=1`:
  - `egsafe_i128_keeps_the_low_limb_on_the_wide_multiply`: a live wide
    value keeps the wide op alone. It fails with no guard.
  - `egsafe_i128_narrows_a_single_use_truncated_product`: `imulq; leaq`
    instead of `mulq; addq; adcq`. It fails with the `fits_in_64` guard.

### 10.3 `LFTR_KEEP`: a phase-ordering defect, so a knob, now default on x86-64

- Neither rule is unsound. `postinc_ne` (every target) rewrites a loop
  test onto the stepped register against a hoisted `n + k`. The egraph's
  `a + k == b + k` cancel rules undo it on every target, because the
  cancelled form looks cheaper to them.
- `pliron_cmp_cancel_ok` keeps the cancel off that one shape. That makes it
  an optimization gate in the AGENTS.md sense: `=0` loses the
  optimization and cannot miscompile. It keeps its off switch.
- x86-64: `pliron_x64_knob` (the `EGSAFE_LIVE` pattern) turns it on by
  default for an x86-64 build. Measured alone: hashbrown -0.65%, the
  other twelve unchanged. With `INDUCT2_SHARED`: bigint -3.82%, hashbrown
  -0.97%.
- aarch64 corpus: std -31 and clcg -767 weighted, wmov -0.031%. It is not
  flipped there without a held-out run.
- `POSTINC_NEZ` stays opt-in. It was only measured inside the
  four-knob set.

## 11. `EGSAFE_I128` again, `mul_digits`' second header, rustfft

### 11.1 `EGSAFE_I128` on top of the §10 defaults

Exact x86-64 instructions (13 workloads, checksums equal), against the
new default (`INDUCT2_SHARED_X64`, `LFTR_KEEP` on):

- **Better:** hashbrown -1.62%, lz4 -0.25%, regex -0.15%, petgraph -0.15%.
  Petgraph was +0.35% before §10; it is no longer a blocker.
- **Worse:** bigint +0.61% (`montgomery`).
- `.text`: app -8.1 KB, ext -6.2 KB.

bigint is the one blocker left on x86-64.

### 11.2 aarch64 `mul_digits`: a header copied into some of its latches

The chain:

1. The egraph rewrites `retsz = max(retsz, i + sz)` in two of the outer
   loop's latches. Each was a diamond (`brif` to the header twice); it
   becomes `umax; jump header`.
2. `mergechain`'s `dispatch_dup` copies a small pure block into each
   `jump` predecessor. Here that block is the loop header (the end test),
   so the copy goes into those two latches.
3. The `continue` latch (`a == 0`) ends in a `brif` and gets no copy.
   The loop now has two headers. `looprot` cannot repair that, and the
   static depth model scores the outer loop as a nest: 3,182 -> 25,749
   weighted.

The egraph is not producing a form the loop passes cannot unify. It makes
latches uniform, and the copy then splits them. The `select`s on the
header's test left in the body are a red herring: they are there with or
without the egraph.

`PLIRON_DDUP_ALLLATCH=1` (opt-in, `jumpthread::dispatch_dup`) copies a
header into its latches only when every back edge gets a copy.
- `mul_digits` under `EGSAFE_I128`: 25,749 -> 3,409.
- aarch64 static, weighted:
  - std -2.84% (44 functions better, 3 worse);
  - clcg -6.43% (371 better, 34 worse);
  - `report --check` clean.
- x86-64 exact instructions:
  - better: hashbrown -0.92%, petgraph -0.55%, toml -0.10%, syn -0.06%;
  - worse: regex +1.27%, tiny_skia +0.38%, serde_json +0.34%,
    lz4 +0.34%, bigint +0.05%.

It stays opt-in. Most of the static gain is the depth model reading a
two-header loop as a nest, and the executed counts do not follow
everywhere. Next step: the regex loop that a partial copy made cheaper.
Test: `tests/ddup_alllatch.rs`.

`mul_pow10` under `EGSAFE_I128` (730 -> 1,615) has another cause, not
yet found.

A measurement trap from this round: in zsh, `env $e` with
`e="A=1 B=1"` sets one variable `A` to `"1 B=1"`. Two-knob specs ran as
the baseline and looked like fixes. Run spec loops under bash.

### 11.3 rustfft `Butterfly32<f64>`: a checker artifact, fixed in the checker

The appbench-ext corpus (re-recorded) replays with one mismatch, at
`slp`:
- One byte differs, the top byte of an `f64`.
- Before, `fadd` stores `0x7ff8000000000000`. After, lane 1 of an `f64x2`
  `fadd` stores `0xfff8000000000000`.
- Both are quiet NaNs that differ only in sign. The sign of a NaN that
  arithmetic produces is unspecified in Rust (RFC 3514), wasm and
  IEEE 754, so this is not a miscompile.

The checker made scalar arithmetic NaNs canonical but not vector lanes.
It now makes them canonical lane by lane (`diffcheck::canonical_nan_lanes`;
test `arithmetic_nan_lanes_in_memory_are_not_pinned`, which fails without
the change). The ext corpus now replays with 0 mismatches (3,831 ok,
447 inconclusive).

## 12. Finishing `EGSAFE_I128`: three readers of the egraph's forms

### 12.1 What was left, and why

§11 left `EGSAFE_I128` with one x86-64 blocker (bigint +0.61%) and no
aarch64 or wasm held-out numbers. With those numbers, every regression
had the same cause. A function with a live `i128` gets an egraph for the
first time. The egraph's canonical form is fine locally, but a later pass
matches only the form the egraph replaced, or extraction keeps two
copies of a value that has another use. None of the regressions is a bad
local decision that only a cost weight could tune. Each is a reader that
did not know the form. Four fixes:

1. **x86-64 bigint +0.61% (`num_bigint::monty::montgomery`).** This is
   §9.2 item 3 again, not `mul_pow10`. The early egraph writes the entry
   guard `0 <u n` as `n != 0`, so `postinc_ne` cannot prove `p <= n`.
   `PLIRON_POSTINC_NEZ` (§9, opt-in until now) is the fix. Exact
   instructions: 509.87M base, 513.56M `EGSAFE_I128`, 493.91M with
   `POSTINC_NEZ` (-3.13%). `montgomery` alone: +4.5M, then -15.2M.
   Without `EGSAFE_I128`, `POSTINC_NEZ` changes no x86-64 app byte (ext
   +48 B, no count moves).
2. **aarch64 blind-sig +15.8% (num-bigint-dig `montgomery`).**
   `loopversion` versions the limb loop on a `SmallVec` spill test. It
   needs the loop's trip bound, which `exact_ub` reads from the zip
   minimum. After the egraph, the minimum is `select (a <u b), a, b`
   (`ifconv2`'s form of the min diamond), and the length recovered from
   the end pointer, `((p + n*8) - p) >> 3`, is `n & (2^61 - 1)`. Neither
   form was read, so the loop was not versioned. `PLIRON_LOOPVERSION_UB`
   reads both: the min is the smaller of the two bounds, and a `band`
   with a constant is bounded by its other operand. On the Linux-musl
   corpus copy of `montgomery`: base 649 weighted, `EGSAFE_I128` 435, with
   `LOOPVERSION_UB` 580 and the loop versioned ("3 tests, cap+40, 131
   body insts", d2 back from 23 to 50). Tests
   `loopversion::diagonal_egraph_form_bound_versions` (fails at `=0`) and
   `diagonal_egraph_form_max_rejects` (a max is not a bound).
3. **The open-coded `mulhi` rules duplicate a shared product.** Upstream
   rewrites `ushr (imul (uextend x) (uextend y)), 64` as `uextend (umulhi
   x y)` even when the same `imul`'s low half is also read. Extraction
   then keeps both multiplies: wasm32's `__multi3` went from 6 to 8
   `i64.mul`, and aarch64's `montgomery` got an extra `umulh`.
   `PLIRON_MULHI_ONEUSE` (vendored) fires the rule only on a single-use
   product. Test `egraph_rules::mulhi_oneuse_keeps_a_shared_wide_product`
   (fails at `=0`).
4. **x86-64 petgraph +0.31%.** In `dijkstra::with_dynamic_goal`
   (callgrind +226k), `BinaryHeap`'s sift-down is an `Ord::cmp` cascade:
   `eq`, `ult`, then the `ugt` arm. Without the egraph that arm is a
   `brif`. `retest`'s trichotomy decides it, and `fold_trichotomy_pairs`
   turns the two remaining compares into one `select (ult)` (`cmp; sbb`
   with `SELCARRY`). With the egraph, the arm is already `select (ugt),
   x, y`, and `retest` read only branches. `PLIRON_RETEST_SEL` folds a
   `select` whose compare the dominating chain decides (the same
   `decided_on_entry` the branch fold uses, now one function). It also
   drops the compare when nothing else reads it, so the block becomes a
   trampoline and the pair fold takes it. Test `tests/retest_sel.rs`
   (the cascade collapses to one `select`; fails at `=0`). Even after the
   select fold, the dead `ugt` compare kept the block from being a
   trampoline, until its removal was added.

`mul_pow10` (§11) is a separate case. It changes static weight only
(aarch64 std +885 weighted) and appears in no executed count below.

### 12.2 Measured, `EGSAFE_I128` + the four fixes (`allr`)

x86-64, 13 workloads, exact instructions, checksums equal, against the
default at 5fd491ce (`/root/wk5-sweep3`):

| | `all` (without `RETEST_SEL`) | `allr` | `RETEST_SEL` alone |
|---|---|---|---|
| bigint_modpow | -3.13% | -3.13% | 0 |
| petgraph_alloc | +0.31% | **-2.24%** | 0 |
| lz4_roundtrip | -0.25% | -0.25% | 0 |
| regex_search | -0.15% | -0.15% | 0 |
| hashbrown_100k | +0.81% (-1.98% in an earlier sweep) | -0.49% | +0.17% |
| other 8 | 0 | 0 | 0 |
| `.text` app / ext | -8,512 / -6,000 B | -8,672 / -6,016 B | -128 / 0 B |

hashbrown_100k uses foldhash's `RandomState`, and its count moves run to
run by about 1%: two sweeps of the same `all` binary read -1.98% and
+0.81%. It is not a signal either way.

aarch64 held-out, callgrind exact non-nop, 2 placement copies:

| program | `allr` | verdict |
|---|---|---|
| blind-sig | **-0.92%** (`montgomery` -393k; `mac::long` +65k, allocator +30k) | REAL win |
| rust-compression | +0.016% (+6.4k) | accepted (below) |
| rust-html-rewriter | +0.004% (+3.5k) | noise-level |
| rust-protobuf | +0.002% | noise-level |
| rust-json | +0.001% | noise-level |
| blake3, pulldown-cmark, regex | 0 | |

`RETEST_SEL` alone on aarch64: blind-sig copy 0 +0.131% but median
+0.007%, all in `alloc_slot`/`malloc`/`free` (placement); the rest 0.

The compression +6.4k is `BrotliCompareAndPushToQueue<HistogramLiteral>`.
The egraph now sees it (it inlines a `u128` hash) and its extraction
spills one more value. It is the same with `EGSAFE_I128` alone, and none
of the four fixes touches it. It is **accepted** against blind-sig -0.92%
and bigint -3.13%: 0.016% on one program, with a cause in the register
allocator rather than in a missing reader.

aarch64 static (`clif-check codegen`, local corpora, weighted, `all`):
std +0.25% (all of it `Big64x20::mul_digits` +22.6k, §11.2, plus
`mul_pow10` +885; better: `gimli` -10k, `f64::from_str` -1.4k); clcg
**-7.66%** (moves -22.3%, stack -3.7%). `report --check` under
`PLIRON_VERIFY=full`, all five knobs: std 3,660 ok / 469 inconclusive,
clcg 33,630 / 3,381, both identical to base; no mismatch, no panic.

wasm32: bench module 101,422 -> 101,294 B, real.sh 163,459 -> 163,598 B
(+139: `f64::from_str` +92 ops, grisu `format_shortest_opt` +9). Exact
executed ops (`wasm-interp --trace`, `allr`): k_strwork -0.139% (+0.054%
with `EGSAFE_I128` alone, the `__multi3` multiply; -0.055% with `all`),
k_sieve -0.001%, real.sh records +0.010% (+406 ops), the other kernels and
programs identical. All results equal.

### 12.2a The flip's gate: a `vmax` shift on an `i128`

The x86-64 `gate --full` of the flip found four fuzz regression seeds
(1276, 2542, 30177, 5042) that ICE in a debug build at `clifpeep.rs`
`vmax_d`. Its `ushr` arm shifted the type's `u64` ceiling by the amount,
and its `ishl` arm tested `a < 1 << (w - s)`. For an `i128` the ceiling
is the "unknown" `u64::MAX`, and a shift of 64 or more overflows. The
release result was also not a bound: `x >>u 1` of an `i128` can be 2^127.
Once the egraph ran in such functions, a shift of an `i128` reached it.
The arms now leave a type wider than 64 bits unbounded (test
`tests/vmax_wide.rs`). aarch64 compiles the same seeds to different code,
and the local gate passed them. Two x86-64-only tests
(`egraph_safe_counts_only_values_in_the_layout`,
`step_sink_moves_a_loop_step_below_its_folded_reads`) model a function the
egraph skips because of its `i128`. They now pin `PLIRON_EGSAFE_I128=0`.

### 12.3 `DDUP_ALLLATCH`: dropped for this round

`PLIRON_DDUP_ALLLATCH` (§11.2) stays opt-in and is not pursued further.
It removes `mul_digits`' second header, but most of that is the static
depth model reading a two-header loop as a nest. In execution, the cost is
one extra end test per digit, in a function no held-out program runs hot.
The x86-64 cost is real: regex +1.27%, tiny_skia +0.38%, serde_json
+0.34%, lz4 +0.34%. Copying a header into only some latches is a shape
problem in `dispatch_dup`. The fix belongs there (do not copy a loop
header into a latch at all, or rotate first), not in an all-or-nothing
knob.

### 12.4 Left for the backlog

- The `div_rem_core` and high-word-copy leftovers from the bignum
  attribution. Neither is a reader of an egraph form, and neither is
  cheap, so they are not part of this flip. Related: num-bigint-dig
  `mac::long` +65k on blind-sig under `allr` (inside the -0.92%).
- dragon `mul_pow10` static weight (730 -> 1,615, §11). It does not show
  in any executed count.
- `BrotliCompareAndPushToQueue` +6.4k (above).
