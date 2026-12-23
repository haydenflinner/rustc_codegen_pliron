# Size vs speed: what the tradeoff actually looks like

Written 2026-12-22, after the round that closed the SIZ axis (rating 95,
floor analysis in `history/2026-12-22-siz-closing.md`). This is the
synthesis of what two weeks of measurement taught about how generated-code
size and generated-code speed trade against each other in this codebase —
which "tradeoffs" are real, which are measurement artifacts, and which are
not tradeoffs at all. Read it before accepting or rejecting an
optimization on size grounds, or vice versa.

## The headline lessons

### 1. Most of the size excess is deliberate purchases, not ignorance

At the close of the size round, 53% of the remaining byte excess over LLVM
on the genus crates is optimizations whose speed benefit was measured when
they went in: memcpy inline tiers (26%), pass copies — unrolling, jump
threading, unswitching, taildup, bounds-check versioning (18%), loop/entry
alignment padding (12%), warm-call inlining (5%). The pure waste was found
and taken (MergeFunctions, MOVEHINT, EDGESINK, ARGREMAT, the leaf copy
helper: about −111 KB on the genus crates in one day). What remains as
unclaimed waste is about 6.5 KB across four crates — 3.5% of the excess.

Practical consequence: "pliron is bigger than LLVM" is no longer a bug
list, it is a menu. Shrinking further means deciding which measured speed
to sell, not finding more waste.

### 2. Speed bytes are often load-bearing in non-obvious places

The copies look redundant in a byte census and are not:

- jumpthread's copies are worth the entire wasm speed margin: geomean
  0.895 with, 0.999 without — yet the same copies *shrink* serde-json's
  native code, because threading can delete paths rather than duplicate
  them. The same pass is a size cost in one crate and a size win in
  another.
- punroll's unrolled copies buy real kernel speed (contains_rng, iterw,
  matmul), but half its byte cost lived in dragon float-formatting code
  that no benchmark times. `PUNROLL_FNMAX_WASM=800` kept every timed
  kernel's speed and dropped the cold bytes: the tradeoff evaporated once
  it was measured per-function instead of globally.
- `EPIMERGE=2` (more aggressive epilogue merging) was correctly rejected:
  smaller, but a real rust-protobuf varint regression. `EPIMERGE=5` was
  free. The difference between the two settings is exactly the difference
  between merging hot and cold tails.

### 3. Removing waste is not a tradeoff — it is aligned

A large fraction of the round's wins made the code smaller *and* faster at
the same time, because the bytes were pure waste with a speed cost too:

| change | size | speed |
|---|---|---|
| MOVEHINT (regalloc copy hints) | −10.5 KB | pulldown −0.57%, nothing worse |
| EDGESINK (sink duplicate edge-move groups) | part of −35.7 KB | costs +1.01% on hashbrown when *disabled* on x64 |
| ARGREMAT (rematerialize instead of copying) | part of −35.7 KB | serde_json −0.44% on x64 |
| WDCE (dead wasm values computed into locals) | −1.6 KB real modules | neutral-to-better |
| MergeFunctions | −53 KB | zero by construction |

Rule of thumb: before treating bytes as a tradeoff, check whether they are
waste. Waste bytes almost always cost speed as well — copies execute,
padding inflates loops, dead values occupy registers. The true tradeoff
frontier is what is left after the waste is gone, and it is smaller than
it first appears.

### 4. The frontier is measured, not assumed — and it has knees

The memcpy expansion frontier is the model example. Measured per tier:

- `MEMFAST_BARE`, `STRIDE`, `LEAF`: free bytes, no speed cost — taken.
- Compact tiers outside loops: cost 0.1–0.8% executed instructions on
  json/protobuf/pulldown/html — real purchases, kept deliberately.
- The `OUTLINE` helper: ~21 instructions per call (json +7.2%) — too fat
  to use, correctly dead.
- The B5 leaf-helper rewrite: ~2 instructions per call — the floor, worth
  −3.5 KB for flat hot-path cost.

The frontier has knees — points where bytes drop sharply for negligible
speed. They are never where intuition puts them (intuition said the B5
helper would be worth 45 KB; reality was 3.5 KB because constant-size
copies are already 1–2 move pairs). Measure the frontier per genus;
do not extrapolate.

### 5. Narrow predicates beat global tradeoffs

Repeatedly, a global knob that traded size for speed was replaced by a
narrower predicate that captured the speed without the bytes:

- `COUNT_SWAP` (the reverse-vectorization enabler) cost regex-syntax +2.3%
  size because loopvec converted early-exit equality loops it fired in.
  `COUNT_SWAP_ONEEXIT` narrowed the predicate; regex-syntax's bytes came
  back while sortw kept its −30% instructions.
- `PUNROLL_FNMAX_WASM=800` (above) — the speed lived in small hot
  functions, the bytes in large cold ones; a size cap separated them.
- `WBRIF=lean` instead of `=exit`/off: the byte-positive shapes kept, the
  byte-negative shapes excluded.

- `INLINE_CAPSAVE` (2026-12-23) is the counterexample in callee terms: the
  drop glue it inlines is one shape (8 to 11 ops, one warm call, cost 27
  against t = 23) in tokio, where it wins, and in csv and regex, where it
  loses. The predicate lives in the *site*: whether it knows the dropped
  value's variant. It stays opt-in until that predicate exists
  (`history/2026-12-23-paeth-ehcatch.md` §3).

When a measurement says "this optimization trades X for Y," the next
question is always: *in which functions does it pay, and can a predicate
name them?* The answer is yes surprisingly often — the cost and the
benefit rarely live in the same code shape.

### 6. Placement noise impersonates tradeoffs

`FNALIGN_LOOPONLY` (entry alignment only where a loop needs it) saves
25 KB and measures *mixed*: compression −1.0%, json +1.7%, with the sign
flipping across link orders. That is not a tradeoff — it is placement
noise wearing a tradeoff's clothes. A change that only moves code (and
alignment changes are the purest kind) cannot be judged by timing one
binary per side. The verdict protocol:

- native: `harness/placement.py` — placement-controlled copies; a delta is
  real only when each side's median is outside the other's range, and the
  non-`nop` instruction delta corroborates it;
- wasm: `run.mjs --perturb=8` and even-count medians averaging the middle
  two (a bimodal pad sensitivity made a phantom +9.7% regression out of
  thin air once — the "regression" was the median picking the upper mode);
- exact instruction counts first: if the instruction delta is zero, any
  cycle delta is placement or alignment mechanics, not work removal.

### 7. Tradeoffs are platform-specific

Every one of these turned out different on x86-64 than aarch64:

- `VEC_LOADFWD`: tuned on aarch64, actively harmful on x64 (tiny_skia
  1.24x → 0.867x instructions when disabled there). Now off on x64.
- `MEMFAST_BARE`: free on aarch64, mixed on x64 (toml +0.34%). Now off
  on x86-64.
- `EDGESINK`: a size win on aarch64, a *bigger* win on x64 — x64's
  variable-length encoding makes moves cheap in bytes but the speed
  effect dominates.
- aarch64's uniform 4-byte encoding means every wasted instruction is 4
  bytes; x64 can encode a mov in 2. The same codegen quality issue has a
  different *size* signature per target even when the speed signature is
  identical.

A tradeoff measured on one target is a hypothesis about the other, not a
fact. The knob audit pattern (sweep the default-on set per platform with
exact counts) exists for this; use it when porting a default.

### 8. Alignment is a speed purchase, priced in bytes, per target

Loop alignment pads are 12% of the excess. They are not waste — but they
are not always speed either. On M-series aarch64, loop entry alignment
interacts with the uop-cache and branch predictor in ways that are
visible in exact counts; on x64 the padding interacts with the uop cache
lines differently. `ALIGN_JMPFT` (stop padding loop headers that an
in-loop block falls into) fixes real standalone-layout losses and stays
opt-in because it measured mixed. Alignment decisions are microarchitectural
purchases: measure them as speed items, not as byte waste.

## The decision protocol

When an optimization changes both size and speed, in order:

1. **Is the size change waste?** If yes, take it regardless of speed —
   waste bytes almost always cost speed too. (§3)
2. **Measure the frontier, per genus** — exact instructions *and* cycles
   *and* bytes, interleaved, with placement controls. Never decide on
   wall time or one binary per side. (§4, §6)
3. **Look for the narrow predicate** before accepting a global trade —
   the cost and benefit usually live in different code shapes. (§5)
4. **Check both targets** if the change is target-independent code. (§7)
5. If a genuine tradeoff remains: **speed wins by default** in this
   operation unless the byte saving is large and the speed cost small and
   cold. Document the Pareto point either way — the genus table in
   `history/2026-12-22-siz-closing.md` is the format.
6. Whatever the outcome, write it down with numbers. A documented
   tradeoff is a decision; an undocumented one is a future regression
   report.

## The current position (2026-12-22)

- SIZ rating 95, floor analysis: 96 is unreachable without selling
  measured speed or a structural inliner/regalloc project. The axis is
  *closed* — the remaining excess is a menu of priced purchases.
- wasm module size: bench 1.029x, real modules 1.157x — the real-module
  excess decomposes into speed-buying copies plus a small join-layout
  residual that is speed-exposed CFG surgery, scoped and rejected.
- The speed purchases are paying: native kernels 0.872x instructions /
  0.788x cycles vs LLVM; wasm 0.892x. In aggregate, pliron buys 20–28%
  speed for 7% bytes — and 53% of those bytes are individually
  justified purchases. That is the tradeoff, stated exactly.
