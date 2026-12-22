# wasm module size: where our extra bytes come from (2026-12-21)

The wasm bench module (`bench/wasm`, `harness/v8/variant.sh`) at
`71888ec4`: **ours 109,434 B, LLVM 98,561 B (1.110x)**. This note breaks
the gap down. No one had done that before. Scripts are under "Tools" at the
end.

## Sections

| section | LLVM | ours | delta |
|---|---:|---:|---:|
| Code | 77,535 | 86,025 | **+8,490** |
| Data | 8,871 | 10,510 | +1,639 |
| `name` | 11,218 | 11,987 | +769 |
| Type (27 / 32 types) | 191 | 244 | +53 |
| Global (1 / 5) | 9 | 41 | +32 |
| Elem, empty Import, producers/target_features | | | ~+0 |

LLVM's module was not run through `wasm-opt`. Its `call`, `global.get/set`
and `i32.const` relocations are 5-byte padded LEBs. That costs LLVM about
3.4 KB in our favour (`call` -2,209 B, `i32.const` -769, `global.*` -636),
so the code gap with relocation padding removed is nearer +11.9 KB.

## Data (+1,639): mostly a property of the measurement (variant.sh only)

Our side builds std with `-Zbuild-std`. LLVM's module links the
precompiled std. So every panic `Location` in our module holds the local
path: `/Users/wow/.rustup/toolchains/nightly-2026-12-19-aarch64-apple-darwin/lib/rustlib/src/rust/library/...`
and `/Users/wow/.cargo/registry/...`. LLVM's holds
`/rustc/<hash>/library/...` and `/cargo/registry/<hash>/...`.

- String bytes: 3,966 against 2,893 (+1,073).
- Zero runs of at least 8 bytes: 1,169 against 807 (+362). These are padding
  and zero-initialized statics.

A user who builds with the precompiled std would not see this. Passing
`--remap-path-prefix` in the build-std leg would close most of it. That is
a change to how we measure, not to codegen.

## Code (+8,490) by op

`wasm-objdump -d`. Each op is counted with its immediates.

| op | LLVM ops | ours | bytes delta |
|---|---:|---:|---:|
| `local.get` | 9,537 | 11,921 | +4,768 |
| `local.set` | 2,271 | 3,679 | +2,816 |
| `br` | 460 | 1,307 | +1,694 |
| `block` | 1,182 | 1,907 | +1,450 |
| `end` | 1,596 | 2,324 | +728 |
| `br_if` | 1,363 | 1,639 | +552 |
| `i32.wrap_i64` | 84 | 318 | +234 |
| `i32.and` | 482 | 678 | +196 |
| `call` (relocation padding, inlining) | 487 | 330 | -2,209 |
| `i32.const` | 4,822 | 4,751 | -769 |

So **locals account for +7.6 KB and structured control flow for +4.4 KB**.
Everything else nets out roughly even.

Where the extra locals come from:

- **Copies.** `local.get a; local.set b`: 579 on our side, 191 in LLVM's
  (+1.55 KB). These are edge transfers that `PLIRON_WCOAL_EDGE` could not
  coalesce because the two locals interfere. The usual shape is a rotated
  loop whose exit path still reads the parameter's old value after the
  latch computed the new one:
  `local.tee 18 (= p17 + 4); ..; br_if exit; local.get 18 ..; local.set 17; br 0`.
- **Stacked parallel moves.** `local.set; local.set`: 786 on our side,
  0 in LLVM's. This is the compact form of a block-parameter transfer
  (every argument pushed, then every parameter set), plus multi-value call
  results. It is a symptom of the extra transfers, not a waste in itself.
- `local.set` directly before a `br`: 1,009 on our side, 311 in LLVM's.

Where the extra control flow comes from (`brs.py`):

| branch kind | LLVM | ours |
|---|---:|---:|
| `br` to a `loop` (unconditional back edge) | 46 | 310 |
| `br_if` to a `loop` (conditional back edge) | 222 | 3 |
| `br` to a `block` | 413 | 891 |
| `br`/`br_if` to a block whose `end` is directly followed by a `br` | 0 | 127 |
| `br`/`br_if` to a block whose `end` is directly followed by an `end` | 19 | 197 |
| `br` that falls through to its own target | 0 | 9 |

LLVM closes a loop with `br_if 0`: the latch updates the loop registers
and branches back on the condition. Our latch is a CLIF `brif` that passes
the new values as edge arguments. Waffle emits the arguments on their own
edge, so every back edge becomes `br_if <exit>; <moves>; br 0`. That is one
extra `br`, usually a `block`/`end`, and the moves.

## Code by function family

Names are normalized for crate hashes (`fsz.py`, `grp.py`). Inlining
differs between the two sides, so single rows are noisy. Families are not.

| family | LLVM | ours | delta |
|---|---:|---:|---:|
| flt2dec (dragon, grisu, bignum) | 17,503 | 23,129 | **+5,626** |
| `slice::sort` | 4,214 | 5,877 | +1,663 |
| `core::fmt` | 8,570 | 10,175 | +1,605 |
| wasmbench kernels | 20,518 | 21,715 | +1,197 |
| hashbrown | 3,100 | 3,544 | +444 |
| `core::str` | 875 | 1,275 | +400 |
| alloc shims | 1,351 | 1,586 | +235 |
| dlmalloc | 7,970 | 8,143 | +173 |
| panic | 1,765 | 1,475 | -290 |
| compiler_builtins | 9,110 | 7,107 | -2,003 |

Largest like-for-like rows:

- `Big32x40::mul_digits`: 817 against 2,138 (+1,321). It has 14 `i64.mul`
  against 2, because `punroll` group-unrolled the inner limb loop. It also
  has `i64.load32_u` + `wrap_i64` pairs, `& 255` cleanups on bools, and
  moves into the return local before `br 9`.
- `dragon::format_exact`: +1,185. LLVM keeps `mul_pow2` (578) out of line.
- `dragon::format_shortest`: +789. Count the inlined `div_rem_upto_16`
  (+864) with it.
- `grisu::format_shortest_opt`: +645.
- `small_sort_network`: +1,130.

## What the pipeline's duplication passes cost

Each row is the whole module with one knob turned off.
`PLIRON_STEPCACHE=0 PLIRON_MEMCACHE=0` was set for every row (see
"Measurement trap" below).

| knob | module | delta |
|---|---:|---:|
| default | 109,434 | |
| `PLIRON_JUMPTHREAD=0` | 104,697 | -4,737 |
| `PLIRON_PUNROLL=0` | 105,648 | -3,786 |
| `PLIRON_PEEL=0` | 107,828 | -1,606 |
| `PLIRON_PUNROLL_COUNTED_WASM=0` | 107,847 | -1,587 |
| `PLIRON_UNROLL=0` | 108,026 | -1,408 |
| `PLIRON_UNSWITCH=0` | 108,106 | -1,328 |
| `PLIRON_WASM_INLINE=0` | 109,052 | -382 |
| `PLIRON_BUNROLL=0`, `PLIRON_MERGETHREAD=0`, `PLIRON_PUNROLL_SEARCH=0` | 109,434 | 0 |
| `PLIRON_BRTHREAD=0` | 109,467 | +33 |
| `PLIRON_UNROLL2=0` | 109,536 | +102 |
| `PLIRON_TAILDUP=0` | 109,696 | +262 |
| `PLIRON_PUNROLL_KEXIT_WASM=0` | 110,077 | +643 |
| `PLIRON_WASM_DIV64=0` | 110,163 | +729 |
| `PLIRON_WCOAL=0` | 111,304 | +1,870 |
| `PLIRON_LOOPROT=0` | 113,401 | +3,967 |
| `PLIRON_INLINE_ONCE_WASM=0` | 115,504 | +6,070 |
| `PLIRON_WASM_PEEP=0` | 125,898 | +16,464 |

`JUMPTHREAD=0` and `JUMPTHREAD=0 PUNROLL=0` produce the same module, so
with the threader off `punroll` changes nothing here. Per function,
`JUMPTHREAD` adds most to these:

| function | bytes added | note |
|---|---:|---|
| `nbody::advance` | +1,019 | kernel |
| `mul_digits` | +753 | |
| dlmalloc `sys_alloc` | +626 | cold: runs once per heap growth |
| `format_shortest` | +482 | |
| strwork closure | +463 | kernel |
| `k_iterw` | +433 | kernel |
| `matmul` | +244 | kernel |
| `k_sortw` | +230 | kernel |
| `rem_pio2_large` | +209 | cold |

Most of these are hot kernel code paid for speed. `sys_alloc` and
`rem_pio2_large` are not.

## Item 2: `PLIRON_WASM_DIV64`

`=0` gives 110,163 B and the default gives 109,434 B, so the knob **saves
729 B**. The module has five `i64.div_u` with it and one without. Each
division it keeps replaces a magic multiply that expands to about 60 ops.
It is also faster (strwork +8.2% -> +2.3% against LLVM), so it is a win on
both counts.

### Measurement trap (fixed in `ab0cbc47` and `985e8351`)

The first sweep reported `DIV64=0` and `PUNROLL_COUNTED_WASM=0` as
byte-identical to the default. The step cache keys an entry on the
`PLIRON_*` reads made while it was computed. Three kinds of read escaped
that:

- `PLIRON_WASM_DIV64` was read once in `run_pipeline`, outside the window.
  It is now read inside `divconst` and `egraph`.
- Knobs memoized in a `LazyLock`/`OnceLock` (55 of them, `COUNTED_WASM`
  among them) recorded their read only in the first window of a process.
  They are `pliron_cfg::EnvMemo` now, which records again once per window.
- Knobs vendored Cranelift reads with `std::env` inside a step (egraph
  rules, elaborator, `Context`) never reached `pliron_cfg`. They are listed
  in `stepcache::VENDOR_KNOBS` and recorded as one fingerprint per window.

`pliron-clif-opt/tests/stepcache_knobs.rs` lints both lists. With the
default caches, `COUNTED_WASM=0` now gives 107,847 B, `DIV64=0` 110,163 B
and `ELABKEEP=0` 109,467 B, the same as with the caches off. The sweep
above was run with the caches off.

## Fix 1: value-level edge-copy coalescing (`PLIRON_WCOAL_VAL`)

Waffle's `coalesce_edge_copies` (`PLIRON_WCOAL_EDGE`) joins the local of
a block parameter and the local of an argument passed to it when the two
locals do not interfere. `PLIRON_WASM_COALSTATS=<file>` now also counts
why a pair is refused. For the bench build (all crates, `std` included)
the counts were:

| | pairs |
|---|---:|
| edge transfers between different locals | 13,131 |
| locals interfere: parameter's old value read after the argument (lost copy) | 162 |
| locals interfere through other values packed into them | 3,100 |
| locals interfere, argument defined outside the predecessor | 8,486 |

The linear-range freelist puts many values in one local, and interference
between locals is the union of theirs. `VInter` records, during the same
backward liveness walk, which values overlap each value on such an edge.
A pair whose locals conflict is then joined by moving one value into the
other's local, or both into a fresh local, when no value overlapping it
sits there. After that, 5,886 values moved. 1,227 pairs stay apart because
the two values overlap each other (a real conflict).

- Bench module: 109,434 -> 108,190 B with the first form, 108,023 B with
  fresh locals.
- `get; set` copies: 579 -> 415 (LLVM 191). Stacked parallel moves:
  74 -> 35 groups.
- `tests/wasm/real.sh --wasm-only`: 178,493 -> 175,574 B. Run-time
  geomean 1.187 -> 1.176 against LLVM, no mismatches.
- Kernels: geomean within noise. hashmap reads +0.4% -> +1.8% against
  LLVM, repeatably. Its closure got 64 B smaller and its probe loop lost
  two copies. TurboFan's machine code for it is the same length
  (1,110 lines, 226 -> 223 stack references), and the tick profile spreads
  the same way. I read it as placement and log it as accepted.
- The dsa whole-program check could not run: dsa's HEAD does not resolve
  (`mimas-jit` has no `async-compile` feature) during the user's workspace
  refactor.

Default on since the same day (`PLIRON_WCOAL_VAL=0` off). The flip
commit (`3969b391`) had a bug: a pair could need a fresh local for a value
already moved to one, and the type lookup indexed the new local before it
existed. The backend panicked on `std::path::Path::normalize_lexically` and
two `rustc_demangle` printers. pliron-wasm turns a backend failure into a
trap stub, and no test called those functions, so the gate stayed green.
The fix is in the next commit. With it, `PLIRON_WASM_STUB_FATAL=1` is set by
the wasm test scripts, and a seeded random-CFG test in
`vendor/waffle/tests/wcoal_edge.rs` fails without the fix.

Module sizes in this note come from `harness/v8/variant.sh`. Until this
commit it did not pass bench/wasm/run.sh's `--remap-path-prefix` for std
sources, so its modules carried the long local paths: about 700 B of the
data gap above. With the remap the default module is **107,379 B
(1.089x LLVM)**, and 109,519 B with `WASM_DIV64=0 WCOAL_VAL=0`. Tests:
`vendor/waffle/tests/wcoal_edge.rs` `value_level_coalescing_keeps_semantics`.

## What is left

At `ad4ec614`, with the remap, the module is 107,379 B (code 84,614 B).
Ops still differ by +7.2 KB:

| op | LLVM | ours | delta |
|---|---:|---:|---:|
| `local.get` | 19,074 B | 23,252 B | +4,178 B |
| `local.set` | 4,542 B | 6,768 B | +2,226 B |
| `br` | 920 B | 2,520 B | +1,600 B |
| `block` | 2,364 B | 3,720 B | +1,356 B |

`local.get` is 26.0% of LLVM's ops and 26.7% of ours. The locals excess
mostly scales with our 19% more ops (43,588 against 36,705, from the
duplication passes and inlining), not with a stack-machine idiom gap
(hypothesis b). The part that does not scale is edge transfers: 415
`get; set` copies against 191.

- 1,227 transfers where the argument and parameter really overlap,
  mostly a loop parameter still read after the next value is computed.
  LLVM shares the same problem in principle.
- Back edges: LLVM closes 222 loops with `br_if 0` and we close 3.
  Ours are `br_if <exit>; <moves>; br 0`. Hoisting the moves above the
  test when the parameters are dead on the exit path would save about
  2 bytes per back edge (~600 B).
- Branches to a block whose `end` is directly followed by another `end`
  or a `br`: 324. Retargeting them lets more blocks be elided, about 2 B
  each.
- Duplication passes cost size in cold code: `JUMPTHREAD` adds 626 B to
  dlmalloc's `sys_alloc`, which runs once per heap growth. Without a
  profile there is no coldness signal to gate on.
- `tests/wasm/real.sh` modules are 1.24x LLVM's (175,574 against 141,321),
  a wider gap than the bench module. Not yet decomposed.

## Tools

The scripts are in this session's scratchpad. Each is about 30 lines and
easy to rewrite:

- `fsz.py A B`: per-function body size diff, names normalized for crate hashes.
- `grp.py`: the same diff rolled up by family.
- `ophist.py`: op byte histogram diff.
- `copies.py`: copy and parallel-move patterns.
- `brs.py`: branch target classes.
- `data.py`: data segment strings and zero runs.
