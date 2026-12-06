# 2026-12-06 — parity card re-measurement

A full `harness/parity.py` run completed at backend `57e69a0f`, but it
ran during heavy daytime contention (load roughly 40-155, with unrelated
emulator, browser and other-agent jobs). The run is useful as a noise
stress test, not as a timing scoreboard: native `varint_postcard` came
out 2.988x while `tokenize` came out 0.423x, and wasm `matmul` came out
0.461x. Those wall-time lanes were therefore not used to replace the
quiet 2026-11-16 SPD/CMP values. `bench/history.tsv`'s noisy appended
rows were discarded rather than committed.

The noise-immune or successfully retried measurements were used:

| axis | result | treatment |
|---|---:|---|
| SIZ | **1.514** | card updated; five-input machine-code geomean 1.503 plus wasm module 1.573 (153,223 vs 97,403 B) |
| MEM | **1.519** | card updated; peak RSS is comparatively noise-immune and this is the honest default-pipeline number |
| STK | **1.022** | card updated after `harness/frames.py` retry: 49,968 B vs LLVM 48,880 B over 334 shared regex functions |
| SPD | 0.897 | retained quiet 11-16 measurement; 12-06 wall-time run invalid |
| CMP | 0.930 | retained quiet 11-16 measurement; 12-06 wall-time run invalid |
| COR | 1.000 | retained last clean crates input; no fresh correctness artifacts existed in this worktree |

The resulting mixed-date card is **97 overall**: SPD 108, CMP 105, MEM
70, SIZ 70, STK 98, COR 100.

Two honesty caveats matter for interpretation:

1. The memory levers landed today (`PLIRON_IRCOMPACT` and
   `PLIRON_CONSTINTER`) are opt-in, so MEM 1.519 is the correct default
   card even though the combined opt-in measurement was 1.412.
2. The new size lever `PLIRON_XCGU_HOME_DATA` is opt-in, so its regex
   win (362,012 -> 349,820 B) is not in SIZ 1.514. It needs counter-based
   runtime no-loss evidence before a default flip.

The wasm module improvement is real default-pipeline movement: 178.4 KiB
class measurements in November are now 149 KiB against LLVM's 95 KiB
(module ratio 1.57, down from the old card's 1.83). This reflects the
wasm caps and related size work, not the opt-in xcgu-data lever.

## Raw measurements

`target/parity/summary.md` has the full raw run. ctime's per-input
noise-immune rows were:

| input | MEM ratio | SIZ ratio |
|---|---:|---:|
| kernels | 1.391 | 1.906 |
| kernels-wasm object | 1.418 | 1.499 |
| regex-syntax | 1.628 | 1.610 |
| regex-wasm object | 1.759 | 1.539 |
| syn | 1.431 | 1.083 |

The first `frames.py` attempt was SIGTERMed under memory pressure; the
retry succeeded and is the STK input above.

## Quiet follow-up

One-shot Orca automation `5aac0e5c-4428-4e59-85b6-449c61f0f7ab`
(`plperf quiet parity and xcgu-data measurement`) is scheduled for
2026-12-07 04:00 America/New_York. It first measures
`PLIRON_XCGU_HOME_DATA=1` with the counter-based placement harness, then
reruns the full parity card only if the machine is actually quiet, with
instructions not to publish noisy timing numbers.
