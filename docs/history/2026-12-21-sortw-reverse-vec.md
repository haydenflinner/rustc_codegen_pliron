# sortw: vectorized `slice::reverse`; wasm parse_only is not a regression (2026-12-21)

Task: `task_88cb0da5035e`. Commits `f73cd15a` (three knobs, default
off), `36a5ef3a` (`bench/wasm/run.mjs` median), `53c6bb66` (the knobs on).

## 1. sortw: 1.305x -> 0.908x LLVM's instructions

The kernel clones a vector and then runs `{ v.reverse(); v.sort_unstable() }`
30 times. Only the first sort does real work. After that, ipnsort finds one
descending run and reverses it, so the hot code is `slice::reverse` twice
per iteration, plus run detection. LLVM vectorizes the reverse
(`ldp q; ext.16b #8; stp q`, 13 instructions per 4 pairs). Our reverse was
scalar: inside ipnsort plain, and inside the bench closure unrolled 8 times
by `punroll` with a bounds check in every copy.

Three causes, one knob each:

- **`PLIRON_COUNT_SWAP`** (`loopidiom::count`). std's `revswap` loop
  tests `n > i`, which puts the induction variable on the *right* of
  `icmp ugt`. `count` found the iv on the y side but did not swap the
  `stay` predicate, so `loopvec` saw `trips_idx ... ugt` with the operands
  reversed and bailed. The fix is `stay.swap_args()` on that path. This
  change carries most of the win: sortw 0.840x and sieve 0.940x
  instructions against the defaults. It also changes `trim_start_matches`,
  matmul, `String`'s `Debug` and `median3_rec`.
- **`PLIRON_BCHECK_FOLD_REVSUB`** (`bcheck`). The reversed index's check
  `(n-1)-(i+k) u< n` is a tautology inside the loop, and `bcheck` already
  knew this. It only skipped versioning, so `celim` folded the check after
  `punroll` had copied it eight times. bcheck now rewrites the `brif` into
  a jump to its safe side. Alone: sortw 0.993x.
- **`PLIRON_LOADPRE_LOOPGUARD`** (`loadfwd` PRE). In the bench closure
  there is a load of the Vec's pointer and length after the loop.
  loadfwd's upward climb carried that load into the loop header and put
  reloads on the back edge. `loopvec` then saw a non-linear header
  parameter. An edge into a header now carries a load only when the
  load's block lies in that header's loop: the union of the natural loops
  of all latches the header dominates, cached per header and capped at
  1024 blocks. The first version took the natural loop of each back edge
  separately. It broke `loadpre_carry::field_load_carried_around_the_loop`,
  whose load sits in another arm of a multi-latch loop.

Native kernels, interleaved exact counts per op (`(I(2N)-I(N))/N`), all
three knobs against LLVM:

| kernel | instructions | cycles |
|---|---:|---:|
| sortw | 1.305x -> **0.908x** (77.4M vs 85.3M) | 1.094x -> **0.941x** |
| sieve | 0.793x -> 0.747x | |
| hashmap | 0.970x | |
| strwork | 0.987x (executed alignment nops; ±3% with layout) | |

Over all 19 kernels against the defaults: geomean 0.990 instructions and
0.997 cycles, with no kernel worse. ipnsort's reverse is now 22
instructions per 8 pairs (LLVM 26) behind a runtime overlap check, because
the two halves carry no `noalias`.

Correctness:
- A reverse test over u8/u16/u32/u64, lengths 0..300 and subslices: 0 bad.
- `PLIRON_DIFFCHECK=step` clean.
- Corpus replays with all three knobs on, `PLIRON_VERIFY=full --check`,
  read from other lanes' corpora: std 4979 functions, regex 2341, trout
  smoke 4155. 0 mismatches and 0 panics; the inconclusive counts equal
  those with the knobs off.
- Gate green on both commits.

Tests:
- `pliron-clif-opt/tests/loopvec_revswap.rs` (the bound on the left is
  vectorized, and it matches the interpreter for n in 0..63; fails with
  `PLIRON_COUNT_SWAP=0`).
- `pliron-clif-opt/tests/loadpre_loopguard.rs` (no reload in the loop;
  fails with the guard off).
- `bcheck::tests::bcheck_folds_revsub_tautology`.

### Held-out programs

`ab.py` macOS counts were no use on a machine at load 13-24.
`PLIRON_BCHECK_FOLD_REVSUB=1` leaves every held-out binary byte-identical,
yet its rows moved ±0.5%, and the default's own count moved 4% between two
runs (protobuf 104.9M vs 100.8M). The verdict therefore comes from
callgrind (`irdiff.py`, aarch64-linux-musl), defaults against all three
knobs:

| program | default | knobs | delta |
|---|---:|---:|---:|
| blind-sig | 31,182,497 | 31,103,621 | -0.253% |
| regex | 45,376,153 | 45,383,298 | +0.016% |
| rust-html-rewriter | 92,948,792 | 92,953,708 | +0.005% |
| rust-protobuf | 59,880,151 | 59,882,596 | +0.004% |
| pulldown-cmark | 47,168,020 | 47,166,434 | -0.003% |
| rust-compression | 38,649,435 | 38,649,299 | -0.000% |
| rust-json | 46,649,511 | 46,649,439 | -0.000% |
| blake3-scalar | binary unchanged | | |

## 2. wasm parse_only: bimodal, not regressed

The evening scoreboard (`2026-12-21-kernel-scoreboard-ce4f59a9.md`) gave
parse_only +9.7% against LLVM at `--perturb=8`. The November and
2026-12-19 figures of 0.96-0.99x were single-layout runs. Findings:

- **The suspect knobs.** `PLIRON_BUNROLL_UB=0` and `PLIRON_CMPCANCEL_SUB=0`
  give a byte-identical wasm module. With `SELCHAIN_EARLY`/`SELEQ_EXT` off
  the module is the one built before their flip. With them on, and with
  `RANGEFOLD_EARLY` off, the modules differ but every perturbed copy times
  the same as the default, within 1%.
- **The LLVM side.** An LLVM module built with the pre-rebase toolchain
  (`nightly-2026-10-22`) runs at the speed of today's (0.0%,
  [-0.5..+0.2%]).
- **Per copy** (`WASM_PER=1`, new): every copy with the 4-byte pad
  (`pad=1`) is +9..+11% against LLVM, and every copy without it is
  -3..-5%. LLVM stays at 379-381 ms in all eight. The eight copies split
  4/4, and `median()` took element `[n >> 1]`, the upper mode.
- **The 93db402c module** (the 0.962 single-layout figure, built in a
  scratch worktree with its own toolchain) splits the same way: pad=0
  -4.4..-4.8%, pad=1 +8.7..+9.7%.

So there is no regression. Today's module and `93db402c`'s are equal in
both modes. `run.mjs`'s median now averages the two middle values for an
even count. parse_only then reads +2.3% [-4.7..+11.5%], the layout
average.

Still open, and a task of its own: our parse_only loop is sensitive to a
4-byte shift and LLVM's is not. The November note
(`2026-11-17-v8-placement.md`) measured 243 vs 259 ms for the two parities;
today the spread is about 14%. Explaining it needs the TurboFan listings of
both parities (`harness/v8/mcode.sh`).

## wasm kernels with the three knobs

`node bench/wasm/run.mjs --perturb=8`, the defaults before the flip
(`m0`) against the three knobs on (`k3`). The module goes from 110,532 to
110,163 B.

| kernel | before | after |
|---|---:|---:|
| sieve | -6.0% | **-12.3%** |
| sortw | +0.6% | **-1.3%** |
| strwork | +7.4% | +8.6% |
| parse_only | +2.4% | +2.8% (same code; bimodal) |
| the other 12 | | within 0.2% |
| geomean | 0.902 | **0.897** |

Logged as an accepted trade: **strwork on wasm is about 1% slower**. With
`WASM_PER=1` k3 is behind in 7 of 8 copies, by 0.5-1.5%.
`PLIRON_COUNT_SWAP` lets `loopidiom` count the zero-fill loop of
`Big32x40::mul_pow2` (`for i in 0..digits { base[i] = 0 }`). That loop is
inlined into `dragon::mul_pow10`, `format_shortest` and `format_exact`,
which gain 8 `memory.fill`s, and V8 runs `memory.fill` as a call to a
builtin. `{:>8.3}` takes dragon's exact path on every value. LLVM emits the
same `memory.fill`, in its out-of-line `mul_pow2`. The fix would be a wasm
rule that leaves short fills of an unknown count as loops, but sieve's
`vec![true; n]` fill is the one that wins 6%, so the count alone cannot
decide. Native strwork is unchanged apart from nop placement.
