# 2026-12-16: hashbrown_100k residual attribution + two aarch64 fixture-drift root causes

Queue items after `8c1df86e` (XCRATE_BODY merge). Two of three resolved with
data rather than code: the hashbrown "gap" is instruction-count-only and
diffuse, and both aarch64 fixture failures have named culprits (one fixed,
one documented).

## hashbrown_100k on Windows: the remaining delta is invisible on cycles

proven.md's `hashbrown_100k` row already reads **0.993x cycles** on Windows
(10-trial interleaved, i7-12700K) and **0.988x cycles** on Linux; the residual
is **1.085x retired instructions** — extra instructions that are free at this
IPC. Disassembled both sides of `target-jcc0`/`target-llvm` appbench exes
(`llvm-objdump`, LLVM's own `bench_hashbrown` inlined into a larger fn at
`0x140029c00`, ours standalone at `0x14004cbe0`, 0x478 B).

**Probe loops are at parity.** Both sides: `movdqu` ctrl group, `pcmpeqb`
tag match, `pmovmskb` mask iterated by tzcnt/bsf, `pcmpeqb` all-ones for the
EMPTY test, quadratic group advance. Per-group and per-match counts differ
by 1-2 either way; `bsf` vs `tzcnt` and `pshufd 0x44` vs `0x0` are
equivalent. The "refusals match" hypothesis from the earlier attribution
holds — same algorithm, same shapes.

**`reserve_rehash` (ours 0x760 vs LLVM 0x5af, +433 B static) is also at
parity where it matters.** The in-place path scans the ctrl array
byte-at-a-time on *both* sides — ours `cmp byte,-0x80; je`, LLVM's cleverer
`cmp r8b,[..]; jno` signed-overflow trick for "byte is special". Our +433 B
is cold-path layout (a second unshared copy of the probe/insert skeleton),
and the in-place path is cold in this bench anyway (no deletions -> always
the resize path). The resize path itself is group-scan + `movdqu`
16-byte element moves on both sides. The element `swap` in the displacement
chain is a pair of movdqu copies either way — no `swap_overlap`-specific
win to grab.

Where the +8.5% instruction residual actually sits, per lookup-iteration:

- **Loop-carried outer vars spilled across the inlined probe.** Our
  allocator spends `r14`/`r15` on probe-path scratch (movmsk result, bucket
  index), so the bench loop's `acc` and round counter live in stack slots:
  `mov [rsp+0x28],r14` before each probe + `mov r14,[rsp+0x28]` /
  `mov r15,[rsp+0x30]` per *group* probed. LLVM keeps both in registers the
  whole loop. ~+3-4 instrs/lookup, more on miss-heavy probes. Same class as
  the `search_imp` flag-cache finding (regalloc spill placement, nothing
  legally droppable).
- **Seed-address materialization per iteration.** Ours:
  `movabs r9,0x14069e0f8; mov rsi,[r9]; mul rsi` — the foldhash shared-seed
  static is rematerialized every lookup. LLVM loads the address once into
  `r12` and folds it into `mul qword[r12]`. The `movabs` is pure and
  hoistable; our regalloc remat deliberately re-materializes cheap
  constants at uses to free the register — a remat-weight tradeoff, not a
  missing transform. ~+2/lookup.
- **Unfused mask step.** LLVM's `and ax,r11w` produces both the cleared
  mask and ZF; ours emits `and edi,ebx` (value) plus a redundant
  `test bx,r11w` (flags) — an isel/two-address wart, +1 per non-match step.
- **`black_box` bookkeeping** is identical on both sides (key store to a
  stack slot, `items` reload — LLVM pays it too).

Verdict: **design gap, not surgical.** Nothing individually fixable — the
sum of small regalloc/remat/isel diffs ≈ +8.5% instructions, and the cycle
columns on both Windows and Linux already read parity-or-better, so these
are the "free" instructions class. The one named structural item
(`swap_overlap`/`table`, i.e. `reserve_rehash`) is structurally identical
to LLVM's. If the instruction gap ever costs cycles, the lever is the
loop-carried-spill class already noted for `search_imp`, not a
hashbrown-specific fix.

## `evictspan` drift: `72643e7e` (LOOPROT_ONCE) removed the scenario

Bisected on this host (`clif-check codegen tests/evictspan/clif`,
`PLIRON_RA2_EVICT=1 PLIRON_RA2_EVICT_SPAN=0`):

| commit | date | SPAN=0 result | compiled insts |
|---|---|---|---|
| `a9392db4` (ra2 0.15.4 rebase) | 12-03 | **5 evicted** | 835 |
| `e6d769a9` | 12-08 | **5 evicted** | 840 |
| `df0f2130` | 12-12 | **3 evicted** | 673 |
| `0e57b950` | 12-12 | **3 evicted** | 673 |
| `1f15a325` | 12-12 | **3 evicted** | 673 |
| `72643e7e` merge `swe21/loop-rot-size` | 12-12 | **0 evicted, cold 3** | 493 |
| HEAD (`8c1df86e`) | 12-15 | 0 evicted, cold 3 | 479 |

Root cause: `72643e7e` enabled `PLIRON_LOOPROT_ONCE` (default-on): each
natural loop rotates once and `an.looprot_body` suppresses the
first-iteration-copy cascade in `looprot`/`looprot2`. The cascade had been
manufacturing the fixture's eviction scenario — pre-merge, rotating a loop
header copied its whole first iteration ahead of the residual loop,
producing extra blocks and block-param edges; `Big64x20::mul_pow2`'s merge
edges then evicted five squatters spanning hotter blocks. With single
rotation the merge set shrinks (`tried` 45 -> 20) and the three surviving
candidates die at the **`cold` profitability gate** that precedes the span
veto: `arg_cost` (sum of hot_bonus over the vregs' edges, 90k-966k) far
exceeds `incoming` (474-128k); even `PLIRON_RA2_EVICT_RATIO=0.1` refuses, so
these are genuinely unprofitable evictions — the class the veto exists to
catch. `PLIRON_LOOPROT_ONCE=0` does not restore them (insts 637, still
cold): the cascade path is gone, not gated.

The veto itself still verifies: under default `SPAN` the stats record
`hotspan 3` refusals and 0 evictions. What drifted is only the stanza's
negative control ("with the veto off the fixture still evicts"). Fix needs
a **fixture refresh**: a captured CLIF whose merge-edge squatters are
profitable to evict under `SPAN=0` again (a cold-edge-into-hot-bundle case,
not a hot-span one). No knob can regenerate the scenario.

**Resolved (same day): fixture swapped to brotli's
`BrotliHistogramCombine`.** A scan of the `rcomp` corpus (1223 fns) found
31 fns that still evict under `SPAN=0`; eleven of those have the exact
fixture shape (`on`: 0 evicted + hotspan refusals — decisive by
construction, since `hotspan` is the only SPAN-dependent gate, so every
merge that evicts under `off` must have been refused at `hotspan` under
`on`). Chosen: `BrotliHistogramCombine` — already name-checked by
`t_regionsplit` — on: 0 evicted / 10 hotspan; off: 2 evicted. Corpus-wide
the veto remains busy at HEAD: `off` evicts 123 vregs across 107 merges
vs `on`'s 63/50.

## `slotpromlt` drift: VRP_LATE + NICHE_DISCR ate XBLOCK's traffic — fixed

The stanza requires `PLIRON_RA2_XBLOCK=1` to shrink the fixture vs
`=0` with the overlapping transforms pinned off. On aarch64 it read
1425 -> 1425. Bisect over the Dec 13-15 default-on wave (each knob `=0`
added to `_ra_off`, baseline = XBLOCK=0 instruction count):

- `PLIRON_VRP_LATE=0` alone: baseline 1464 (**-39 instructions of the
  traffic XBLOCK was measured on**)
- `PLIRON_NICHE_DISCR=0` alone: baseline 1461 (-36)
- `PLIRON_IRUNROLL/CLIF_CONSTLOAD/BRTHREAD_PARAM/LICM_EXTLOAD=0` each: 1437
  (-12, shared set — none touches XBLOCK's moves)
- everything else in the wave (srcfwd/sroa/phisimp/inline families, and the
  ra2 knobs `HOLEVICT`/`LOOPTRIM`): no effect

With `VRP_LATE` + `NICHE_DISCR` pinned the fixture is back at the
full-isolation state: XBLOCK 1473 -> 1472 (**-1**), SPILLCSE 1473 -> 1469
(-4). XBLOCK's disjoint contribution on this fixture is nearly exhausted —
the redundant cross-block store-back/reload moves it was written to catch
are now deleted earlier by the optimizer, which is the success the pass was
meant to cause. Fix landed: the two pins added to `_ra_off` with the usual
comment paragraph, and a note that if the margin hits 0 the fixture should
be refreshed rather than pin a third wave. `test.sh --only=slotpromlt`
green on aarch64-apple-darwin.

## `closurehint` drift: `8faea62d` (LOOPENG_LEAF_X64) consumed the delta — fixed

x64-only failure ("source_over closure calls kept on/off=0/0"): with the
hint off the fixture's leaf closure still inlined. On aarch64 the stanza
stayed green throughout — the drift is entirely x64-scoped. Single-knob
bisect over the Dec-14 default-on wave on big-vps (rebuild
`tests/closurehint` with `PLIRON_CLOSURE_HINT=0` + each knob `=0`, count
`reject (score)` remarks for the `source_over` closure calls):

- `PLIRON_INLINE_LOOPENG_LEAF=0` (or its x64 scope
  `PLIRON_INLINE_LOOPENG_LEAF_X64=0`): 3 rejects — delta restored
- every other candidate (`INLINE_LEAN_X64`, `LEAN_DISC`, `SPECREF`,
  `SPECREF_LEAN`, `PARTINLINE_MULTI`, `NN_KOFF`, `UNREACH_PHI_X64`,
  `FASTPATH_X64`, and the whole IR-shrink family pinned together): 0 rejects

Root cause: `8faea62d` enabled `PLIRON_INLINE_LOOPENG_LEAF_X64` (2026-12-14
wave 10): the single-caller rule's looping-engine guard now waives a
*leaf* callee — and this fixture's closure is exactly that shape (no
calls, invoked once per channel by a looping blend stage). The waiver was
written for tiny-skia's lowp pipeline, which this fixture models, so the
fixture was measuring a restriction the wave deliberately lifted; the
measured win was real (Windows tiny_skia_2d 1.084x -> 0.969x). Fix
landed: `PLIRON_INLINE_LOOPENG_LEAF=0` pinned inside the stanza (generic
pin, robust if the waiver's scope widens). Green on x86_64 big-vps and
aarch64-apple-darwin.
