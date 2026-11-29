# 2026-11-29: `ivsr::pick` once-cost noise window

`PLIRON_NOUNWIND2=1` converted two proven-nounwind hot-loop `try_call`s in
brotli's `BrotliCreateHqZopfliBackwardReferences` into plain calls. The CFG
merge was legal, but compression regressed +969,564 exact instructions, all
but 1,929 of it in that function. The hot-loop trip count did not change; the
loop stopped carrying the 20-byte `ZopfliNode` pointer IV and recomputed the
scaled address instead.

`PLIRON_IVSR=1` restored the loop and recovered -956,113 exact, so the IR
conversion was exonerated: the late cost-based IVSR choice rejected the same
rewrite in the converted shape. Tracing the real musl build gave

```text
cost [922.6768416329323, 366.59843017300955]
  -> [922.9598412881169, 366.8814298281941]  take false
```

Both numbers grow by exactly 0.283: the frequency-weighted loop component
(`total - once`) is unchanged and the whole rejection is a fractional
once-per-call cost. The static frequency model has no trip counts, and
aarch64's `madd` hides the structural address-reduction win in its weighted
instruction count; the measured loop is about 8 instructions per iteration
better when the rewrite is taken.

`ivsr::pick` therefore now has a second acceptance window
(`PLIRON_IVSR_COSTNOISE`, default 0.5 instructions/call): when the weighted
loop component is no worse, a once-cost increase below the noise floor does
not reject the rewrite. The normal total/once rule is unchanged, and the
window is deliberately too small for the shapes the once guard was added for
(the HistogramPair compaction case grows once-cost by +1.7). `=0` restores
the strict decision. Regression coverage:
`pliron-clif-opt/tests/ivsr.rs::cost_take_accepts_subinstruction_noise`.

Exact counts with the fixed gate and `PLIRON_NOUNWIND2=1`:

| program | before | fixed |
|---|---:|---:|
| rust-compression | 40,745,135 | **39,789,488** |
| blake3-scalar | 47,034,737 | **47,034,737** |

Compression's unfixed regression is recovered down to +13,917 over the
nounwind-off base (39,775,571); the blake3 win is exactly preserved.

Selected exact collateral of the cost-noise gate itself, nounwind off
(`COSTNOISE=0` -> default):

| program | strict | noise window | delta |
|---|---:|---:|---:|
| blind-sig | 31,228,199 | 31,220,979 | **-7,220** |
| rust-protobuf | 62,626,949 | 62,626,566 | **-383** |
| rust-json | 46,449,281 | 46,449,176 | **-105** |
| rust-html-rewriter | 91,308,297 | 91,308,355 | +58 |

The html movement is distributed single-digit changes in load/store/cbranch/
other and is at the noise floor; the gate is a net win elsewhere.

Flip-shaped exact portfolio (strict/no-NOUNWIND2 -> fixed gate+NOUNWIND2;
compression and blake use the same strict base measurements above):

| program | base exact | flip exact | delta |
|---|---:|---:|---:|
| blake3-scalar | 47,352,578 | 47,034,737 | **-317,841** |
| blind-sig | 31,228,199 | 31,057,060 | **-171,139** |
| rust-html-rewriter | 91,308,297 | 91,280,779 | **-27,518** |
| rust-compression | 39,775,571 | 39,789,488 | +13,917 |
| rust-protobuf | 62,626,949 | 62,627,238 | +289 |
| regex | 44,455,500 | 44,455,571 | +71 |
| rust-json | 46,449,281 | 46,449,340 | +59 |
| pulldown-cmark | 45,993,213 | 45,993,229 | +16 |

The remaining compression cost is 1.4% of the original regression; the small
positive movements elsewhere are at placement/exact-count noise scale, while
the blake3, blind-sig and html wins are substantial.
