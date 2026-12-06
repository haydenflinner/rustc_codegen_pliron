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

The next lever is therefore span-pool compaction at the stage-A/stage-B
boundary: preserve every live span's contents and order, rewrite only
pool offsets, and drop orphaned entries. This should be representation
only — `Value` identity is `(defining entity, uid)` rather than pool
position, and use identity is the independent `use_uid` — but it needs a
validated implementation and byte-identical corpus evidence before it
can land. An attempted implementation in this lane could not even be
compiled to completion while earlyoom was killing release `rustc` jobs,
so it was reverted rather than landed unvalidated.

Longer-term structural levers, in order:

1. compact or otherwise collect the flat span pools (above);
2. compact the slot arenas or make vacant slots cheap (hard: `Ptr` keys
   are embedded throughout the IR and side tables);
3. represent constants without one orphan `UndefOp` per constant value
   (hard: `Value` currently requires an operation or block definition);
4. reduce post-inline op count; constants as separate ops are part of
   the 1.29M-vs-LLVM's ~160k-instruction disparity already noted in the
   October memory notes.
