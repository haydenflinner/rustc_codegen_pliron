# Unified aarch64 Popular-10 Exact Verification (`dc318fd0`, 2026-12-26)

Re-measured all 10 popular crates on `aarch64-unknown-linux-musl` via exact
callgrind (`bench/popular/irdiff.py --sub`, steady-state per-iteration
`counts(2K) - counts(K)`) at `dc318fd0` (`target/release` dylib, zero env
flags, 10/10 exact checksums against LLVM) to check the ~20+ platform-independent
default-on passes and soundness fixes landed during the x86-64 campaign since
the morning aarch64 board.

## Summary

- **Geomean: `0.9931x` LLVM** (strictly below 1.000x parity; was `0.9984x` on
  the documented `docs/PARITY.md` table / `0.9960x` using latest per-crate
  notes). Unweighted 1-iter sum: `2,311.97M` vs LLVM `2,309.75M` (`1.0010x`,
  `+2.22M`). **10/10 checksums exact.**
- **Two undetected regressions (`> 0.5%`), both 100% attributed**:
  1. **`zstd`: `0.9774x -> 1.0397x` (`+18.16M`, `+6.37%`)** — actually a
     **`+29.36M` (`+10.72%`) regression** from unconditional soundness commit
     `11969548` (`memcpyopt: do not cut dst-marker backward scan at partial
     writers`), partially masked by Wave 4's `-12.38M` collateral win
     (`PLIRON_INLINE_COLDONCE_HOT`). Without `11969548`'s over-broad loop drop,
     `zstd` is **`273.90M` (`0.9390x`, `-17.80M` below LLVM)**, which would put
     the aarch64 popular-10 geomean at **`0.9831x`** (`-27.14M` unweighted sum).
  2. **`image`: `0.9171x -> 0.9314x` (`+3.47M`, `+1.56%`)** — 100% from
     `PLIRON_INLINE_DROPLIM=256` (`fd31d191`, raised from `64` for x86-64
     `tokio` Wave 1), which regresses `horizontal_sample::<Rgba<u8>, u8>` by
     `+3.32M` (`71.97M -> 75.30M`) on aarch64 while winning `-2.80M` on aarch64
     `tokio`.
- **Three major unrecorded collateral wins (`> 0.5%`), all 100% attributed**:
  1. **`rayon`: `0.9811x -> 0.9092x` (`-4.94M`, `-7.33%`, `-6.23M` below LLVM)** — `-4.57M` from `PLIRON_PUNROLL_COUNTED_CARRY` (`cae5b406`) + `-0.25M` from Wave 3 (`dc318fd0`).
  2. **`tokio`: `1.0286x -> 1.0016x` (`-7.43M`, `-2.63%`, within `0.16%` of LLVM)** — `-4.49M` from Wave 3 (`PLIRON_SLOT_SPLITBYTE -2.97M`, `PLIRON_SHRINKWRAP_PREHEAD -1.13M`, `PLIRON_EDGEARG_EQ+PLIRON_DSE_COV_MERGE -0.54M`), `-2.80M` from `PLIRON_INLINE_DROPLIM=256`, `-1.13M` from `c3a1b5f6`.
  3. **`csv`: `1.0361x -> 1.0276x` (`-4.39M`, `-0.82%`)** — `-3.17M` from `PLIRON_CMPPARAM_RECONST` + `PLIRON_REDUCE_PUSH_ONEUSE`, `-0.73M` from `PLIRON_SELORD_BSWAP` + `PLIRON_ICMPK_KEEP_SHARED`, `-0.47M` from Wave 4 (`INLINE_COLDONCE_HOT`/`LOADPRE_BACKEDGE_DOM`), offset by `+0.47M` from `DROPLIM=256`.

## Popular-10 Exact Board (`dc318fd0`, per 1 iteration, setup excluded)

`blake3` measured at `--iters 2 --sub` and `sha2` at `--iters 10 --sub`
(reusing pinned LLVM callgrind baselines) and normalized per 1 iteration below;
all other crates measured at `--iters 1 --sub`.

| Crate | LLVM (1 iter) | Doc table | Doc latest | **`dc318fd0` (1 iter)** | **Ratio** | vs doc table | vs latest | Gap vs LLVM | Chk |
|---|---:|---:|---:|---:|---:|---:|---:|---:|:---:|
| `rayon` | `68.66M` | `0.9811x`★☆ | `0.9811x` | **`62.43M`** | **`0.9092x`** | **`-7.33%`** | **`-7.33%`** | `-6.23M` | OK |
| `image` | `242.02M` | `0.9171x`☆ | `0.9171x` | **`225.42M`** | **`0.9314x`** | **`+1.56%`** | **`+1.56%`** | `-16.60M` | OK |
| `ripgrep` | `561.28M` | `0.9931x`†† | `0.9826x`¶¶ | **`553.27M`** | **`0.9857x`** | `-0.74%` | `+0.32%` | `-8.00M` | OK |
| `sha2` | `21.73M` | `0.9849x`★ | `0.9849x` | **`21.44M`** | **`0.9864x`** | `+0.15%` | `+0.15%` | `-0.30M` | OK |
| `tokio` | `275.05M` | `1.0286x`¶¶ | `1.0286x` | **`275.48M`** | **`1.0016x`** | **`-2.63%`** | **`-2.63%`** | `+0.43M` | OK |
| `blake3` | `88.59M` | `1.0114x`★ | `1.0114x` | **`89.50M`** | **`1.0102x`** | `-0.12%` | `-0.12%` | `+0.90M` | OK |
| `httparse` | `100.40M` | `1.0283x`✦ | `1.0149x`¶¶ | **`102.02M`** | **`1.0161x`** | `-1.18%` | `+0.12%` | `+1.62M` | OK |
| `csv` | `521.05M` | `1.0361x`‡‡ | `1.0361x` | **`535.45M`** | **`1.0276x`** | **`-0.82%`** | **`-0.82%`** | `+14.40M` | OK |
| `arrow` | `139.27M` | `1.0325x`❖ | `1.0318x`★☆ | **`143.70M`** | **`1.0318x`** | `-0.07%` | `-0.00%` | `+4.43M` | OK |
| `zstd` | `291.70M` | `0.9774x`☆ | `0.9774x` | **`303.26M`** | **`1.0397x`** | **`+6.37%`** | **`+6.37%`** | `+11.57M` | OK |
| **Geomean** | — | `0.9984x` | `0.9960x` | — | **`0.9931x`** | `-0.53%` | `-0.29%` | — | 10/10 |
| **Sum (1x)** | `2,309.75M` | — | — | **`2,311.97M`** | **`1.0010x`** | — | — | `+2.22M` | 10/10 |

*(Potential without the `11969548` `zstd` loop-marker regression: `zstd 273.90M / 0.9390x`, geomean **`0.9831x`**, unweighted sum `2,282.61M / 0.9882x`, **`-27.14M` below LLVM**.)*

## Detailed Attribution of Every `> 0.5%` Mover

### 1. `zstd` Regression: `285.10M (0.9774x) -> 303.26M (1.0397x)` (`+18.16M` net)

Function-level diff of `dc318fd0` against saved `9d8a8199` (`pliron-final`)
callgrind revealed two massive opposing shifts:

- **Collateral win (`-14.10M` in decoder)**: `PLIRON_INLINE_COLDONCE_HOT`
  (`e92f8c7d`) inlined `DecodeBuffer::repeat` (`35.36M -> 0`) and
  `Vec::append_elements` (`6.62M -> 0`) into `execute_sequences` (`1.73M ->
  29.61M`). Disabling Wave 4 / Half-2 knobs regresses `zstd` from `303.26M` to
  `315.64M` (`+12.38M`).
- **Regression (`+29.36M` in encoder)**: `memcmp` jumped from `14.68M`
  (identical to LLVM, all inside `FrameDecoder::decode_all`) to `32.88M`
  (`+18.20M`, all from `<MatchGenerator>::next_sequence` calling musl's
  byte-by-byte `memcmp(x0, x1, 8)` inside `common_prefix_len`), plus `+11.16M`
  in `next_sequence` itself (`95.00M -> 108.95M` net).
- **Root cause (`11969548`, `pliron-ir-opt/src/memcpyopt.rs`)**:
  - Disabling all 49 post-`9d8a8199` default-on knobs simultaneously still left
    `memcmp` at `32.88M` (`314.30M`), proving an unconditional commit.
  - Saved local snapshots (`pliron-final` 07:06, `pliron-zbase`/`pliron-ztst`
    07:47, `pliron-g3` 09:23) all kept `memcmp = 14.68M`.
  - Checking out `11969548~1` for `pliron-ir-opt/src/memcpyopt.rs` alone
    immediately eliminated the entire regression: `zstd` dropped from
    **`303.26M` (`1.0397x`)** to **`273.90M` (`0.9390x`, `-29.36M`, `-17.80M`
    below LLVM)**.
  - **Mechanism**: In `try_forward_sret` (`memcpyopt.rs:1678-1725`), commit
    `11969548` stopped cutting the backward `dst`-marker scan at partial
    writers (fixing the `syn::pat::parsing::multi_pat_impl` miscompile) and
    added a backward filter `'wcheck` from each candidate marker `h` looking for
    any writer in `wset`. Inside a loop (`MatchGenerator::next_sequence`'s
    outer `for` loop over `self.window`), `'wcheck` walks backward from
    `h = lifetime.start(dst)` around the loop back-edge without stopping at
    `copy` or `lifetime.end(dst)`, reaches the previous iteration's partial
    writers, and drops `lifetime.start(dst)` on the `Zip<ChunksExact<8>,
    ChunksExact<8>>` slot. Without that kill, `v1926` leaks across the outer
    loop into `block294`, turning `chunks_exact(8)`'s length into `v3137 =
    select(v1139, 8, v1920)` which stays unfolded past `memcmpk2` (diagnostic
    `PLIRON_SELKNOWN_COND=1` also folds `v3137` and drops `zstd` to `273.07M /
    0.9361x`).
  - **Recommended follow-up**: In `memcpyopt.rs`'s `'wcheck` loop, evaluate
    whether stopping backward traversal at `copy` (the consumer) /
    `lifetime.end(dst)` preserves the `syn` soundness fix (`^entry` partial
    write -> `lifetime.start(dst)` -> partial write -> `copy` has no
    intervening `copy`/`lifetime.end`) while keeping loop-scoped
    `lifetime.start` markers intact. Also re-verify **x86-64 `zstd`**, because
    `11969548` landed after `5bd030fb` and `e92f8c7d`!

### 2. `image` Regression: `221.95M (0.9171x) -> 225.42M (0.9314x)` (`+3.47M`, `+1.56%`)

- Single-knob ablation traced 100.0% of the regression to
  **`PLIRON_INLINE_DROPLIM=256`** (`fd31d191`, raised from `64` for x86-64
  `tokio` Wave 1):
  - Default (`DROPLIM=256`): `225.42M` (`0.9314x`), `horizontal_sample` `75.30M`.
  - `PLIRON_INLINE_DROPLIM=64`: **`221.92M` (`0.9169x`, `-3.50M`)**,
    `horizontal_sample` `71.97M` (`-3.32M`).
- Cross-crate trade-off on aarch64: `DROPLIM=256` wins `-2.80M` on `tokio`
  (`278.28M -> 275.48M`), but costs `+3.50M` on `image` and `+0.47M` on `csv`
  (`534.98M -> 535.45M`). (On x86-64, `DROPLIM=256` won on both `tokio -6.67M`
  and `image -4.23M`.)

### 3. `rayon` Collateral Win: `67.37M (0.9811x) -> 62.43M (0.9092x)` (`-4.94M`, `-7.33%`)

- `PLIRON_PUNROLL_COUNTED_CARRY=0` (`cae5b406`): `62.43M -> 67.00M`
  (**`-4.57M`** win in `rayon::slice::sort::recurse::<u32>`, `46.08M -> 41.51M`,
  now `-4.75M` below LLVM).
- Wave 3 (`dc318fd0`, 5 platform-independent passes off): `62.43M -> 62.68M`
  (**`-0.25M`**).

### 4. `tokio` Collateral Win: `282.91M (1.0286x) -> 275.48M (1.0016x)` (`-7.43M`, `-2.63%`)

- **Wave 3 (`dc318fd0`)**: **`-4.49M`** (`279.97M -> 275.48M`), led by
  `PLIRON_SLOT_SPLITBYTE` (`-2.97M`), `PLIRON_SHRINKWRAP_PREHEAD` (`-1.13M`),
  and `PLIRON_EDGEARG_EQ` + `PLIRON_DSE_COV_MERGE` (`-0.54M`;
  `PLIRON_UNINITCOPY_EARLY` was `+0.15M` minor delta on aarch64 vs `-10.0M` on
  x86-64).
- **`PLIRON_INLINE_DROPLIM=256`** (`fd31d191`): **`-2.80M`** (`278.28M -> 275.48M`).
- **`c3a1b5f6`** (`SHRINKWRAP_RETCALL` / `X30_NONPREF` / `TAILARGCOPY=2` /
  `LOADFWD3` / `LOADFWD_TERMCALL`): **`-1.13M`** (`276.61M -> 275.48M`).

### 5. `csv` Collateral Win: `539.84M (1.0361x) -> 535.45M (1.0276x)` (`-4.39M`, `-0.82%`)

- `PLIRON_CMPPARAM_RECONST` + `PLIRON_REDUCE_PUSH_ONEUSE`: **`-3.17M`**
  (`538.62M -> 535.45M`).
- `PLIRON_SELORD_BSWAP` + `PLIRON_ICMPK_KEEP_SHARED`: **`-0.73M`**
  (`536.18M -> 535.45M`).
- Wave 4 (`INLINE_COLDONCE_HOT`/`LOADPRE_BACKEDGE_DOM`/`MEMFAST_SMALLFN_WARM`):
  **`-0.47M`** (`535.92M -> 535.45M`).
- `c3a1b5f6` / `LOADPRE_DEPTH`: **`-0.14M`** (`535.59M -> 535.45M`).
- Offset by `PLIRON_INLINE_DROPLIM=256`: `+0.47M` (`534.98M -> 535.45M`).

### 6. Remaining Crates (`< 0.5%` vs latest notes)

- `httparse`: `1.0283x` (PARITY table) / `1.0149x` (`tokio-wave2`) -> `1.0161x`
  (`+0.12%` vs latest, `-1.18%` vs table).
- `ripgrep`: `0.9931x` (PARITY table) / `0.9826x` (`tokio-wave2`) -> `0.9857x`
  (`+0.32%` vs latest, `-0.74%` vs table).
- `blake3`: `1.0114x -> 1.0102x` (`-0.12%`).
- `arrow`: `1.0325x` (table) / `1.0318x` (`rayon.md`) -> `1.0318x` (`-0.00%`).
- `sha2`: `0.9849x -> 0.9864x` (`+0.15%`).
