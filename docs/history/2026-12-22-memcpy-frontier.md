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

## Knobs

- `PLIRON_MEMFAST_BARE` (default on, `=0` off).
- `PLIRON_MEMFAST_DROP=<mask>` (measurement probe): at sites outside
  cycles, the compact tiers in the mask call libc (1 `[1,3]`, 2 `[4,7]`,
  4 `[8,15]`, 8 `[16,32]`).
