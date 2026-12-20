# 2026-12-19: Enable `PLIRON_MTHELP=1` by Default (Post-Zigzag Evaluation)

Follow-up to [`2026-12-19-cgupool-zigzag-ordinals.md`](2026-12-19-cgupool-zigzag-ordinals.md) (`662fece0`). Now that `PLIRON_CGU_INFLIGHT=8` / `PLIRON_CGU_ACAP=8` actually bind, `PLIRON_MTHELP=1` lets the main thread drain one runnable pool unit in `cgupool::submit()` (`help_once_main`) instead of blocking idle in `cv_wait`.

## Verdict: **Flipped ON in `DEFAULT_ON`** (`PLIRON_MTHELP=0` off switch)

- **Byte-identity**: `big-vps` `syn` (`mt0` vs `mt1`): **16/16 `.rcgu.o` identical**; macOS `ctime-v2` `SIZ` **1.128x** identical.
- **macOS (`aarch64-apple-darwin`)**: `ctime-v2` `MEM` drops **`1.194x → 1.155x` (`−3.3%`, `+2.4` pts)** (`v1`: **`1.176x → 1.143x`**), every single raw `pliron` compile time improves, and `syn` beats stock LLVM on both axes (**`0.96x` RSS, `0.90x` wall**).
- **`big-vps` (`x86_64-unknown-linux-gnu`)**: with default `PLIRON_STEPCACHE=1` warm, mean wall across 6 crates improves **`−2.3%`** (`regex-automata −7.5%`, `aho-corasick −4.5%`, `regex-syntax −1.3%`) at flat RSS (`+0.33%` mean; `regex-automata −14.3 MiB`).

## macOS Post-Zigzag `ctime-v2` (8 inputs, `662fece0`, interleaved med/3)

| Input | `MTHELP=0` LLVM / pliron | `MTHELP=0` ratio / RSS / size | `MTHELP=1` LLVM / pliron | `MTHELP=1` ratio / RSS / size |
|---|---:|---:|---:|---:|
| `kernels` | `293 / 377 ms` | `1.29x / 1.22x / 1.28x` | `288 / 358 ms` | `1.24x / 1.18x / 1.28x` |
| `kernels-wasm` | `409 / 295 ms` | `0.72x / 1.21x / 1.18x` | `411 / 280 ms` | `0.68x / 1.16x / 1.18x` |
| `regex-syntax` | `996 / 873 ms` | `0.88x / 1.36x / 1.21x` | `1022 / 855 ms` | `0.84x / 1.28x / 1.21x` |
| `regex-wasm` | `1904 / 1408 ms` | `0.74x / 1.16x / 1.18x` | `1867 / 1350 ms` | `0.72x / 1.16x / 1.18x` |
| `syn` | `5904* / 3648 ms` | `0.62x* / 0.96x / 0.75x` | `2259 / 2024 ms` | **`0.90x / 0.96x / 0.75x`** |
| `aho-corasick` | `855 / 919 ms` | `1.08x / 1.36x / 1.34x` | `627 / 577 ms` | **`0.92x / 1.28x / 1.34x`** |
| `regex-automata` | `1922 / 2536 ms` | `1.32x / 1.30x / 1.38x` | `1858 / 2430 ms` | `1.31x / 1.22x / 1.38x` |
| `gimli` | `885 / 866 ms` | `0.98x / 1.04x / 0.88x` | `866 / 854 ms` | `0.99x / 1.04x / 0.88x` |
| **geomean `v2`** | — | `CMP 0.920x* / MEM 1.194x / SIZ 1.128x` | — | **`CMP 0.927x / MEM 1.155x / SIZ 1.128x`** |
| subset `v1` | — | `CMP 0.820x* / MEM 1.176x / SIZ 1.100x` | — | **`CMP 0.855x / MEM 1.143x / SIZ 1.100x`** |

*(Pre-zigzag `70405d6b` `ctime-v2` in `docs/PARITY.md`: `CMP 1.009x / MEM 1.179x / SIZ 1.122x`. On `syn` in the `MTHELP=0` run, LLVM spiked to `5904 ms` while `MTHELP=1` had a clean `2259 / 2024 ms` round.)*

## macOS Standalone Interleaved (`sc0` and `sc1` warm, med/3; `syn` med/5)

| Crate | `sc0` `mt0 → mt1` RSS | `sc0` wall | `sc1` `mt0 → mt1` RSS | `sc1` wall |
|---|---:|---:|---:|---:|
| `regex-syntax` | `386.70 → 360.38 MiB` (**`−6.8%`**) | `1055.3 → 1047.9 ms` (`−0.7%`) | `378.66 → 353.80 MiB` (**`−6.6%`**) | `859.2 → 883.4 ms` (`+2.8%`) |
| `aho-corasick` | `350.41 → 339.97 MiB` (**`−3.0%`**) | `733.9 → 715.0 ms` (`−2.6%`) | `347.03 → 332.36 MiB` (**`−4.2%`**) | `603.4 → 599.8 ms` (`−0.6%`) |
| `regex-automata` | `728.81 → 692.25 MiB` (**`−5.0%`**) | `2851.3 → 2779.6 ms` (`−2.5%`) | `718.02 → 692.95 MiB` (**`−3.5%`**) | `2379.9 → 2508.5 ms` (`+5.4%`) |
| `syn` (5 rounds) | `601.91 → 599.09 MiB` (`−0.5%`) | `2653.3 → 3102.0 ms` (overlap) | `590.30 → 586.91 MiB` (`−0.6%`) | `2051.3 → 2072.7 ms` (`+1.0%`) |

## `big-vps` x86-64 Linux Interleaved (`662fece0`, med/3, host load `~10.2`)

| Crate | `sc0` `mt0 → mt1` RSS | `sc0` wall | `sc1` `mt0 → mt1` RSS | `sc1` wall |
|---|---:|---:|---:|---:|
| `regex-syntax` | `510.91 → 502.22 MiB` (`−1.7%`) | `4897.7 → 4997.7 ms` (`+2.0%`) | `499.84 → 497.36 MiB` (`−0.5%`) | `3405.7 → 3360.7 ms` (`−1.3%`) |
| `syn` | `739.48 → 752.33 MiB` (`+1.7%`) | `12448.7 → 12161.1 ms` (`−2.3%`) | `753.77 → 760.38 MiB` (`+0.9%`) | `8778.3 → 8803.7 ms` (`+0.3%`) |
| `syn-audit` | `816.84 → 846.72 MiB` (`+3.7%`, overlap)* | `8446.0 → 8532.0 ms` (`+1.0%`) | `844.88 → 842.19 MiB` (`−0.3%`) | `6933.4 → 6876.3 ms` (`−0.8%`) |
| `aho-corasick` | `437.45 → 446.14 MiB` (`+2.0%`) | `4764.7 → 6324.8 ms` (`+32.7%` load) | `437.52 → 443.95 MiB` (`+1.5%`) | `5033.9 → 4809.7 ms` (`−4.5%`) |
| `regex-automata` | `817.85 → 806.83 MiB` (`−1.3%`) | `7450.7 → 7289.1 ms` (`−2.2%`) | `814.22 → 799.90 MiB` (`−1.8%`) | `5506.0 → 5095.5 ms` (**`−7.5%`**) |
| `gimli` | `367.65 → 374.26 MiB` (`+1.8%`) | `1540.8 → 1574.0 ms` (`+2.2%`) | `354.89 → 362.71 MiB` (`+2.2%`) | `1395.7 → 1395.2 ms` (`0.0%`) |

*(At quieter load `~3.0` during `2026-12-19-cgupool-zigzag-ordinals.md`, `syn-audit` `sc0` was `863.23 → 825.77 MiB` (`−37.5 MiB`) and `8373.7 → 7812.9 ms` (`−561 ms`).)*

## Test Hygiene (`test.sh`)

Added `PLIRON_STEPCACHE=0` to `t_edgespec`, `t_unswitch`, and `t_commute` in `test.sh` so their `PLIRON_STATS=1` assertions always inspect live pass execution rather than failing with `did not fire` on stepcache hits under default `PLIRON_STEPCACHE=1`.
