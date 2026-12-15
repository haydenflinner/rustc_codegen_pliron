# x86-64 parity card refresh — 2026-12-15

`harness/parity.py` on `big-vps` at `0f0d4624` (the EMITCSE wave
merge). First x86-64 card since 12-09 (`1c21e5bf`).

**Overall 93** (12-09: 92): SPD **111** (`0.856`: native `0.818`,
wasm `0.896`), CMP **75** (`1.409`), MEM **63** (`1.679`), SIZ **86**
(`1.214`), STK **98** (`1.025`, 335 shared fns), COR **100** (carried
from the 12-09 `crates.py` 20/20).

## Load caveat

The run shared the host with two other lanes' builds (load 13–26,
peaking above 25). Wall-clock lanes are suspect in both directions:

- native `sortw` `1.979`, `tokenize` `2.197`, `strwork` `1.662` vs
  `chars_*` `0.42–0.60`, `iterw` `0.423`, `matmul` `0.613` — a spread
  too wide to attribute to the week's work alone.
- CMP `1.272 -> 1.409` is wall-time and ran under the same builds.
- Firm lanes: SIZ (byte counts) and STK (frame bytes). MEM (peak RSS)
  is near-firm: `syn` RSS `935 vs 412 MB` (`2.27x`) is a real-looking
  regression against the 12-09 `747 MB` read.

## What the firm axes say

- **SIZ `1.506 -> 1.214` (70 -> 86)** — the biggest x86-64 movement
  this week. Native 3-input machine-code geomean `1.186`; `syn` is now
  `0.843x` LLVM's bytes (smaller than LLVM); wasm bench module
  `1.28` (122 KiB vs 95 KiB), down from `1.58`. Consistent with the
  week's size work (inline/emit cleanups) on top of REPART.
- **STK `1.079 -> 1.025` (94 -> 98)** — essentially at parity;
  worst offenders are regex-syntax `hir` visitors (`~800 B` vs
  `~230-550 B` LLVM).
- **MEM `1.544 -> 1.679` (69 -> 63)** — `syn` peak RSS `2.27x` LLVM is
  the driver and worth a look on a quiet host.

## Native kernel table (load-suspect)

| kernel | pliron/LLVM | | kernel | pliron/LLVM |
|---|---|---|---|---|
| arrayvec | 0.722 | | matmul | 0.613 |
| chars_alpha | 0.442 | | nbody | 1.057 |
| chars_ascii | 0.493 | | parse_only | 1.099 |
| chars_mixed | 0.598 | | sieve | 1.054 |
| contains_rng | 0.420 | | sortw | 1.979 |
| eqbug | 0.426 | | strwork | 1.662 |
| fib | 0.908 | | tokenize | 2.197 |
| hashmap | 0.703 | | varint | 1.228 |
| hmget | 0.701 | | varint_postcard | 1.040 |
| iterw | 0.423 | | | |

geomean `0.818`. A quiet-host rerun of the wall lanes is the honest
next measurement; the `varint_postcard` series was visibly bimodal
(`4.0` vs `5.3 ms` epochs) under load.

Full data: `target/parity/summary.{md,json}` on big-vps `/tmp/ecm`
(scratch worktree; gone on reboot — numbers preserved here).
