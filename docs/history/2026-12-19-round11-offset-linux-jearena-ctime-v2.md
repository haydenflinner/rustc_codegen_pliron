# 2026-12-19 (Round 11) — 54 MiB offset, Linux `jearena` silent no-op, dead-`T` feasibility, and `ctime-v2`

## Summary

Four items completed on `bb0cd03a` (only harness changes in `harness/ctime.py` and
`harness/parity.py`; no compiler code changed):

1. **Fixed `~54 MiB` backend offset attributed (macOS)**: loading our dylib
   (`--emit=metadata`) adds only `+1.5..1.8 MiB` fp (`stepcache`/`memcache` `-0.9M`).
   Almost all of the offset is **concurrency** (`INFLIGHT` + `fn_pool`):
   `kernels` `105.0 -> 97.6 [PAR=1] -> 74.5M [PAR=1,INFLIGHT=1]` (vs LLVM `60.1M`);
   `regex-syntax` `283.4 -> 170.5M [PAR=1,INFLIGHT=1]` (**`40 MiB` *below* LLVM `210.3M`**).
2. **Linux `syn` residency gap (`750M` vs LLVM `421M`) attributed (`big-vps`)**:
   `pliron-cfg/src/jearena.rs` looks up `_rjem_mallctl` via `dlsym(NULL, ...)` —
   **absent from `.dynsym`** of both `rustc` and `librustc_driver-*.so` on
   `rustc 1.101.0-nightly x86_64-unknown-linux-gnu`, so `PLIRON_JEARENA` is a
   **100% silent no-op**. Setting `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`
   (**not** `_RJEM_MALLOC_CONF`, which rustc ignores) cuts `syn` **`734–765M -> 614–620M`
   (`-133 MiB`, matching macOS `617M`)** and `regex-syntax` **`429.4 -> 350.2M` (`-79.2 MiB`)**.
   `PAR=1 + INFLIGHT=1` on Linux `syn` is **`421.3M` vs LLVM `421.3M` (`1.000x`)**.
3. **Dead `T`-generic elimination**: feasible in principle for `repart`-promoted
   `Hidden` non-`exported_symbols` items, but **defer/skip** — on `regex-syntax`
   LLVM carries *more* dead/duplicate `T` bytes (`18,684 + 9,616 B` vs pliron
   `11,012 + 7,928 B`), and holding CGUs past stage B to sweep post-opt would
   regress MEM.
4. **Scorecard broadened to `ctime-v2`** (`harness/ctime.py` + `harness/parity.py`,
   `--v1` kept for historical replays): added `aho-corasick` (`21 kLOC`),
   `regex-automata` (`66 kLOC`), and `gimli` (`55 kLOC`) — all cached offline on
   both macOS and `big-vps`. Exposed **`regex-automata`** as the new top target
   across all three axes: **`1.344x` wall, `1.381x` RSS (`+203 MiB`), `1.455x` text (`+233 KB`)**.

## 1. Fixed Backend Offset Breakdown (macOS `aarch64`, `PLIRON_MEM_MARK=1`)

| input / config | RSS | `fp` | Δ vs LLVM `fp` |
|---|---:|---:|---:|
| `kernels` `--emit=metadata` (pliron / LLVM) | `101.8 / 101.7M` | `28.0 / 26.2M` | **`+1.8M`** (dylib + statics) |
| `kernels` default (`4` CGU, `PAR=6`) | `174.9M` | `105.0M` | `+44.9M` |
| `kernels` `INFLIGHT=4` / `2` / `1` | `180.8 / 204.4 / 189.6M` | `111.1 / 100.2 / 87.6M` | `+53.3 / +42.4 / +29.8M` |
| `kernels` `PAR=1` | `167.4M` | `97.6M` | `+37.5M` (`-7.4M` vs def) |
| `kernels` `PAR=1, INFLIGHT=1` | `168.5M` | **`74.5M`** | **`+14.4M`** (`-30.5M` vs def) |
| `kernels` `INLINE=0` / `STEPCACHE=0 MEMCACHE=0` | `164.4 / 180.5M` | `92.9 / 110.5M` | `+32.8 / +50.4M` |
| `kernels` `O0` (pliron / LLVM) | `144.4 / 147.6M` | `72.8 / 54.3M` | `+18.5M` |
| `kernels` LLVM `-O` (`default` / `cgu=1`) | `138.4 / 135.1M` | `60.1 / 54.0M` | — |
| `regex-syntax` `--emit=metadata` (pliron / LLVM) | `180.0 / 180.1M` | `97.3 / 95.8M` | **`+1.5M`** (dylib + statics) |
| `regex-syntax` default (`16` CGU, `PAR=6`) | `385.2M` | `283.4M` | `+73.1M` |
| `regex-syntax` `STEPCACHE=0 MEMCACHE=0` | `384.3M` | `282.5M` | `+72.2M` |
| `regex-syntax` `PLIRON_OPT=0` / `INLINE=0` | `357.8 / 323.5M` | `265.8 / 231.7M` | `+55.5 / +21.4M` |
| `regex-syntax` `PAR=1, INFLIGHT=1` | `272.5M` | **`170.5M`** | **`-39.8M`** (`40M` below LLVM!) |
| `regex-syntax` `cgu=1, PAR=1` | `316.9M` | `254.0M` | `+43.7M` |
| `regex-syntax` LLVM `-O` | `285.3M` | `210.3M` | — |

## 2. Linux `x86_64` Allocator & Residency Probe (`big-vps`, `ecf5970b`)

`nm -D` on both `$(rustc --print sysroot)/bin/rustc` and `librustc_driver-*.so`
returned **zero** jemalloc/mallctl symbols (`_rjem_mallctl`, `je_mallctl`,
`mallctl`, `malloc_conf`). Empirical confirmation on `syn` (`2` runs each):

| config | `syn` RSS (MiB) | `syn` wall (s) |
|---|---:|---:|
| `default (PLIRON_JEARENA=1)` | `734.3`, `765.1` | `6.38`, `6.33` |
| `default` (repeat) | `737.4`, `722.8` | `6.29`, `6.33` |
| **`MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`** | **`619.6`, `614.3`** | `7.17`, `7.07` |
| `_RJEM_MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0` | `776.4`, `734.4` | `6.30`, `6.35` |
| `PLIRON_JEARENA=0` + both `dirty0` | `612.3`, `614.0` | `7.03`, `7.08` |
| `PLIRON_JEARENA=0` + `MALLOC_CONF=dirty0` | `613.9`, `618.0` | `7.23`, `7.08` |

Single-run sweep (`big-vps`):
- `syn`: `MALLOC_ARENA_MAX=1` `732.1M`, `narenas:1` `717.3M`, `dirty0` `621.9M` (`-143.4M` vs `765.3M`), `INFLIGHT=4` `651.9M`, `INFLIGHT=2` `540.5M`, **`PAR=1+INFLIGHT=1` `421.3M` (vs LLVM `421.3M`, `1.000x`!)**, LLVM `dirty0` `363.6M` (`-57.7M`).
- `regex-syntax`: default `429.4M`, `narenas:1` `397.6M`, `dirty0` `350.2M` (`-79.2M`), `INFLIGHT=4` `396.4M`, `PAR=1+INFLIGHT=1` `293.4M` (vs LLVM `254.6M`).

**Round 12 lever**: replace or supplement the silent-no-op `_rjem_mallctl` lookup
in `pliron-cfg/src/jearena.rs` (e.g. `madvise(MADV_DONTNEED)` on freed IR arena
buffers / `SlotMap` backing slabs when dropping a CGU `Context` on Linux, or a
custom arena/allocator hook for `Context` slabs), reclaiming ~80–140 MiB on Linux
without global `MALLOC_CONF` slowdown on rustc's own threads.

## 3. Dead `T`-Generic Elimination Feasibility

- `src/repart.rs` promotes pre-opt cross-CGU-referenced `Internal` / `WeakODR`
  generics to `Linkage::External` + `Visibility::Hidden` (`T`) before IR opt, so
  per-CGU `earlydead` cannot delete them after callers optimize away the branch
  (e.g. `small_sort_general` `1,728 B` and `Stderr` `3,368 B` in `kernels`).
- Soundness: safe for `.rlib`s *only* for `repart`-promoted `Hidden` items not in
  `tcx.exported_symbols`; cost of a symbol-only graph sweep is negligible
  (`O(#syms + #calls)`, `<5–30 ms`).
- **Verdict: defer.** On `regex-syntax`, LLVM carries *more* unreferenced
  `core/alloc/std/drop_glue` `T` bytes (`18,684 B` vs pliron `11,012 B`) and *more*
  cross-CGU duplicates (`9,616 B` vs `7,928 B`). Buffering CGUs post-stage-B just to
  reclaim them would regress MEM. Better SIZ ROI lives in `regex-automata`
  (`+233 KB`) and `gimli` (`+23.5 KB`).

## 4. `ctime-v2` Baseline (macOS `aarch64-apple-darwin`, release, `--runs 3`)

New schema keeps all 5 `ctime-v1` inputs (`--v1` reproduces v1) and adds 3
app-scale crates cached offline on both macOS and `big-vps`:
- `aho-corasick` `1.1.x` (~21 kLOC, sightglass `regex` dep; prebuilds `memchr`)
- `regex-automata` `0.4.x` (~66 kLOC, sightglass `regex` core engine; prebuilds `memchr`, `aho-corasick`, `regex-syntax`)
- `gimli` `0.33.x` (~55 kLOC, DWARF reader `read+std`, zero external deps, ed 2024)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.316 / 148.9 / 29,260 | 0.330 / 178.3 / 37,884 | 1.046 / 1.198 / 1.295 |
| `kernels-wasm` | 0.383 / 129.3 / 26,827 | 0.332 / 152.1 / 32,198 | 0.868 / 1.177 / 1.200 |
| `regex-syntax` | 1.105 / 286.0 / 224,792 | 1.121 / 375.3 / 278,528 | 1.015 / 1.312 / 1.239 |
| `regex-wasm` | 1.911 / 253.8 / 207,914 | 1.534 / 299.9 / 241,663 | 0.803 / 1.182 / 1.162 |
| `syn` | 2.330 / 630.7 / 1,005,456 | 2.564 / 617.4 / 820,984 | 1.100 / 0.979 / 0.817 |
| **`aho-corasick`** | 0.729 / 260.1 / 131,220 | 0.734 / 339.3 / 169,512 | 1.006 / 1.304 / 1.292 |
| **`regex-automata`** | 2.155 / 532.8 / 512,956 | 2.897 / 735.8 / 746,188 | **1.344 / 1.381 / 1.455** |
| **`gimli`** | 1.125 / 331.8 / 60,396 | 1.155 / 341.9 / 83,922 | 1.026 / 1.030 / **1.390** |
| **`v1` geomean (5 inputs)** | | | **CMP 0.960 (103.0) / MEM 1.164 (89.0) / SIZ 1.128 (91.3)** |
| **`v2` geomean (8 inputs)** | | | **CMP 1.015 (98.9) / MEM 1.188 (87.6) / SIZ 1.216 (85.9)** |

(`v2` `SIZ` incl. `wasmbench.wasm` `1.136x`: `1.207` / rating `86.4`.)
