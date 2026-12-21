# Chunked Partitioning Results (`2026-12-21`)

Follows [`2026-12-21-chunked-partitioning-design.md`](2026-12-21-chunked-partitioning-design.md)
(which proved `99.6%` of live IR on `literate-eval-gen` is cross-function and
that `post-inline` span pools spike to `2,167 MB` before `ircompact`).

## 1. Headline Numbers (`big-vps`, `x86_64-unknown-linux-gnu`, `DECAY-0`)

All `dsa` measurements used read-only `/root/dsa-pliron-bench`, `nice -n 10`,
`-j 4`, holding `/tmp/dsa-build.lock`, `CARGO_INCREMENTAL=0`,
`CARGO_PROFILE_RELEASE_LTO=off`, `RUSTFLAGS="-C link-arg=-fuse-ld=bfd"`,
`--deps stock` via `RUSTC_WORKSPACE_WRAPPER`, `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`
(`d0=1`), and `RUSAGE_CHILDREN.ru_maxrss`.

| crate | variant | RSS (`d0=1`) | vs `base` | vs `stock` | gap closed | wall | `.text` (B) | tests |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `literate-eval-gen` | `stock` (`cgu-1`) | `2,166.7 MB` | — | `1.000×` | — | — | — | — |
| `literate-eval-gen` | `base` (`edfb8a9b`) | `3,901.2 MB` | — | `1.801×` | `0.0%` | `427.1s` | `80,436,032` | — |
| `literate-eval-gen` | `+postinline` (`edfb8a9b`) | `3,712.2 MB` | `−189.0 MB` (`−4.8%`) | `1.713×` | `−10.9%` | `410.5s` | `80,436,248` | — |
| `literate-eval-gen` | `chunk` (`allroots=false`) | `2,497.4 MB` | `−1,403.8 MB` (`−36.0%`) | `1.153×` | `−80.9%` | `407.1s` | `83,967,149` | — |
| `literate-eval-gen` | `chunk+pi` (`allroots=false`) | `2,404.1 MB` | `−1,497.1 MB` (`−38.4%`) | `1.110×` | `−86.3%` | `383.7s` | `83,965,677` | — |
| `literate-eval-gen` | `chunk-all` (`b86f0b1e`, warm) | `2,282.3 MB` | `−1,618.9 MB` (`−41.5%`) | `1.053×` | `−93.3%` | `131.4s` | `82,952,665` | — |
| `literate-eval-gen` | `chunk-all+pi` (`b86f0b1e`, warm) | **`2,250.4 MB`** | **`−1,650.8 MB` (`−42.3%`)** | **`1.039×`** | **`−95.2%`** | `134.4s` | `82,965,725` | — |
| `literate-seal` | `stock` (`cgu-1`) | `435.4 MB` | — | `1.000×` | — | — | — | — |
| `literate-seal` | `base` (`edfb8a9b`) | `967.8 MB` | — | `2.223×` | `0.0%` | — | `4,388,139` | `81/81` |
| `literate-seal` | `+postinline` (`edfb8a9b`) | `878.6 MB` | `−89.2 MB` (`−9.2%`) | `2.018×` | `−16.8%` | — | `4,388,139` | — |
| `literate-seal` | `chunk` (`allroots=false`) | `692.8 MB` | `−275.0 MB` (`−28.4%`) | `1.591×` | `−51.7%` | — | — | `81/81` |
| `literate-seal` | `chunk+pi` (`allroots=false`) | `670.1 MB` | `−297.7 MB` (`−30.8%`) | `1.539×` | `−55.9%` | — | `4,674,907` | — |
| `literate-seal` | `chunk-all` (`b86f0b1e`) | `707.7 MB` | `−260.1 MB` (`−26.9%`) | `1.625×` | `−48.9%` | `28.4s` | `4,584,443` | `81/81` |
| `literate-seal` | `chunk-all+pi` (`b86f0b1e`) | `682.6 MB` | `−285.2 MB` (`−29.5%`) | `1.568×` | `−53.6%` | `26.9s` | `4,584,507` | — |
| `literate-seal` | `chunk-all` `cc=0` (`b86f0b1e`) | **`662.1 MB`** | **`−305.7 MB` (`−31.6%`)** | **`1.521×`** | **`−57.4%`** | `30.2s` | **`4,325,983`** | — |
| `literate-mls` | `stock` (`cgu-1`) | `362.3 MB` | — | `1.000×` | — | — | — | — |
| `literate-mls` | `base` (`edfb8a9b`) | `778.2 MB` | — | `2.148×` | `0.0%` | — | `3,649,688` | `5/5` |
| `literate-mls` | `+postinline` (`edfb8a9b`) | `700.8 MB` | `−77.4 MB` (`−9.9%`) | `1.934×` | `−18.6%` | — | `3,649,688` | — |
| `literate-mls` | `chunk` (`allroots=false`) | `923.8 MB` | `+145.6 MB` (`+18.7%`) | `2.550×` | — | — | — | `5/5` |
| `literate-mls` | `chunk-all` (`b86f0b1e`) | `546.4 MB` | `−231.8 MB` (`−29.8%`) | `1.508×` | `−55.7%` | `21.1s` | `3,772,380` | `5/5` |
| `literate-mls` | `chunk-all+pi` (`b86f0b1e`, warm) | **`522.6 MB`** | **`−255.6 MB` (`−32.8%`)** | **`1.442×`** | **`−61.5%`** | `23.0s` | `3,772,380` | — |

*(Default-allocator RSS with `chunk-all` `d0=0`: `literate-eval-gen` `2,392.1 MB`
(`452.5s`, cold deps), `literate-seal` `789.1 MB` vs `1,105.8 MB` base
(`−28.6%`), `literate-mls` `645.2 MB` vs `849.6 MB` base (`−24.1%`).)*

Note on cold-deps `RUSAGE_CHILDREN` rows from `task-10977`: `chunk-all+pi`
with cold workspace deps reported `2,374.0 MB` (`414.9s`) on `eval-gen` and
`612.3 MB` (`32.1s`) on `mls`; warm reruns in `task-11019` confirmed those
were dep-crate peaks (`2,250.4 MB` and `522.6 MB` warm).

## 2. Backend Dylib Provenance

- **Pre-fix feasibility probe (`c7a86070`, reverted `memgraph.rs`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 07:18:12 UTC` (`74,612,592` bytes)
  - SHA256: `6fda61a74f2aefe4a5b7aeff23cd1192f7e0578dfa070a09f148e1897d36bf8d`
  - Key: `e4cac3f9c6250e2e`
- **`remove_constant_phis.rs:299` ICE fix (`8be000b3`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - SHA256: `d7f8d84cbb6856c07d3af6436647942b48630734a1bd594c6e96f420bba15d01`
  - Key: `cc7b2664ee3e0197`
  - Verified `literate-seal` `81/81`, `literate-mls` `5/5`, `literate-eval-gen` `rc=0` (`573.1s`).
- **Phase 0 + 1 + 2 (`edfb8a9b`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 08:33:37 UTC`
  - SHA256: `2c5e739094dbdb7f3be9ff0d8cfa4952b753d8f220f2ead162a9ff543f90973d`
- **`chunk_all_roots` + `llvm-objcopy --localize-symbols` (`b86f0b1e`):**
  - `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 09:19:46 UTC` (`74,542,592` bytes)
  - SHA256: `e8236e29a6dfa78dde7ffe9f7085d85299eff473478f8a79be77134bfd123bb8`
  - Keys: `f85132165dea0955` (`chunk-all`), `494ebf8afbc94677` (`chunk-all+pi`),
    `96f6b0b58399a204` (`cc=0`), `4235eb36bc81ab3f` (`cc=20`),
    `36f93b7388b600e9` (`cc=40`).

## 3. Plan Balance & `cutcopy` Findings (`b86f0b1e`)

### 3.1 `repart` cap imbalance in `chunk_plan`

`build_affinity_plan_from` sets `cap = 1.15 * avg`, `single_cap = 1.60 * cap`,
and `assign_cap = 1.25 * cap` (`1.44×` avg). Because `chunk_plan` starts every
slot empty except slot `0`, greedy packing fills early chunks and leaves tail
chunks nearly empty:

- **`literate-seal`** (`k=5`, `moved=6,533/8,200`, `copies=1,317`, `homes=92`,
  `localize=558`): `106,119 / 115,588 / 88,024 / 133,145 / 744` ops
  (`chunk4` empty; peak `1.50×` avg).
- **`literate-mls`** (`k=5`, `moved=6,798/9,245`, `copies=1,843`, `homes=3`,
  `localize=505`): `117,331 / 151,361 / 130,985 / 115,185 / 65` ops
  (`chunk4` empty; peak `1.47×` avg).
- **`literate-eval-gen`** (`k=16`, `moved=52,539/56,960`, `copies=13,861`,
  `homes=604`, `home_copies=1,620`, `localize=4,893`, total `3,243,541` ops,
  avg `202,721`):
  - `chunk0..12`: `272.7k / 386.0k / 260.0k / 244.2k / 221.6k / 266.9k / 238.6k / 251.4k / 227.0k / 232.9k / 242.7k / 238.0k / 148.2k` ops (`chunk1` = `1.90×` avg, `submit` `13,748 ms`).
  - `chunk13..15`: `4,217 / 4,479 / 4,521` ops (`0.02×` avg each).

### 3.2 `PLIRON_REPART_CUTCOPY` sweep (`seal` & `mls`)

| crate | `cc=0` | `cc=20` | `cc=40` | `cc=80` (default) |
|---|---:|---:|---:|---:|
| `literate-seal` copies / `.text` | `0` / `4,325,983` (`−1.4%` vs base) | `1,317` / `4,584,443` | `1,317` / `4,584,443` | `1,317` / `4,584,443` (`+4.5%`) |
| `literate-mls` copies / `.text` | `0` / `3,581,060` (`−1.9%` vs base) | `1,843` / `3,772,380` | `1,835` / `3,773,040` | `1,843` / `3,772,380` (`+3.4%`) |

`cc=20`, `40`, and `80` were effectively identical because
`src/repart.rs` admits `inline == 2` (`#[inline(always)]`), `size <= 20`,
`profitable_copy`, and `leaf_copyable` regardless of `cut_limit`. Only `cc=0`
skips the cut-edge copy phase (eliminating all `+3.4%..+4.5%` `.text` growth
and dropping `seal` RSS from `707.7 MB` to `662.1 MB`; `mls` `cc=0/20/40` all
reported `612.1–612.3 MB` because a cold workspace dep peaked at `612 MB`).

## 4. Next Steps

1. Tighten `cap` / `tiny_cap` / `single_cap` / `assign_cap` when
   `chunk_all_roots` is true in `src/repart.rs` (leaving non-chunk
   `PLIRON_REPART=affinity` byte-for-byte unchanged) and add an `llvm-nm`
   symbol-localization assertion to `t_chunk`.
2. Flip `PLIRON_IRCOMPACT_POSTINLINE` to `DEFAULT_ON` in a separate commit
   after `harness/gate.py` passes.
3. Re-measure `literate-eval-gen`, `literate-seal`, and `literate-mls` with
   tight chunk balance (and `cc=0` vs default `cc=80`).
