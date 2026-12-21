# `PARITY.md` MEM & Chunking Refresh Draft (`2026-12-21`)

Drop-in replacement text for the stale `MEM` / `dsa` entries in
[`docs/PARITY.md`](../PARITY.md), prepared for the noon assembly
(`msg_85f95f0af6aa`). All numbers below are verified on `origin/main`
through `ae6f1aef` (plus the finalized `div_ceil(512)` verdict in §3).

---

## 1. Scoreboard bullet replacement (`docs/PARITY.md:131`)

Replace the stale `dsa` viability warning bullet (which predated
`PLIRON_IRCOMPACT_POSTINLINE` and `PLIRON_CHUNK` and still quotes
`literate-eval-gen` at `5.35 GB` / `2.419×`, `seal` `1.38 GB` / `3.102×`,
`mls` `1.09 GB` / `2.830×`) with:

> - **`dsa` large-workspace `cgu-1` memory parity (`ae6f1aef`, `big-vps` x86-64,
>   `--deps stock`, `lto=off`, `-fuse-ld=bfd`, default-on `PLIRON_CHUNK` +
>   `PLIRON_IRCOMPACT_POSTINLINE`, no env vars)**: backend-internal MIR-level
>   sub-CGU chunking (`nitems.div_ceil(1024).clamp(2, 24)`, `cc=80`, `ld -r
>   --unique`, `llvm-objcopy --localize-symbols`) eliminated the `cgu-1`
>   single-`Context` live-IR spike (`99.6%` cross-function on
>   `literate-eval-gen`; `history/2026-12-21-chunked-partitioning-design.md`,
>   `history/2026-12-21-chunked-partitioning-rollout.md`).
>   - **`literate-eval-gen`** (auto `K=24`, `stock` `2,166.7 MB` `DECAY-0`,
>     pre-chunk `base` `3,901.2 MB`, initial viability `5.35 GB`):
>     **`2,015.2 MB` `d0=1` warm (`0.930×` stock, `−151.5 MB` below stock,
>     `−48.3%` vs `base`)**, **`2,126.7 MB` `d0=0` warm** (`105.1s`, below
>     stock `d0=1`), `.text` `80,904,392 B` (`+0.58%` vs `base`).
>   - **`literate-seal`** (auto `K=9`, `stock` `435.4 MB`, `base` `967.8 /
>     1,105.8 MB`, `81/81` tests): **`557.5 MB` `d0=1` warm (`1.280×` stock,
>     `−42.4%` vs `base`, `−77.1%` of gap)**, **`646.0 MB` `d0=0` warm**
>     (`19.5s`), `.text` `4,476,279 B` (`+2.01%` vs `base`).
>   - **`literate-mls`** (auto `K=10`, `stock` `362.3 MB`, `base` `778.2 /
>     849.6 MB`, `5/5` tests): **`455.0 MB` `d0=1` warm (`1.256×` stock,
>     `−41.5%` vs `base`, `−77.7%` of gap)**, **`519.5 MB` `d0=0` warm**
>     (`17.8s`), `.text` `3,767,672 B` (`+3.23%` vs `base`).
>   - `literate-page` auto-chunked cleanly to `K=6` during the `eval-gen` build.
>   - Earlier `cgu-1` `remove_constant_phis.rs:299` ICE (`unreach.rs` missing
>     `try_call` targets under `PLIRON_UNREACH_PHICMP`) fixed unconditionally in
>     `8be000b3`.

---

## 2. New paragraph to append to `### Compile memory` (`docs/PARITY.md:1197`)

> - **Oversized `cgu-1` crates closed (`2026-12-21`, `fae889dc`, `f083a857`,
>   `0c6738f9`, `ae6f1aef`)**: while `ctime-v3` sits near parity on `cgu-16`
>   (`1.104×` macOS, `1.337×` Linux `big-vps`), large `cgu-1` workspaces (`dsa`)
>   previously held a single giant `pliron::Context` (`literate-eval-gen`:
>   `58,009` pre-inline fns / `2.80 GB` reserved, `post-inline` span pools
>   spiking to `2,167 MB` before `ircompact`). Feasibility analysis
>   (`history/2026-12-21-chunked-partitioning-design.md`) proved `99.6%` of
>   live IR is cross-function (max fn `0.40%`), making pre-`define` MIR-level
>   chunking the structural fix. Two levers landed default-on:
>   1. **`PLIRON_IRCOMPACT_POSTINLINE`** (`fae889dc`): calls
>      `compact_ir_pools()` immediately after `inline`, dropping orphaned
>      post-inline span-pool entries before `iropt_tail` peaks (`seal` `−89.2 MB`
>      / `−9.2%`, `mls` `−77.4 MB` / `−9.9%`, `eval-gen` `−189.0 MB` / `−4.8%`
>      and `−16.6s`, `.text` `+0 B` on `seal`/`mls`, `+216 B` on `eval-gen`).
>   2. **`PLIRON_CHUNK`** (`edfb8a9b` → `b86f0b1e` → `16e92396` → `0c6738f9` →
>      `f083a857` → `ae6f1aef`): splits `cgu-1` crates with `>= 4,096` mono
>      items (`optimize != No`, non-incremental, non-wasm, `debuginfo == None`,
>      `bitcode_needed == false`, non-LTO) into `nitems.div_ceil(1024).clamp(2,
>      24)` affinity-clustered sub-CGUs via `src/repart.rs::chunk_plan`
>      (`cap=1.05×`, `tiny_cap=1.10×`, `single_cap=1.20×`, `assign_cap=cap`,
>      `allow_unowned=true`, default `cutcopy=80`). Chunks compile sequentially
>      (each parallelizing its own functions in `cgupool`) so live IR stays
>      bounded at `~1/K`, merge via `lto::partial_link_cmd(sess, true)` with
>      `--unique` on GNU/Unix ELF (preserving `.text.subsection` /
>      `.rodata.subsection` / `.data.rel.ro.subsection` for `--gc-sections`;
>      fixed a `−1.88 MB` / `−2.07 MB` bloat bug on `appbench-w11` and
>      `literate-eval-gen`), and localize promoted bridge symbols via
>      `llvm-objcopy --localize-symbols`. Off switch: `PLIRON_CHUNK=0`.
>   - **Measured cost & verification** (`history/2026-12-21-chunked-partitioning-rollout.md`):
>     - `dsa` trio (`ae6f1aef`, default-on, `d0=1` warm): `literate-eval-gen`
>       `2,015.2 MB` (**`0.930×` stock**, `−48.3%` vs `base`, `.text +0.58%`),
>       `literate-seal` `557.5 MB` (`1.280×`, `−42.4%`, `.text +2.01%`, `81/81`),
>       `literate-mls` `455.0 MB` (`1.256×`, `−41.5%`, `.text +3.23%`, `5/5`).
>       Interleaved wall/CPU (`load1=2.1–3.2`): `eval-gen` `K=24` vs `K=16` is
>       `1.008×` wall / `0.969×` CPU; `seal` `K=24` is `0.710×` wall / `0.794×`
>       CPU (`477.2 MB`, `1.096×` stock); `mls` `K=24` is `0.909×` wall /
>       `0.973×` CPU (`398.4 MB`, `1.100×` stock).
>     - **`.text` decomposition** (`base` vs `K=5`, `llvm-nm -S`):
>       `seal` (`+113,920 B` / `+2.60%`): surviving dup copies `+10,642 B`
>       (`9.3%`), net unique churn `+39,461 B`, shared resized `+27,003 B`,
>       alignment/padding/merge residual `+36,814 B`; `mls` (`+95,896 B` /
>       `+2.64%`): dup copies `+47,775 B` (`49.8%`), net unique churn
>       `+29,289 B`, shared resized `−33,302 B`, residual `+52,134 B`.
>     - **Runtime & `cc=80` vs `cc=0`**: `cc=0` is disqualified (`fft_f64`
>       `2.94×` ins / `3.52×` wall on `appbench-ext`; `+12–29%` regressions on
>       `appbench-w11`). Default `cc=80` stayed flat (`appbench-w11` `syn`
>       `K=3`: `8/8` checksums match, `0.949×–1.015×` across 7/8 workloads;
>       `appbench-ext` forced `min=1`: `fft_f64` `1.0000×`, `petgraph_alloc`
>       `1.0005×`, `chacha_arx` `1.0000×`, `bigint_modpow` `0.8684×` ins).
>     - **`ctime-v3` `cgu-1` (`-C embed-bitcode=no`, macOS ARM64)**: only
>       `regex-automata` (`4,395` roots) exceeds `4,096` — improved from
>       `5.2s / 590 MB` to `4.4s / 533 MB` (`K=3`, `−15.4%` wall, `−9.7%` RSS)
>       and `4.17s / 496.3 MB` (`K=5`, `div_ceil(1024)`); smaller crates stay
>       below threshold with zero delta. Plain `rlib` builds keep
>       `embed-bitcode=yes` (`bitcode_needed=true`) and skip chunking so LTO
>       bitcode is preserved.
>     - **Correctness breadth**: full x64 `std` corpus (`5,428` fns,
>       `PLIRON_VERIFY=full --check`): `4,798 ok, 630 inconclusive, 0 bad, 0
>       panic`; `harness/crates.py --deps stock` at `cgu-1`: **`34/34` crates,
>       `0` pliron-only failures** (`24/24` tier-1 forced `min=1` + `10/10`
>       tier-2 post-flip including `tokio` `2,310/0`).

---

## 3. `div_ceil(512)` evaluation verdict — **LEFT AT `div_ceil(1024)`**

Measured `div_ceil(1024)` vs `div_ceil(512)` (`max_k=24`, 3 interleaved rounds,
warm deps, `d0=1` plus `d0=0` check; `big-vps` release dylib
`7c6f950bdd5e58584372bbaa36ceb4c835e1bb35dace73fdaa816a7af5b867f8`, key
`a0baa5be431bd99e`; `regex-automata` local macOS ARM64):

| crate | `div_ceil(1024)` | `div_ceil(512)` | delta (`512` vs `1024`) |
|---|---|---|---|
| `literate-seal` (`K=9` vs `K=17`, `81/81`) | `21.66s / 29.25s cpu / 556.5 MB / 4,476,279 B` (`d0=0`: `631.6 MB`, `19.65s`) | `21.12s / 28.87s cpu / 508.7 MB / 4,462,375 B` (`d0=0`: `573.1 MB`, `18.80s`) | `−47.8 MB` (`1.28→1.17×`), `−0.54s`, `−0.38s cpu`, `−13.9 KB` |
| `literate-mls` (`K=10` vs `K=19`, `5/5`) | `18.96s / 26.80s cpu / 454.4 MB / 3,767,196 B` (`d0=0`: `523.1 MB`, `17.47s`) | `19.42s / 29.94s cpu / 409.7 MB / 3,773,776 B` (`d0=0`: `470.9 MB`, `17.35s`) | `−44.7 MB` (`1.25→1.13×`), **`+0.46s` (`+2.4%`), `+3.14s cpu` (`+11.7%`), `+6.6 KB` (`+0.17%`)** |
| `literate-eval-gen` | `K=24` (`2,015.2 MB`, `114.3s`, `80,904,392 B`) | `K=24` (identical — capped) | `0` |
| `regex-automata` (`K=5` vs `K=9`, macOS) | `4.65s / 499.4 MB / 610,096 B` | `4.11s / 442.5 MB / 608,448 B` | `−56.9 MB` (`0.928×` stock), `−0.54s`, `−1.6 KB` |

**Decision:** left default at `div_ceil(1024), max_k=24` (`ae6f1aef`) per the
coordinator's "unambiguous across all three crates plus compile time" rule:
`seal` and `regex-automata` improved on every metric and `mls` dropped
`−44.7 MB` (`−52.2 MB` `d0=0`), but `mls` `d0=1` showed `+0.46s` wall /
`+3.14s` CPU / `+6.6 KB` `.text`. (`PLIRON_CHUNK_K` remains available for
anyone wanting the extra `~45 MB` on mid-size crates.)
