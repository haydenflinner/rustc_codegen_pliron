# Dead copy tiers by stride; COUNT_SWAP narrowed to one-exit loops (2026-12-21)

Task `task_4f3abe0ee4bf`, after the scoping in
`2026-12-21-pgo-size-scoping.md`. Three items. Item 2 (the Linux `mallctl`
resolver) is written up in `2026-12-21-compile-mem-fix.md`, "Linux x86-64".
This log holds items 1 and 3. Host: macOS aarch64, release dylib, pinned
`ctime-v3` inputs (`64eb9ed7`), load average 10-17 from other agents.

## Item 1: `PLIRON_MEMFAST_STRIDE`

**What it does.** A runtime-size `memcpy`/`memmove` site gets inline
tiers: `[16, 32]` (two overlapping 16-byte moves), and at `small` sites
also `[8, 15]`, `[4, 7]`, `[1, 3]` and an inline `n == 0`. Rust copy
sizes are usually `len * size_of::<T>()`. `clif_stride` (in
`pliron-clif-lower/src/lower.rs`) reads what `n` is known to be a
multiple of from its CLIF:
- `iconst`;
- `imul` (product);
- `iadd`/`isub` (gcd);
- `ishl` by a constant;
- `band` with a constant mask (power-of-two parts);
- extends;
- `select` (gcd).

A tier with no multiple of the stride is not emitted:
- Stride over `2k` (32 with SIMD): no tier can run. The plain libc
  call, as LLVM emits it. A `small` site keeps its inline `n == 0` as
  one test.
- Otherwise the lowest tiers go. The tiers below the lowest live one
  become `brif n, libc, done`. If no tier below `k` is live:
  `brif n, libc, done` after the `[k, 2k]` test.

The stride is only a hint. Every size a dropped tier covered still
reaches the libc call, so a wrong stride costs speed and never
correctness. `PLIRON_MEMFAST_STRIDE_FORCE=<s>` (a test probe) claims `s`
at every site. The stanza `memstride` copies every length `0..=200`
(forward and both overlapping directions) under forced strides 2, 3, 4,
8, 12, 16 and 33. By hand I also ran 5, 7, 9, 15, 20, 31, 32, 40 and 64:
the output equals stock's at every stride. The census line
(`PLIRON_TRACE=pliron::memfast=debug`, reporting only) prints each site's
stride.

**Size.** `ctime.py`, pliron bytes, default -> `STRIDE=1`:

| input | default | stride | delta |
|---|---:|---:|---:|
| regex-automata | 667,946 | 656,322 | -11,624 |
| regex-syntax | 256,958 | 254,878 | -2,080 |
| aho-corasick | 155,688 | 154,136 | -1,552 |
| serde-derive | 1,808,496 | 1,807,088 | -1,408 |
| gimli | 51,608 | 50,312 | -1,296 |
| serde-json | 83,052 | 81,868 | -1,184 |
| syn | 700,248 | 699,144 | -1,104 |
| num-bigint | 172,964 | 172,952 | -12 |
| others (6) | | | 0 |
| total | | | **-20,260** |
| SIZ geomean | 1.142 | **1.1357** | |

(This table is the second build, with the `small` zero test. Without
that test: -21,028.)

- The scoping doc estimated -35 KB. The rest was already gone: for
  strides 8-15 the pipeline folds the dead `[4, 7]` and `[1, 3]` tests on
  its own. num-bigint has 46 `small` stride-8 sites and moves by 12
  bytes. What the knob adds is mostly the sites at strides over 32:
  `[State; _]` tables in regex-automata, `BTreeMap` nodes in serde-json.
- The wasm inputs do not change.

**Speed.** The first build sent `n == 0` at a `small` site with stride
over 32 to libc. That cost rust-json +1.5% instructions: zero-length
copies of big elements are common there. The second build fixed that
case. It still made `small` sites with strides 16-32 non-small, so 0 went
to libc there too. The third build keeps the zero test in both cases.
The macOS whole-process counts (`ab.py`, 5 rounds) of the third build:
every program within -0.03%..+0.34%. Those counts moved 0.3-0.5% between
builds with identical code paths (html -0.53% in one run, +0.34% in the
next: `RandomState` and the allocator).

Exact counts (callgrind, `irdiff.py`, aarch64-linux-musl, third build),
default -> `STRIDE=1`:

| program | default | stride | delta |
|---|---:|---:|---:|
| blake3-scalar | 47,020,844 | 47,020,843 | -1 |
| blind-sig | 31,152,475 | 31,101,210 | -51,265 |
| pulldown-cmark | 47,166,435 | 47,166,434 | -1 |
| regex | 45,383,229 | 45,383,537 | +308 |
| rust-compression | 38,649,301 | 38,647,448 | -1,853 |
| rust-html-rewriter | 92,953,595 | 92,933,230 | -20,365 |
| rust-json | 46,204,635 | 46,204,641 | +6 |
| rust-protobuf | 59,882,054 | 59,882,653 | +599 |

- blind-sig is its known run noise. The `ONEEXIT` build below is
  function-for-function identical to the default and reads +51,549.
- Its stride build changes smallvec's `try_grow`/`try_reserve` and
  num-bigint-dig's `from_biguint` (30-50 instructions shorter each).
- The rest is within 0.02%.
- Dead tiers never ran, as the scoping said, so the knob is a size change.

**Kernels.** The native and wasm kernel modules have the same size with
the knob on. ctime reports `kernels` 36,048 and `kernels-wasm` 30,424
either way.

## Item 3: `PLIRON_COUNT_SWAP` costs regex-syntax 2.3%

`53c6bb66` turned on `COUNT_SWAP`: `loopidiom::count` reads an exit test
with the iv on the right (`n > i`) as `i < n`. That was for
`slice::reverse` in ipnsort (`sortw`). It costs regex-syntax 251,246 ->
256,958 bytes (+2.3%) and regex-automata +4,848.

**Where the bytes are.** regex-syntax with `COUNT_SWAP=0` and `=1`,
compared function by function: three functions take all of it.

| function | instructions 0 -> 1 |
|---|---|
| `visit_class_set_item_post` | 1,628 -> 2,450 |
| `class_chars` | 338 -> 857 |
| `visit_class_set_binary_op_post` | 725 -> 996 |

With the swap, loopvec converts seven more loops in regex-syntax: six at
`4xi32` and one at `16xi8` (`str::pattern::is_contained_in`). The six are
not reverses. They are the early-exit equality loop of
`[ClassUnicodeRange] == [ClassUnicodeRange]`: two `char` fields per
element, each compared and exiting on a mismatch, with an index and a
pointer stepping together. rustc writes the exit test `n > i` there too.
Each conversion is about 270 instructions: vector body, dispatch and
scalar remainder. LLVM keeps this loop scalar. `PLIRON_PUNROLL=0` and
`PLIRON_VEC_SHORT=0` do not change those three functions; the size is
loopvec's own output.

So the predicate was too wide in the sense the task asked about. sortw's
reverse has a single live exit. The equality loops have one exit per
field.

**Fix: `PLIRON_COUNT_SWAP_ONEEXIT=1`.** `count` swaps only for a loop
whose other exits are dead ends (panic paths) or never taken.

- regex-syntax rlib `.text` 343,106 (swap) -> 336,522: exactly the
  `COUNT_SWAP=0` size.
- The native kernel object is byte-identical with and without it, so
  sortw, sieve, matmul and the rest keep `53c6bb66`'s code and speed.
- Test `early_exit_loop_with_bound_on_the_left_stays_scalar`
  (`pliron-clif-opt/tests/loopvec_revswap.rs`) is the equality shape.
  loopvec converts it with the swap alone, and the test fails without
  the knob. The reverse tests pass with it.

**Card inputs.** `ctime.py`, pliron bytes, default -> `ONEEXIT=1`:
regex-syntax -6,464 (256,958 -> 250,494, below the 251,246 of
`COUNT_SWAP=0`), serde-derive -192, regex-automata -112, the other 11
identical. SIZ 1.142x -> 1.140x.

**regex-automata keeps most of its +4.8 KB.** `COUNT_SWAP=0` against
`ONEEXIT=1`: 94 functions differ, +1,237 instructions. They are setup
code, about 58 instructions each: `create_cache` of every prefilter
strategy, `create_captures`, `Captures::matches`, drift sort's
`create_run` on `StateID` and drop glue. Each has a single-exit fill or
copy loop that now vectorizes. That is the shape the swap was for. Code
that runs once per regex should be sized for size and not for speed, but
that is a question for a profile (`pgo::size_first`, S2 of the scoping
doc). The loop's shape does not say it.

**Held-out exact counts, `ONEEXIT=1`:** blake3 -10, regex -145,
pulldown -4, compression -5, json +23, protobuf +277, html -8,311. blind-sig
reads +51,549 with code that is function-for-function the same (noise).

## Both on

Flipped in `DEFAULT_ON` after the gate (`harness/gate.py --skip
debuginfo`). On the default std corpus recorded with `STRIDE=1`,
`clif-check report --check` under `PLIRON_VERIFY=full` gives 3,659 ok and
469 inconclusive, with or without `ONEEXIT`, and no failure.

`ctime.py`, 14 pinned inputs, default -> both on:

| input | before | after | delta |
|---|---:|---:|---:|
| regex-automata | 667,946 | 656,594 | -11,352 |
| regex-syntax | 256,958 | 248,414 | -8,544 |
| serde-derive | 1,808,496 | 1,806,896 | -1,600 |
| aho-corasick | 155,688 | 154,152 | -1,536 |
| gimli | 51,608 | 50,312 | -1,296 |
| serde-json | 83,052 | 81,900 | -1,152 |
| syn | 700,248 | 699,144 | -1,104 |
| num-bigint | 172,964 | 172,952 | -12 |
| total | | | **-26,596** |
| SIZ | 1.142 | **1.1337** | rating 90.4 -> 91.0 |

## What is left

- The copy genus still holds most of its 114 KB. From the scoping doc,
  the stride-1 `small` byte copies (443 sites) are a speed bet, and the
  `[16, 32]` diamond at count-0 sites needs a profile (S2).
- regex-automata's vectorized setup loops: sized by speed, run once.
- x64: the stride knob is target-independent, but the x64 card was not
  measured here.
