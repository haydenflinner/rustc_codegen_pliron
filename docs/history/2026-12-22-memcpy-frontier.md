# 2026-12-22: the runtime-size copy expansion, speed/size frontier

The genus table (`2026-12-22-native-siz-genus.md`) puts 56.7 KB of the
four genus crates' excess over LLVM in the expansion of runtime-size
`memcpy`/`memmove` (`PLIRON_MEMFAST=0` saves it). This note measures what
each part of that expansion buys at run time, to find where expanding
stops paying.

## What the expansion is

`small_copy_or_call` (`pliron-clif-lower/src/lower.rs`) has two shapes:

- **Small sites** take the compact tiers. A site is small when it is on a
  CFG cycle (`MEMFAST_SMALL=loop`) or its function has at most
  `MEMFAST_SMALLFN` (1024) IR ops (drop glue excepted, `NODROP`).
  - The tiers: `[1,3]` three byte moves, `[4,7]` and `[8,15]` two
    overlapping words, `[16,32]` two overlapping vectors.
  - Anything else goes to libc.
- **Other sites** take only `[16,32]` inline ahead of the libc call.

`MEMFAST_STRIDE` (default on since 2026-12-21) already drops the tiers
that a size known to be a multiple of a stride never reaches. Everything
below is measured on top of it.

## Bytes (`__text`, four genus crates: serde-json, miniz-oxide, num-bigint, regex-automata)

| config | saved | what goes |
|---|---:|---|
| `MEMFAST=0` | 55,148 | all of it |
| `MEMFAST_SMALL=0` | 29,564 | small tiers everywhere |
| `SMALLFN=0` + `BARE=1` | 23,900 | small tiers and `[16,32]` outside loops |
| `MEMFAST_OUTLINE=4` | 15,926 | sites outside loops call a per-CGU helper |
| `MEMFAST_SMALLFN=0` | 12,524 | small tiers outside loops |
| `MEMFAST_SMALLFN=256` | 7,232 | small tiers in functions of 257-1024 ops |
| **`MEMFAST_BARE=1`** | **5,040** | `[16,32]` at sites without small tiers |

Each tier dropped on its own at sites outside loops (`PLIRON_MEMFAST_DROP`
probe, on top of `BARE`):

| tier | `[1,3]` | `[4,7]` | `[8,15]` | `[16,32]` | `[1,15]` | all four |
|---|---:|---:|---:|---:|---:|---:|
| saved | 2,512 | 1,792 | 1,856 | 2,424 | 6,748 | 9,424 |

## Speed

Held-out exact counts (callgrind, aarch64-linux-musl). The numbers are the
non-`nop` instruction delta against the default, in %. blake3,
compression and regex are within ±0.1% in every row and are left out.

| config | json | protobuf | pulldown | html | blind-sig |
|---|---:|---:|---:|---:|---:|
| `BARE` | **-0.074** | -0.003 | +0.013 | -0.007 | -0.052 (rerun +0.044) |
| `SMALLFN=256` | +0.974 | +1.315 | +0.269 | +0.022 | 0 |
| `SMALLFN=0` | +1.093 | +1.313 | +0.547 | +0.538 | +0.006 |
| `SMALLFN=0`+`BARE` | +0.714 | +1.267 | +0.389 | +0.376 | -0.017 |
| `SMALL=0` | +1.199 | +1.851 | +2.103 | +0.532 | +0.043 |
| `MEMFAST=0` | +0.905 | +1.509 | +1.523 | +0.324 | +0.011 |
| `OUTLINE=4` | +7.180 | +9.427 | +0.697 | +0.660 | +0.075 |
| `BARE`+drop `[1,3]` | +0.225 | +0.820 | +0.686 | +0.589 | -0.024 |
| `BARE`+drop `[4,7]` | +0.690 | +0.569 | +0.391 | +0.090 | -0.132 |
| `BARE`+drop `[8,15]` | +0.188 | -0.049 | +0.275 | +0.076 | -0.016 |
| `BARE`+drop `[16,32]` | +0.105 | +0.271 | +0.027 | +0.036 | -0.108 |
| `BARE`+drop `[1,15]` | +1.267 | +1.415 | +0.680 | +0.694 | -0.115 |

blind-sig moves ±0.1% with its RNG: its two `BARE` runs disagree in sign.

Native kernels: instructions per op at a fixed iteration count. Every
config is within ±0.3%, except `strwork`. `strwork`'s own base spreads
from -3.65% to +0.73% over four placement copies, so its ±1.5..3% steps
are noise.

## Reading

- **`BARE` is the one free point.**
  - A site that takes no small tiers is outside loops in a function of
    more than 1024 ops. A copy there that the inline `[16,32]` arm would
    take is rare.
  - The diamond adds two compares in front of every other size. Without
    it the site is the plain libc call that LLVM emits.
  - rust-json gets faster: -34.5k instructions, mostly cbranch, in
    `Post::serialize`.
  - `__text` -9.2 KB on the 14 ctime inputs: regex-syntax -1,712,
    serde-derive -768, syn -736, aho-corasick -704, plus the four genus
    crates.
  - Wasm modules are unchanged.
  - **Default on** (`PLIRON_MEMFAST_BARE`, `=0` off). Gate 163/163; the
    `slotpromlt` stanza pins it off for its spill-CSE fixture.
- **No other knee.** Every tier is paid for at run time at sites outside
  loops:
  - `[1,3]` and `[4,7]` (short keys and tags in json, protobuf and html)
    cost the most per byte saved;
  - `[8,15]` and `[16,32]` cost the least, but still 0.1-0.3% on json,
    pulldown and protobuf for about 2 KB each.
- **Lowering `SMALLFN` does not help.** Function size does not separate
  hot from cold: at 256 ops it already costs json +0.97% and protobuf
  +1.3%, for 7.2 KB.
- **The trade beyond `BARE`** is about 0.1-0.4% on the string-heavy
  programs per KB:
  - `SMALLFN=0`+`BARE` takes 24 KB for json +0.7% and protobuf +1.3%;
  - `MEMFAST=0` takes 55 KB for pulldown +1.5% as well (its loop sites).
  - By the no-trading rule it stays where it is.

## B5: what a call costs today

`OUTLINE=4` (sites outside loops call `__pliron_small_memcpy`, a per-CGU
helper that runs the same tiers) is the worst row: json +7.2%.

- The helper ran 3.81M instructions for the traffic that musl's `memcpy`
  ran in 0.77M under `MEMFAST=0`.
- The helper runs about 21 instructions per call: its frame (it can call
  libc), the size chain, the moves, `ret`.
- The site also loses the caller-saved registers across the call.

So an ordinary out-of-line copy costs more than the libc call it was meant
to beat. The B5 premise stands: a helper with arguments in fixed scratch
registers, no frame and no clobbers would cost about the tier chain.

The size half of B5 is bounded by this table: outlining every site
outside loops saves 15.9 KB on the four crates. The convention is
the only route to the rest of the genus without the 0.1-0.4%/KB trade.
It needs:
- a vendored calling convention (`CallConv::PlironCopy`);
- frameless helper bodies with no callee saves;
- fixed-register operands at the call site in lowering.

## B5: the leaf helper (`PLIRON_MEMFAST_LEAF`)

Built the same afternoon. The helper itself is not the hard part. The
sites are.

**At lowering it loses.** A first version outlined at lowering time:
every `small` site outside loops (`=1`) or every `small` site (`=2`) became
`call __pliron_copy_leaf(d, s, n)`, a frameless leaf of 33 aarch64
instructions (tiers `[k,2k]`, `[8,15]`, `[4,7]`, then three byte moves;
no frame, no saves, its clobber set known to FASTCC).

| | `=1` | `=2` |
|---|---:|---:|
| `__text`, four genus crates | -11.0 KB | -31.1 KB |
| rust-protobuf | +6.79% | +8.49% |
| rust-json | about +4% | +4.8% |

Most "runtime-size" copies are not runtime-size after the CLIF pipeline:
- `slotprom` and `loadfwd` forward the length out of a slot;
- the tiers then fold to one or two moves (protobuf's `uint32::encode` is
  one `strb`).

A call made at lowering pins the site before that happens. The helper ran
about 15 instructions where the folded site ran one or two.

**After the pipeline it is a checked rewrite.**
`pliron_clif_opt::copyleaf` runs on the optimized CLIF, so it sees only
sites whose tiers survived. It starts from each libc `memcpy`/`memmove`
call and checks the blocks above it rather than pattern-matching them:
- **The interpretation.** It interprets the region for every `n` that the
  tests dominating the entry allow (`0..=2k`, and `2k + 1`). It accepts
  the region when:
  - each run writes exactly `d[i] = s[i]`;
  - each run ends where the libc call's block goes, passing what it
    passes (tail-duplicated joins are matched by equivalence);
  - every `n > 2k` reaches the libc call untouched.
- **Shapes it follows:**
  - tiers whose zero test an earlier branch folded (`n = k0 - x` with
    `x == k0` tested above);
  - recomputed copies of `s` and `d`;
  - tails that tail duplication copied into every tier.
- **The rewrite.** The entry branches `n > 2k` to libc, else to a clone of
  the libc block that calls the helper.
- **When the helper is defined.** The first FASTCC phase counts each
  function's checkable sites when it parks the CLIF. A CGU with at least
  `PLIRON_MEMFAST_LEAF_MIN` (2) sites defines the helper and seeds its
  clobber set into the second phase, which rewrites. A helper per CGU
  that has one or no site costs more than it saves: the first post-pipeline
  build grew every genus crate, about 132 B a CGU.

`__text` against the default:

| input | `=1` | `=2` |
|---|---:|---:|
| serde-derive | -1,792 | -1,792 |
| regex-syntax | 0 | -1,408 |
| num-bigint | -784 | -784 |
| serde-json | -460 | -460 |
| syn | -384 | -384 |
| kernels | 0 | -144 |
| aho-corasick | -112 | -112 |
| miniz-oxide, regex-automata, gimli, unicode-norm, futures-util | 0 | 0 (regex-automata -48 at `MIN=1`) |
| **12 native inputs** | **-3,532 (-0.09%)** | **-5,084 (-0.13%)** |

Wasm is not touched (no FASTCC); x86-64 has no FASTCC either.

Held-out exact counts, non-`nop`:

| | `=1` | `=2` |
|---|---:|---:|
| rust-json | +0.001% | +0.002% |
| rust-html-rewriter | +0.012% | +0.012% |
| regex | +0.001% | +0.010% |
| rust-protobuf | +0.002% | -0.000% |
| blind-sig | -0.054% | -0.140% |
| blake3, compression, pulldown | 0 | 0 |

- json does not move beyond noise. The bar holds.
- blind-sig moves in `montgomery` and in the allocator. It has no helper
  calls: FASTCC and allocator noise.
- **The floor.** html runs the helper at two sites in lol_html's
  attribute code: helper +56.3k, `set_attribute`/`try_from` -45.5k. That
  is about two instructions a call more than the tiers inline: the `bl`,
  the `ret`, and a zero test the inline site had folded. A helper cannot
  get below this. The site's `n > 2k` test is the one the tiers already
  had, and the helper's chain is the tiers' own chain.
- regex `=2`: helper +11.2k, `Literals::cross_product` and `Vec<Literal>`
  clone -6.7k (sites in loops).

**Size classes have nothing to take.** A specialization by size class
(`copy_16/32/64`) is for copies whose size is known. Those are already
one or two load/store pairs inline, which is less than the call's
argument setup.

**Status.** It landed opt-in (`8bafec70`), then became the default at
`=1` (sites outside loops; html +0.012% is logged here as accepted).
Crates tier 2 at `=2`: 34/34, 0 pliron-only. Gate passed at the default and
with `=2`. Tests: `copyleaf::tests` (six shapes; a wrong tier, an
out-of-range read, or a differing tail is refused), and the stanza
`copyleaf` (every length through five sites, overlapping moves both ways;
a helper with a wrong byte offset fails it).

**What bounds it.** Of serde-json's runtime-size libc calls, 8 have tiers
that survive and check. The refusals are mostly sites with no tiers at
all: non-small sites, which are bare since `BARE`. The genus's 56.7 KB is
nearly all tiers that fold to constants at sites that run hot. The leaf
helper takes what is left, about 0.1%.

## x86-64: the two flips (big-vps, appbench at `0f22cf1a`)

Exact `instructions:u` with each knob off, against the default:

| | `MOVEHINT=0` | `MEMFAST_BARE=0` |
|---|---:|---:|
| `.text` (app + ext) | +15.9 KB | +7.6 KB |
| syn_parse | +0.069% | -0.154% |
| serde_json | +0.250% | +0.029% |
| toml_roundtrip | +0.282% | -0.340% |
| regex_search | -0.330% | 0 |
| flate2_deflate | +0.020% | +0.096% |
| tiny_skia_2d | +0.116% | +0.139% |
| hashbrown_100k | +0.386% | -0.021% |
| lz4_roundtrip | +0.077% | 0 |
| bigint_modpow | +0.007% | **-6.487%** |
| chacha_arx | -0.082% | 0 |
| sha256, fft, petgraph | within 0.01% | within 0.01% |

All checksums are equal.

- **`MOVEHINT` holds on x86-64.** It saves 15.9 KB and wins on six
  workloads. It costs regex_search +0.33% and chacha +0.08%. It stays a
  default; the regex_search row is logged here as an accepted trade.
- **`MEMFAST_BARE` is not a win on x86-64.** At `0f22cf1a` it cost
  bigint_modpow +6.9%, toml +0.34% and syn +0.15%. It is now off there
  (`23a2cc23`); `PLIRON_MEMFAST_BARE_X64=1` turns it on.
- **Remeasured at `23a2cc23`.** That commit is on top of the x86-64
  `INDUCT2_SHARED`/`LFTR_KEEP` defaults. `BARE_X64=1` against the new
  default:

  | | `BARE_X64=1` |
  |---|---:|
  | `.text` | -7.6 KB |
  | toml_roundtrip | +0.341% |
  | syn_parse | +0.154% |
  | petgraph_alloc | +0.107% |
  | bigint_modpow | +0.098% |
  | hashbrown_100k | -0.626% |
  | tiny_skia_2d | -0.139% |
  | flate2_deflate | -0.096% |
  | the rest | within 0.03% |

  - The bigint loss was mostly an interaction with the `montgomery` loop
    those defaults rewrote, not `memcpy`'s price.
  - What is left is a trade, so by the no-trading rule x86-64 keeps the
    tier.

## Knobs

- `PLIRON_MEMFAST_BARE` (default on, not on x86-64, `=0` off;
  `PLIRON_MEMFAST_BARE_X64=1` on there).
- `PLIRON_MEMFAST_LEAF` (default `1`, `=0` off; aarch64 with FASTCC;
  `=2` takes sites in loops too), `PLIRON_MEMFAST_LEAF_MIN=<sites>` (2): the
  checked leaf-helper rewrite; `PLIRON_TRACE=pliron::copyleaf=debug`
  names each refusal, `pliron::memfast=debug` each rewrite.
- `PLIRON_MEMFAST_DROP=<mask>` (measurement probe): at sites outside
  cycles, the compact tiers in the mask call libc (1 `[1,3]`, 2 `[4,7]`,
  4 `[8,15]`, 8 `[16,32]`).

# Item 2: call-argument shuffles (`PLIRON_RA2_MOVEHINT`)

The native genus note counted, on regex-automata, 1,424 copies from one
argument register into another ahead of a call, against LLVM's 274
(`2026-12-22-native-siz-attack.md`). The question was whether the ABI's
assignment forces them or how we place the values does.

## They are an artifact

For each argument shuffle, the census looks at what defined the source
register in the same block (scratchpad `shuf.py`/`shuf2.py`;
`llvm-objdump` of the ctime objects):

| source of `mov xA, xB` (A, B in x0-x7) | ours | LLVM |
|---|---:|---:|
| live into the block (parameter, earlier result) | 642 | 265 |
| constant or GOT load in the block | 395 | 1 |
| computed in the block | 221 | 6 |
| copy in the block | 125 | 2 |
| **total** | **1,383** | **274** |

LLVM almost never computes a value into the wrong argument register. We
do it 741 times. Two things combine:

- **The copy.** Cranelift copies a call argument with other uses into a
  fresh vreg before the call (`arg_detach`, vendored `machinst/lower.rs`).
  Only that copy carries the fixed-register use. Without the copy the
  value would require the register over its whole range and split around
  every clobber (serde_json's escape scan).
- **No hint for the copy.** regalloc2 sees the copy as an ordinary
  instruction. The source took the first free register in scan order.
  LLVM's greedy allocator takes the physical register of the `COPY` as a
  hint.

`PLIRON_RA2_POTTS_COPY` makes copies identities after allocation, but it
leaves these. `PLIRON_RA_EXPLAIN` now names the refusal (`potts copy vN:
refuse rK`). Of 1,320 x0-x7 copy pairs:

- 601: the source has more than one live range;
- 291: the source is live into the block;
- 223: relabelling would break another copy of the range;
- 123: the target register is busy.

`PLIRON_ARGPARAM=2` (no detach copy for any block's parameters) takes 210
shuffles away but grows every genus crate (regex-automata +2.0 KB, stack
+936 B): the fixed requirement reaches back into hot loops (`find_fwd`).

## The fix: a move hint at allocation time

`move_hint` (vendored regalloc2, `ion/hints.rs`): a bundle about to be
allocated tries first the register that a program move hands its value to
(or takes it from). That is the other side's register if it has one,
else the other side's single fixed-register constraint (the call
argument). A hint is taken only when the whole bundle fits, so nothing
else changes.

- `=1` uses it only when the bundle has no spillset hint;
- `=2` also uses it in place of the spillset hint.

| | `=1` | `=2` |
|---|---:|---:|
| `__text`, four genus crates | -4,880 B | -4,748 B |
| `__text`, 14 ctime inputs | | -10,464 B (every native input smaller, wasm unchanged) |
| pulldown-cmark | -0.554% | **-0.573%** |
| rust-compression | +0.016% | **-0.322%** |
| blind-sig | -0.182% | **-0.220%** |
| rust-protobuf | -0.121% | **-0.120%** |
| rust-html-rewriter | -0.063% | **-0.045%** |
| blake3 | -0.003% | **-0.032%** |
| regex | -0.019% | **-0.020%** |
| rust-json | -0.004% | **-0.002%** |
| kernels (instructions/op) | fib -3.6% | fib -3.7%, the rest within noise |

The program rows are held-out exact counts, non-`nop`.

**Default `2` since 2026-12-22** (`=0` off).
- The gate passed (163/163), and so did crates tier 2 (34/34, 0 pliron-only).
  The `repro_serde_json` shape test pins
  `=0`: its spill/remat shape no longer arises.
- rafuzz: 100k seeds at `=1` and at `=2`, no failure.
- Measured on aarch64 only; the hint is target-neutral.

regex-automata after the flip:

| argument copies ahead of calls | default before | `MOVEHINT=2` | LLVM |
|---|---:|---:|---:|
| from x0-x7 (shuffles) | 1,378 | 1,020 | 274 |
| from x8-x18 (dies at the call) | 518 | 381 | 705 |
| from fp/lr (x30 as a temporary) | 332 | 146 | 0 |
| from x19-x28 (lives across the call) | 4,132 | 4,072 | 3,633 |
| **total** | **6,360 (25.4 KB)** | **5,619 (22.5 KB)** | **4,612 (18.4 KB)** |

## What is left

- **Live-in shuffles (548).** The value reaches the block in a register
  and its bundle spans several blocks. The hint must fit the whole
  bundle, and the argument register is clobbered by the calls the bundle
  crosses. LLVM has 265 of these, some inherent (a parameter passed on
  in another position).
  - The next step is to split such a bundle at the last call before the
    copy, then hint the tail.
  - That is the same job as `POTTS_COPY`'s multi-range case: 601 of its
    refusals.
  - Not done (reasoning, not measured): a split relocates the copy
    rather than removing it. Past the last call the value is in a
    callee-saved register or a spill slot, so `mov x0, x19` is inherent.
    Without a call between, splitting at the block entry puts the same
    `mov` at the split point. A split wins only when its point runs less
    often than the copy, or when the earlier piece could take the
    argument register too, which is what the hint already tries. Count
    the 548 by the frequency of their split point first, before building
    it.
- **The same constant in two arguments (168).** For example `(n, 8, 8)`
  as `mov x2, #8; mov x1, x2`.
  - Equal bytes to LLVM's two `mov #8`; not waste on aarch64.
  - Waste only where the constant takes more than one instruction to
    build.
- **Values that live across the call (4,072 vs 3,633).** These are
  inherent copies out of callee-saved registers. The excess follows our
  larger live-across sets (inlining and pass copies), not the shuffle.
