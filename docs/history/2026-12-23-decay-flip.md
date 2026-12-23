# 2026-12-23: worker-arena decay 100 ms + per-job purge, default on

Owner's decision (task_00d4cd76b7dc): compile time is our worst axis
against LLVM (1.48x CPU) and peak RSS our better one (1.17x). Trading
some RSS for fewer page faults is correct. The flip covers both
platforms, with no platform split. If macOS rg RSS rose past +13%, report
instead of splitting.

## What changed

`DEFAULT_ON` gains `PLIRON_JEARENA_EPOCH`, and `DEFAULT_VALUES` gains
`PLIRON_JEARENA_DECAY=100` (it was 0).

The backend's worker arenas (`pliron-cfg/src/jearena.rs`) used to purge
freed pages at once. With decay 0, every table of 32 KiB or more went
back to the kernel when it was dropped, and the next table of that size
faulted its pages in again (`docs/history/2026-12-23-table-reuse.md`).

Now:
- the arenas keep freed pages for 100 ms;
- `purge_epoch` purges the calling thread's arena after each function job
  (`lower::run_job`) and after each CGU-pool stage job.

Pages are therefore reused within a job, and what a job leaves behind is
returned before the next job starts.

Off switch: `PLIRON_JEARENA_EPOCH=0 PLIRON_JEARENA_DECAY=0` is the old
setting. `PLIRON_JEDECAY` (the main-thread arenas, decay 0 since
2026-12-21) is unchanged.

## Why the combination

ripgrep's whole tree (`harness/popctime.py`, 3 runs each, median):

| setting | macOS RSS | Linux RSS |
|---|---|---|
| default (decay 0) | 623 MiB | 628 MiB |
| decay 100 alone | 742 MiB (+19%) | 649 MiB (+3.4%) |
| per-job purge alone (decay -1) | 658 MiB (+5.6%) | 685 MiB (+9%) |
| both (taken) | 644 MiB (+3.4%) | 648 to 654 MiB (+3 to 4%) |

Decay 100 alone keeps whatever accumulates between purges on macOS. The
purge alone, with decay -1, never returns pages within a long job. The
combination bounds both.

## Measured cost and gain

### Linux x86-64, popular roster

These are 9 whole crate trees, `popctime.py --runs 3`, medians, default
against the flip (`dec4`). Instructions and faults are exact; CPU is not
(a dsa sweep shared the host).

| crate | insn:u | insn:k | minor faults | peak RSS |
|---|---|---|---|---|
| ripgrep | -0.0% | -40.6% (40.9G -> 24.3G) | -48.1% (6.54M -> 3.39M) | +2.8% (625 MiB) |
| image | -0.1% | -42.4% (77.6G -> 44.7G) | -49.1% (13.2M -> 6.7M) | +2.5% (856 MiB) |
| tokio | -0.1% | -20.2% | -25.0% | +1.8% |
| csv | -0.0% | -13.2% | -14.9% | +0.2% |
| sha2 | -0.0% | -12.6% | -16.3% | -4.5% |
| httparse | -0.1% | -8.2% | -11.5% | +0.1% |
| rayon | +0.1% | -8.1% | -11.0% | -0.3% |
| zstd | +0.0% | -7.8% | -1.2% | +0.2% |
| blake3 | +0.0% | -7.2% | -9.9% | -0.1% |
| **geomean** | **-0.0%** | **-19.0%** | **-22.7%** | **+0.3%** |

- `.text` is identical in all 9 crates.
- CPU time is noise here. Our raw CPU geomean is -12.7%, but stock's CPU
  also fell between the two halves of the run (the host's load changed).
  Normalised to stock it is +0.9%.
- The exact gain is in the kernel: ripgrep's tree spends 16.6G fewer
  kernel instructions, about 2.4% of all its instructions. That is page
  zeroing and fault handling, which cost more per instruction than user
  code.

### Linux x86-64, polars

Full tree, two runs per setting.

| | insn:u | insn:k | minor faults | peak RSS |
|---|---|---|---|---|
| default, run 1 | 5630.1G | 279.15G | 46.56M | 3734 MiB |
| default, run 2 | 5629.1G | 281.28G | 46.52M | 3425 MiB |
| flip, run 1 | 5626.4G | 171.74G | 25.22M | 3421 MiB |
| flip, run 2 | 5626.1G | 171.74G | 25.36M | 3676 MiB |

insn:k is -38% and faults -46%.

- Peak RSS spans 3421 to 3734 MiB across the four runs, both settings
  included, so polars RSS shows no effect outside the noise.
- CPU is not comparable: stock CPU across the four windows was 659 s,
  846 s, 815 s and 814 s.
- `.text` was 72701442 bytes in every run but flip run 1 (72701438); see
  "Output" below.

### macOS aarch64, popular roster

`popctime.py --runs 2`, default against the flip. There are no hardware
counters on this host. This side is the RSS check.

| | ripgrep | geomean (9) |
|---|---|---|
| peak RSS | 614 -> 663 MiB (+8.0%) | +1.4% |

- ripgrep's +8.0% is under the +13% line, so there is no platform split.
- Against stock, the RSS geomean goes from 1.117x to 1.134x.
- The other crates are within ±2%; image is -0.4%.
- CPU normalised to stock is -3.4% (noisy; local jobs shared the
  machine).
- `.text` is identical in all 9 crates.

### Other measurements

- **rg alone.** Earlier rg-only A/B runs (macOS, quiet machine) measured
  CPU at 83.2 s against stock's 48.0 s with decay 0. The probes ranked
  decay 100 at 81.8 s and the purge alone at 83.4 s, inside the noise. A
  CPU gain is not claimed; the faults and kernel instructions above are
  what was measured.
- **Gate.** Passed with the flip in the tree (183 jobs, 386 s).

## Output

This change only moves jemalloc pages. Placement never reaches output
(docs/determinism.md R6).
- The roster's `.text` is byte-identical on both platforms.
- polars' `.text` was 72701442 in four of five full-tree builds (three
  default, plus flip run 2) and 4 bytes shorter in flip run 1.
- The per-rlib `.text` of flip run 2 equals that of the last default
  build, crate for crate. So the 4 bytes are a rare nondeterminism, not
  the knob.
- That run's per-crate sizes were not kept, so the crate is not known. It
  is left open for docs/determinism.md work: one miss in five polars
  builds.
