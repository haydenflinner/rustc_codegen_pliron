# 2026-12-22: wasm op count by genus (real.sh), and `PUNROLL_FNMAX_WASM`

Two parts: the punroll decision the size note left open
(`2026-12-22-wasm-size-pure-wins.md` §3), then where real.sh's op-count
excess over LLVM comes from. Bytes per op are already below LLVM's (1.90 vs
2.01); the gap is op volume.

## 1. `PLIRON_PUNROLL_FNMAX_WASM=800` (default on)

`FNMAX=800` was Pareto on wasm: bench `-1,495 B` (only dragon's
`format_shortest`/`format_exact` and `do_count_chars` change), every timed
kernel and every real.sh workload unchanged. The knob was target-wide, so
native was measured before adopting it:

| held-out (callgrind, 2 placement copies) | non-nop delta | verdict |
|---|---:|---|
| rust-compression | +0.567% (+219k) | **real loss** (spread 4k) |
| rust-html-rewriter | -0.011% | noise |
| pulldown-cmark | -0.007% | noise |
| regex | +0.007% | noise |
| blind-sig | -0.006% | noise |
| rust-json | +0.001% | noise |
| blake3-scalar, rust-protobuf | binaries identical | |

So it is wasm only: `PLIRON_PUNROLL_FNMAX_WASM=N` is read on wasm when
`PLIRON_PUNROLL_FNMAX` is unset (`punroll::run`), default `800`
(`DEFAULT_VALUES`), `=0` off. Native code is byte-identical (the knob is
not read there). `gate.py --full` with the knob on: passed, 162 jobs.

- wasm bench module `104,543 -> 103,048 B` (`1.061x -> 1.046x` LLVM's
  98,561 B).
- real.sh `169,352 -> 166,723 B` (`1.198x -> 1.180x`). Geomean over three
  interleaved rounds: 1.174/1.187/1.172 against 1.168/1.195/1.182 before,
  0 mismatches.

Rejected, as the size note measured: `FNMAX=400` (real matmul 1.14x ->
1.42x) and `PUNROLL_MAX=1` (loses timed kernels).

## 2. Genus table

real.sh at the new default: pliron 166,723 B, 62,515 code ops, 229
functions; LLVM 141,321 B, 48,732 ops, 203 functions. Excess **+13,783 ops
(+28.3%)**. Method: the size ablations below (each a real.sh build with one
knob changed), and a composite. With every loop/path duplicator off
(`PUNROLL, JUMPTHREAD, UNSWITCH, PEEL, UNROLL =0`) plus
`INLINE_WASM_LEAF=0`, the excess falls to +6,769 ops. In that residual,
LLVM-matching *work* ops (consts, arithmetic) are at parity, and what
remains is local and control traffic. Tools: scratch scripts
(`genus.py`/`ops.py`/`locs.py`/`shapes.py`, op classes from `wasm-objdump
-d`).

| genus | ops | share | what |
|---|---:|---:|---|
| A. code copies (loop + path duplication) | 3,998 | 29% | the five duplicators off together. Alone: jumpthread 2,608, punroll 2,201 (after `FNMAX_WASM`), unswitch 918, peel 522, unroll 368; taildup, bunroll, unroll2 ~0 |
| B. inliner beyond LLVM | 3,016 | 22% | `INLINE_WASM_LEAF` on top of A (2,650 alone), `Big32x40::mul_pow2` alone 2,003 of it |
| C. expansion shapes / narrow-type churn | 704 | 5% | residual ext/wrap +291, compute +329, const +84 (magic-multiply divisions, `& 255`/`& 65535` masks, i64<->i32) |
| D. backend structure (locals, control, frames) | 6,199 | 45% | residual locals +3,994, control +1,649, memory +468, globals +88 |
| other | -134 | -1% | select/drop -157 (we select less), call +21, fconv +2 |

LLVM's count includes its own unrolling, threading and inlining, so A and
B are what *our* duplication adds, not the difference from LLVM's
duplication. A's passes also have speed value (below).

### A. Code copies

| knob `=0` (real.sh) | bytes | ops | locals | control | const | compute |
|---|---:|---:|---:|---:|---:|---:|
| default | 166,723 | 62,515 | | | | |
| PUNROLL | -4,073 | -2,201 | -914 | -282 | -289 | -464 |
| JUMPTHREAD | -4,611 | -2,608 | -796 | -113 | -628 | -975 |
| all five | -7,239 | -3,998 | -1,498 | -232 | -754 | -1,225 |
| UNSWITCH ¹ | -1,761 | -918 | -364 | -167 | -121 | -172 |
| PEEL ¹ | -900 | -522 | -103 | -41 | -104 | -161 |
| UNROLL ¹ | -750 | -368 | -140 | +37 | -80 | -113 |
| LOOPROT ¹ | +9,547 | +5,131 | | | | |

¹ measured against the pre-flip default (169,352 B), where PUNROLL was
-3,673 ops; the other rows do not involve the flip.

`LOOPROT` shrinks the module (rotation saves the header test's copy).
Jump threading is the largest single duplicator, and it is not a size
target as a whole. Wasm bench `--perturb=4`, `JUMPTHREAD=0` against the
default (bench module 103,048 -> 99,546 B):

- hmget -5.0% -> +13.9% vs LLVM
- iterw -22.0% -> -6.6%
- contains_rng +0.6% -> +10.9%
- chars_mixed +1.2% -> +9.1%

The full table is in §4.

### B. Inliner

The wasm inliner is not the native-tuned model. Its rules are wasm's own,
tuned for bench speed:

- `small` mode with a flat `WASM_LIMIT=512` raw ops (native 320 plus
  bonuses)
- the `WASM_HOT=3` loop-callsite bonus
- `INLINE_ONCE_WASM=3`
- `INLINE_WASM_LEAF` (no-warm-call callees up to 320 ops, at most 3 callers)
- `V8CAP`, `RECX_WASM`, `DROPLIM_WASM`

Ablations (real.sh, pre-flip default):

| knob | bytes | ops | fns |
|---|---:|---:|---:|
| default | 169,352 | 63,987 | 229 |
| `PLIRON_INLINE=320` | +1,169 | +489 | 230 |
| `PLIRON_INLINE=256` | +3,807 | +1,803 | 232 |
| `PLIRON_INLINE=128` | +7,592 | +2,081 | 260 |
| `PLIRON_INLINE=64` | +1,528 | -2,446 | 280 |
| `INLINE_HOT=1` (no loop bonus) | +15,305 | +9,879 | 203 |
| `INLINE_ONCE_WASM=0` | +4,558 | +175 | 253 |
| `INLINE_WASM_LEAF=0` | **-2,652** | **-2,530** | 248 |
| `INLINE_TWOPASS=0`, `INLINE_LEANCOST=0` | 0 | 0 | |
| `WASM_INLINE=0` (waffle's inliner) | +194 | -937 | 244 |

Inlining less makes the module *bigger* almost everywhere: a call costs
its own bytes plus the callee's shadow-stack frame, and an inlined body
folds against its site. At limit 64 the code ops drop by 2,446 but 51 more
functions (headers, locals, name section) make the file larger.

The one rule that costs size is `WASM_LEAF`. It was taken on purpose for
strwork (`+11.8% -> +6.5%`, `+2,836 B` on bench,
`2026-12-21-wasm-strwork-leaf-and-final-gate.md`).

Pricing single callees with the new measurement probe
`PLIRON_INLINE_NOPROBE=<substr,..>` (never inline a matching callee):

| kept out of line | bytes | ops |
|---|---:|---:|
| `Big32x40::mul_pow2` (dragon, 14 LLVM call sites) | **-3,587** | **-2,003** |
| `DecimalSeq::{right,left}_shift` | -794 | -502 |
| `lemire::compute_float`, `parse_long_mantissa` | -466 | -330 |
| `smallsort::sort8_stable` | -4 | -2 |
| `dlmalloc::unlink_chunk` | +38 | +83 |
| `str::count::do_count_chars` | +216 | +92 |

**Calibration of the cost unit.** The inliner counts raw IR ops after
inlining (`PLIRON_INLINE_SIZELOG`, joined with the final wasm per function,
229 of 229 matched):

| unit | final wasm ops per unit (aggregate) | per function, median (p10..p90) | r with wasm ops |
|---|---:|---:|---:|
| raw IR op | 0.73 | 0.89 (0.25..1.90) | 0.736 |
| `lean_cost` op | 1.75 | 1.79 (0.65..3.50) | **0.891** |

By size band, raw functions under 20 ops come out at 1.59 wasm ops per raw
op and larger ones at 0.60 to 0.85. Raw ops are a loose proxy for wasm
size. Lean ops track it much better (slot traffic, markers and address
arithmetic mostly vanish in the backend). On the speed side, V8 inlines a
wasm callee up to 500 body bytes itself (about 115 lean ops, `V8CAP`'s
calibration). So for small callees, our inlining is partly a size
decision, and V8 would re-make the speed decision anyway. The data says the
present model is not over-inlining for size in general. The miscalibration
shows where a no-warm-call leaf with many sites gets copied whole
(`mul_pow2`: 159 raw ops, 14 sites). A lean-op, sites-weighted growth
estimate (copies × lean size against the call's cost) would have priced
it.

### C. Expansion shapes

Ablations hardly move:

- `DIVCONST=0`: -34 ops
- `WASM_SMALLCOPY=0`: +2
- `MEMFAST=0`, `LOOPIDIOM=0`, `LOOPVEC=0`, `WASM_MASKELIM=0`: 0
- `DEMANDED=0`: +503 (demanded bits *removes* ops)

Static shape counts (LLVM vs pliron, whole module):

| shape | LLVM | pliron |
|---|---:|---:|
| magic-multiply division (`extend; const; i64.mul`) | 2 | 35 |
| div/rem ops | 57 | 45 |
| `i64 >> 32; wrap` (mulhi) | 12 | 65 |
| `const 255/65535; i32.and` | 115 | 309 |
| `i32.wrap_i64` | 92 | 375 |
| `i64.extend_i32_u` | 105 | 186 |
| `i32.extend8_s/16_s` | 19 | 71 |
| `memory.copy`, `memory.fill` | 55, 24 | 51, 32 |

The i32 magic divisions do not come from the `divconst` step. The egraph
makes them: `arithmetic.isle`'s `apply_div_const_magic_u32/s32` rules are
unconditional, and only the i64 ones are gated (`pliron_div64_magic_ok`,
`WASM_DIV64`). V8 strength-reduces `i32.div_u` by a constant itself.

### D. Backend structure (the residual, 45%)

With A and B off, locals are 0.98 per work op against LLVM's 0.85, and
control 0.37 against 0.32.

`local.set`/`tee` by the op that produced the value (residual build vs
LLVM):

| producer | LLVM | pliron | excess |
|---|---:|---:|---:|
| `set` of a computed value | 1,293 | 2,316 | +1,023 |
| `set` of a load | 307 | 791 | +484 |
| edge moves (`get; set`) | 334 | 516 | +182 |
| call results (`set`+`tee`) | 139 | 332 | +193 |
| `tee` of a const | 0 | 90 | +90 |
| `tee` of a select | 312 | 89 | -223 |

Locals defined once and read once (a value that could have stayed on the
stack): 324 -> 588 ops. Most of the excess is values that waffle's
stackify leaves in a local where LLVM's `RegStackify` moves the def down to
its use.

Control, residual vs LLVM:

| op | LLVM | pliron | note |
|---|---:|---:|---|
| `else` | 0 | 641 | every `if` has an `else`; 66 are empty, 95 `if`s have an empty then-arm (in the default build: 65 and 108) |
| `br` | 589 | 863 | 828 directly before an `end` |
| `return` | 84 | 250 | |
| `end` | 2,181 | 2,639 | |
| `block` | 1,629 | 1,408 | |
| `br_if` | 1,985 | 1,639 | |

Peephole-sized items found on the way, in the default build:

- `x; i32.const 0; i32.ne; if|br_if`, which needs no compare: 119 sites,
  about 240 ops.
- Empty `else` arms (65) and empty then-arms (108): one op each.

Memory +468 and globals +88 are frame traffic: more functions with
shadow-stack frames (248 vs 203 functions in the residual build) and slot
loads/stores.

## 3. Candidate targets (for picking; none taken here)

1. `mul_pow2` out of line (or the `WASM_LEAF` waiver priced by sites ×
   lean size). Real.sh -3,587 B. Bench module 103,048 -> 99,288 B (-3,760
   B, which would make it 1.007x LLVM's), but strwork goes from +2.3% to
   +8.0% against LLVM (`--perturb=8`, ranges [0.4..8.9] and [6.0..14.1]).
   A trade, not a pure win: the target is a form of the waiver that keeps
   strwork's hot site and drops the cold ones.
2. Stackify: single-use values left in locals, and sets of computed values
   and loads. This is the largest genus (D), and a waffle change.
3. Structured-control peepholes: empty `else`/then arms, the `!= 0` before
   `if`/`br_if`, and `br` before `end`. Small, certain wins.
4. i32 division by a constant kept as `i32.div_u` on wasm (the egraph rule,
   as `WASM_DIV64` did for i64): 33 sites, about 150 ops. Time the
   `% 10` loops.
5. The remaining duplicators (unswitch 918, peel 522, unroll 368 ops) per
   function size, as `FNMAX_WASM` did for punroll. Jump threading only with
   a size gate that keeps hmget, iterw, contains_rng and chars_mixed.

## 4. Bench timing, `JUMPTHREAD=0`

(`node bench/wasm/run.mjs LLVM default JUMPTHREAD=0 --perturb=4`)

    kernel              LLVM    pliron   change     extra   change
    chars_alpha      3.232ms   2.874ms   -11.8% [-11.9%..-10.8%]   2.870ms   -11.8% [-13.9%..-11.5%]
    chars_ascii      1.041ms   1.036ms    -0.5% [-2.4%..-0.4%]   1.036ms    -0.7% [-2.5%..-0.5%]
    chars_mixed     12.763ms  13.186ms     1.2% [-0.6%..5.8%]  14.205ms     9.1% [7.5%..13.8%]
    contains_rng     3.500ms   3.518ms     0.6% [0.1%..0.9%]   3.888ms    10.9% [10.7%..11.0%]
    eqbug            0.098ms   0.089ms    -9.4% [-10.5%..-8.7%]   0.089ms    -9.3% [-9.6%..-7.9%]
    fib              6.755ms   6.255ms    -7.3% [-7.7%..95.9%]   6.289ms    -7.2% [-7.8%..95.9%]
    hashmap         47.121ms  48.114ms     1.8% [1.4%..2.5%]  48.242ms     2.1% [1.8%..2.5%]
    hmget            8.220ms   7.816ms    -5.0% [-5.2%..-4.1%]   9.363ms    13.9% [13.3%..14.1%]
    iterw           48.453ms  37.742ms   -22.0% [-22.7%..-21.6%]  44.974ms    -6.6% [-14.4%..-5.8%]
    matmul          22.361ms  10.702ms   -52.4% [-53.1%..-52.3%]  16.488ms   -26.2% [-26.8%..-26.1%]
    nbody           61.227ms  61.876ms     1.2% [0.9%..2.0%]  82.242ms    34.4% [34.3%..36.2%]
    parse_only     274.968ms 285.538ms     3.5% [-0.4%..6.0%] 330.175ms    19.4% [15.7%..22.6%]
    sieve           10.195ms   8.900ms   -12.4% [-12.6%..-11.9%]  11.429ms    12.9% [11.8%..16.3%]
    sortw            4.611ms   4.549ms    -1.3% [-3.0%..-1.0%]   4.666ms     0.2% [-0.3%..1.4%]
    strwork         12.439ms  12.912ms     3.6% [0.4%..7.9%]  13.082ms     5.0% [0.8%..11.1%]
    tokenize         5.577ms   3.761ms   -32.7% [-33.2%..-32.2%]   4.059ms   -27.5% [-27.7%..-26.8%]
    geomean pliron/llvm = 0.895   geomean extra/llvm = 0.999 (16 kernels)

Geomean 0.895 -> 0.999 with : the 3.5 KB of bench module it
adds is load-bearing (nbody +33 points, matmul +26, parse_only +16).
