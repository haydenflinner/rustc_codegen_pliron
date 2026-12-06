# 2026-12-06 — compile-memory attribution

Fresh `harness/ctime.py --runs 3` on main `a2bfdb5e` (release dylib,
median peak RSS by `wait4`):

| input | LLVM | pliron | ratio |
|---|---:|---:|---:|
| kernels | 150.3 MiB | 209.1 MiB | 1.391 |
| kernels-wasm | 129.1 | 183.0 | 1.418 |
| regex-syntax | 282.9 | 460.4 | 1.628 |
| regex-wasm | 253.7 | 446.2 | 1.759 |
| syn | 592.2 | 847.2 | 1.431 |

Geomean 1.519 (the older card cell is 1.454). The worst inputs are the
wasm regex build and native regex-syntax; syn is the largest absolute
gap, about 255 MiB over LLVM.

## Where syn's peak lives

A `PLIRON_MEM_MARK=1` syn compile peaks at 837-850 MiB. rustc has about
193 MiB resident when the first CGU is defined. At publish, the 16 CGU
`Context`s' big containers total 637 MiB summed over the whole compile
(16-61 MiB each, largest cgu.01 61 MiB). They are not all simultaneous:
a coarse publish-to-done upper bound peaks at 321 MiB, and the real
number is lower because `LOWERFREE` releases each context before the fn
pipeline drains. The process peak is a second-wave overlap: cgu.04,
cgu.09, cgu.10, cgu.11 and cgu.05 publish within about 100 ms while
earlier CGUs' stage-B/CLIF work is still live. Thus the dominant term is
still parallel live IR inventory, not the xfacts tables.

The fact tables are small on this input: per-CGU `copy-key-bytes` are
4-76 KiB (hundreds of KiB in aggregate). The in-process pipeline cache
is also not the gap: `PLIRON_MEMCACHE=0` did not lower peak RSS (syn
870 vs 838 MiB in a one-run A/B; regex-syntax 464 vs 453, regex-wasm
448 either way). Its retained outputs are smaller than the recomputation
transients it avoids, at least on these inputs.

Throttle probes (one run each, so wall times are only directional):

| variant | regex-syntax | regex-wasm | syn |
|---|---:|---:|---:|
| default | 452.6 MiB | 448.1 | 838.2 |
| `PLIRON_CGU_INFLIGHT=4` | 395.7 | 411.8 | 641.9 |
| `PLIRON_CGU_INFLIGHT=6` | 442.2 | 442.9 | 795.0 |
| `PLIRON_CGU_ACAP=4` | 420.8 | 445.9 | 766.2 |
| `PLIRON_CGU_ACAP=6` | 455.7 | 416.4 | 834.3 |
| `PLIRON_CGU_MEMCAP=700` | 455.7 | 446.9 | 836.3 |

`INFLIGHT=4` is the only large win (-196 MiB on syn), but it serializes
enough work that syn wall rose sharply in the same probe (4.27 -> 6.14
s; noisy but too large to ignore). `INFLIGHT=6` buys only ~43 MiB.
`MEMCAP=700` is a no-op because its predictor still admits roughly the
same eight-CGU inventory; a lower cap is just an adaptive spelling of
the hard throttle. A stage-B-first queue probe (`PLIRON_CGU_BFIRST`,
not landed) also did not reduce memory (syn 858 vs 838), because ready
stage-B jobs already start promptly; the overlap is capacity, not queue
starvation.

## The reducible inside-the-Context term

`PLIRON_IR_HIST` on syn shows two separate operation populations:

| phase | ops in bodies | arena ops | floating |
|---|---:|---:|---:|
| pre-inline | 456,934 | 784,318 | 327,384 |
| post-inline | 960,857 | 1,288,241 | 327,384 |
| final | 567,458 | 968,533 | 401,075 |

The constant pre/post-inline floating population is the orphan `UndefOp`
result used for every `ConstVal` placeholder. It is a real memory cost
(one operation plus its result and dense side entries per constant),
but not the whole story. The arena capacity is much larger than even
the live arena count: for example cgu.10 at publish reports 23 MiB of
operation slots for 63,118 live arena operations, while only 37,329 ops
are in function bodies. The flat span pools show the same shape (cgu.10
has 201,506 operand-pool entries). Operand/result/successor/block-arg
spans are append-only: every rewrite appends a new span and orphans the
old entries, and erased ops never return their pool entries. This is
the largest reducible representation cost inside a CGU short of reducing
op count itself.

## Span-pool compaction result (`PLIRON_IRCOMPACT=1`, opt-in)

The boundary compactor landed as an opt-in memory-layout probe. It sorts
each Context's live spans by old pool offset, moves their entries to the
front of a fresh pool without changing contents or relative order, and
rewrites only span offsets. Empty spans are the subtle case: they own no
entries but can carry a stale nonzero offset, so they must still be
rewritten to any in-bounds offset without disturbing the scan over
non-empty spans. `pliron-ir-opt/tests/ircompact.rs` covers operand-span
orphans, a nonzero-offset empty block-argument span, byte-identical
printing, slice bounds, and idempotence.

Correctness evidence on syn: a release compile with the knob completes,
and the emitted `libsyn.rlib` is byte-identical to the default compile
(SHA-256 `ee13c465…c4d7`, text bytes 1,088,420 in both). The first real
compile did ICE before the empty-span fix — exactly the validation this
surgery needed. The gate is green both normally and with
`PLIRON_IRCOMPACT=1` exported, and the new `test.sh ircompact`
stanza compiles tests/std at eight CGUs, checks the
compactor ran, and compares every object byte-for-byte against the
default build.

The pool garbage is enormous. Summed over syn's 16 CGUs at publish:

| pool | entries before | entries after | dropped |
|---|---:|---:|---:|
| operands | 2,849,951 | 735,569 | 2,114,382 |
| results | 1,705,662 | 727,047 | 978,615 |
| successors | 495,548 | 148,722 | 346,826 |
| block args | 281,160 | 23,221 | 257,939 |

That is 3.70M orphaned entries out of 5.33M, about 69%. Per large CGU
this is roughly 12-15 MiB of dirty pool memory (for example cgu.10's
operand+result+block-arg pools go from about 14 MiB to about 3 MiB by
the capacity accounting). The operation/block slot arenas, use slots,
and dense side tables are untouched and now dominate the remaining
Context memory.

Five alternating release-compile runs of syn (median; output hash was
identical in every pair checked):

| variant | peak RSS | wall |
|---|---:|---:|
| default | 853.0 MiB | 3.07 s |
| `PLIRON_IRCOMPACT=1` | 826.3 MiB | 3.21 s |

So the validated median win is 26.7 MiB (3.1% of process peak, about a
tenth of syn's 255 MiB gap to LLVM), with a possible small wall cost
(0.15 s median, but timing noise is large). This is not enough evidence
for a default flip. It stays opt-in.

The ceiling is structural: several single-run footprints reach their
maximum during stage-A itself (`sroa`/`xfacts`, before the boundary
compaction can run), so compacting at the boundary mostly helps parked
and stage-B overlap rather than the stage-A high-water mark. Moving
compaction earlier would miss spans orphaned by later passes and still
would not compact the much larger operation/block slot arenas. The next
real memory lever is therefore not more copies of this compactor; it is
either preventing span garbage at rewrite time or attacking slot-arena
high water.

## Constant interning result (`PLIRON_CONSTINTER=1`, opt-in)

Quick reconnaissance chose constants over slot-arena compaction. At
publish every one of syn's 378,480 `State::consts` entries was an
unlinked `UndefOp` shell, but there were only 27,764 distinct
`(type, ConstVal)` keys: 350,716 shells, 92.7%, were duplicates. The
slot arenas' raw capacity is not a clean dirty-memory measure because
`reserve_ir` deliberately leaves untouched virtual capacity; the live
floating constant shells were the proven resident term. (Arena vacancy
still matters, but it needs a measurement that distinguishes high-water
slots from never-touched reservation.)

The opt-in interner hashes `(type, ConstVal)` and reuses an identical
live undef shell after comparing the full payload, so hash collisions
are only probes. It is representation sharing, not a rewrite of any
use. On syn the constant census falls from 378,480 shells (27,764
unique) to 28,964 (27,730 unique); the live operation count falls by
exactly the 349,516 shells removed, 968,533 -> 619,017 (-36.1%). The
small remaining duplicate population comes from paths that copy or
annotate constants outside the central constructor.

Five alternating release-compile runs of syn:

| variant | median peak RSS | median wall | output |
|---|---:|---:|---|
| default | 853.7 MiB | 3.89 s | SHA-256 `ee13c465…c4d7`, text 1,088,420 B |
| `PLIRON_CONSTINTER=1` | 767.9 MiB | 3.66 s | SHA-256 `95d7c4db…c4d7`, text 1,087,748 B |

The median memory win is 85.8 MiB, 10.1% of process peak and about a
third of syn's gap to LLVM. The wall improvement is directional only
under daytime machine noise. Output is deterministic but not
byte-identical: sharing constant operand identity changes what
downstream optimization can see, and in this measurement removes 672
text bytes. Correctness evidence is therefore end-to-end rather than
byte identity: the unit test covers same/different type and payload
sharing, `test.sh constinter` compares the optimized tests/std program's
output, the ordinary gate is green at 155 jobs, and the same 155-job
gate is green with `PLIRON_CONSTINTER=1` exported through every leg.
Runtime no-loss evidence has not been measured yet, so the knob stays
opt-in. The quiet-machine runtime measurement for `PLIRON_IRCOMPACT`,
`PLIRON_CONSTINTER`, and both together is queued as Orca automation
`2e032318-ba82-4a76-af99-57274b21f389` for 2026-12-07 01:00 EST.

At publish 19,902 of the 28,964 interned shells have no IR or
global/aggregate use (18,980 distinct constants). Sweeping them is not
by itself a memory lever: erasing an op only vacates a slotmap slot and
orphans its result-pool entry, while the arena and pool high-water
storage remains. That dead-unique residue becomes profitable only after
slot/pool compaction or a representation that never gives constants an
operation shell.

## Dead shells and slot arenas: bounded negative

The next two remainder items were measured rather than implemented.
After interning, syn's whole compile has 19,902 unused constant shells
at publish (18,980 distinct constants). Even charging several hundred
bytes per shell for the inline operation slot, result node, use/def
metadata and side-table entry, perfect early erasure is only a
single-digit MiB ceiling across all of syn's CGUs. Erasing them at the
stage-A/B boundary does not release even that: slotmap storage is
high-water storage and the result pools are append-only. Erasing earlier
can help only when later operations reuse the vacated slots, while much
of the dead-constant population is produced after the post-inline high
water. A sweep is therefore complexity and debug-info escape analysis
for a noise-level memory return; it was rejected.

Slot-arena compaction is the large term but is not a bounded local
compactor. Moving a live operation down into a vacant slot changes its
`Ptr<Operation>`; because every result `Value` embeds that defining
operation pointer, the move changes value identities too. Those keys are
stored throughout the IR use lists, operands, constants (including
nested aggregates), function/global records, debug notes, profile tables
and the pass `State` side tables. A correct compactor would need a
global operation-and-value remap with no missed owner, or a redesign in
which `Value` uses a stable id independent of the operation slot. It
also cannot reduce the stage-A high-water peak when placed at the
boundary; it would only shrink parked CGUs. That is a representation
design project, not a memory-lane patch.

## Combined-lever ctime geomean

A fresh three-run `harness/ctime.py` with `PLIRON_IRCOMPACT=1` and
`PLIRON_CONSTINTER=1` measured all five inputs at rev `70ae36b1bc`.
Peak RSS is the median child `wait4` peak; daytime wall times were noisy
and are not evidence here.

| input | LLVM peak | combined peak | RSS ratio | prior ratio |
|---|---:|---:|---:|---:|
| kernels | 152.5 MiB | 197.0 MiB | 1.291 | 1.391 |
| kernels-wasm | 128.9 MiB | 171.2 MiB | 1.328 | 1.418 |
| regex-syntax | 284.6 MiB | 452.3 MiB | 1.589 | 1.628 |
| regex-wasm | 253.8 MiB | 410.7 MiB | 1.618 | 1.759 |
| syn | 595.0 MiB | 758.4 MiB | 1.275 | 1.431 |
| **geomean** |  |  | **1.412** | **1.519** |

Thus the two opt-in representation levers close about 0.106 of the
1.519 memory geomean ratio, with syn's absolute gap to LLVM down to
163 MiB in this measurement. They remain opt-in until the queued runtime
no-loss measurement completes.

Longer-term structural levers, in order:

1. make span rewrites reuse storage or collect spans incrementally, so
   the garbage is never created (harder than boundary compaction but
   without its copy cost or too-late placement);
2. compact the slot arenas or make vacant slots cheap (hard: `Ptr` keys
   are embedded throughout the IR and side tables);
3. represent constants without one `UndefOp` per distinct constant
   value (hard: `Value` currently requires an operation or block
   definition; sweeping dead unique shells alone is the bounded negative
   above);
4. reduce post-inline op count; constants as separate ops are part of
   the 1.29M-vs-LLVM's ~160k-instruction disparity already noted in the
   October memory notes.
