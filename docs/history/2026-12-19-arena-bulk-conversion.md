# 2026-12-19: `PLIRON_ARENA=1` Bulk Conversion Verdict & Peak-RSS Decomposition

Converted the highest-density transient scratch regions in `pliron-clif-opt` to the stabilized `core::alloc::Allocator` bump arena (`PLIRON_ARENA=1`, branch `haydenflinner/arena-bulk`, commits `4c88b8d5`..`21bb4276`) and measured real `big-vps` release builds (`rustc 1.103.0-nightly (f80689d74 2026-12-18)`, `PLIRON_STEPCACHE=0`) on `regex-syntax-0.8.11` and `syn`.

## Verdict

**Negative on peak RSS — do NOT continue bulk-converting `pliron-clif-opt` scratch to `BumpArena` for `MEM` gains.** Keep `PLIRON_ARENA` default-off (`PLIRON_ARENA=1` stays opt-in on `haydenflinner/arena-bulk`).

Moving **`287.9 MiB` bumped (`957,618` allocs, `11,776` resets)** on `regex-syntax` and **`766.3 MiB` bumped (`2,856,599` allocs, `54,016` resets)** on `syn` into per-worker bump arenas — **82× more bumped bytes than Batch 0 (`3.5 MiB`)** — achieved **16/16 byte-identical `.rcgu.o` objects** on both crates and a modest wall-time trend (`syn` `8667.7 → 8200.2 ms` at `KEEP_MB=0`), **but raised peak RSS on every clean control** (`syn`: `+64.23 MiB` at default `KEEP_MB=4`, `+23.48 MiB` at `KEEP_MB=0`, `+33.57 MiB` on `-Ccodegen-units=1`; `regex-syntax`: `+16.60 MiB` on `cgu1`, `+8.91 MiB` on `cap1`, `+4.52 MiB` at `KEEP_MB=0`).

## What was converted (commits `4c88b8d5`..`21bb4276`)

- `arena.rs`: stabilized `core::alloc::Allocator` (`Vec`/`Box`) + `hashbrown 0.17` / `allocator-api2`, nesting- and panic-safe `with_tls_scope`, `PLIRON_ARENA_KEEP_MB` (default `4`).
- `slotmerge.rs`: `propagate`, `mark_flow`, `use_flow`, `succ_masks`, `stale_markers`, `run_impl` + helpers (`uses`/`reads`/`writes`/`segs` and all interval/escape/convex-mark/coloring scratch; `VecDeque` replaced with `ArenaVec` + head index).
- `clifpeep.rs` + `proots.rs`: `webmerge_ctx` (flat `edges × params` `Mat<T>` matrices and all scan/bisim/phase-D buffers; `pmap`/`merged` stay `Global`), `paramize`, `resolve_p`, `subtree_hashes`.
- `jumpthread.rs`: `round` (`edits`, `touched`, `seen`, `locked`, `regions`, `fact_memo`, `args`, `pn`, `prange`, `memo`, `benvs`, `kept`, `stack`).
- `loadfwd.rs`: `Avail<'a>`, `run_deref`, `pre`, `Pre<'a, 'b>`, `kill_st`, `kill_stops`, `edge_pre`.
- `licm.rs`: `guaranteed_insts`, `run_loop`'s `shel`, `promote`'s `reachers`.
- `slotprom.rs`: `run_lt_inner` (49 sites) + `access` (`ues`/`defs`/`liveins`, `cur`, `sas`, `UNDEFPARAM`).
- `tests/arena_scratch_lint.rs`: enforces no `#![feature(allocator_api|allocator_ext)]` and zero global scratch constructors in registered functions (2/2 pass).

*(Note: `big-vps` measured `d722d841`; `21bb4276` added `slotprom::run_lt_inner` after the `big-vps` build started and passed `slotprom` 22/22 + `arena_scratch_lint` 2/2 locally.)*

## Byte-identity (`big-vps`, `d722d841`, `PLIRON_STEPCACHE=0`)

Normalized `.rcgu.o` member SHA256s (stripping the `-o` crate filename prefix; `lib.rmeta-link` varies independently across identical `mode=0` runs):
- `regex-syntax`: `PLIRON_ARENA=0` vs `PLIRON_ARENA=1` → **16/16 objs, 0 diffs** (determinism control `0` vs `0b`: 16/16, 0 diffs).
- `syn`: `PLIRON_ARENA=0` vs `PLIRON_ARENA=1` → **16/16 objs, 0 diffs**.

## Measurements (`big-vps`, `d722d841`, `PLIRON_STEPCACHE=0`)

### 1. `regex-syntax-0.8.11` (`bumped=287.9 MiB`, `957,618` allocs, `11,776` resets, `max_peak=11.87 MiB`)

5× interleaved A/B (`PLIRON_ARENA=0` vs `1`):
- `PLIRON_ARENA=0`: median **`541.20 MiB`** (`507.70–543.41`), wall **`4156.4 ms`** (`3736.6–5136.0`)
- `PLIRON_ARENA=1`: median **`528.64 MiB`** (`513.27–544.13`), wall **`3846.0 ms`** (`3169.9–5384.5`) (ranges completely overlap)

`PLIRON_ARENA_KEEP_MB` sweep (3× median): `1 MiB` `540.36 MiB`, `2 MiB` `547.65 MiB`, `4 MiB` `520.99 MiB`, `8 MiB` `542.84 MiB`, `16 MiB` `525.16 MiB`.

Stage & thread decomposition (3× median unless noted; `cgu1` telemetry: `276.2 MiB` bumped, `max_peak=9.60 MiB`):

| Configuration | Median RSS (MiB) | Range (MiB) | Wall (ms) | Notes |
|---|---:|---:|---:|---|
| `stock-llvm` | `260.38` | `259.45–261.84` | `3626.9` | baseline |
| `stock-llvm --emit=metadata` | `171.39` | `171.39–171.45` | `370.6` | frontend only |
| `pliron --emit=metadata` | `179.29` | `179.23–179.39` | `376.7` | `+7.90 MiB` dylib |
| `pliron-arena0-cgu1` | `406.86` | `400.57–416.55` | `4394.8` | 1 thread, 1 CGU |
| `pliron-arena1-cgu1` | `419.52` | `415.55–424.01` | `4698.2` | **`+12.66 MiB`** |
| `pliron-arena0-cap1` | `495.00` | `487.81–495.92` | `3504.9` | 1 thread, 16 CGUs (`+88.14` vs `cgu1`!) |
| `pliron-arena1-cap1` | `503.91` | `500.50–505.71` | `3190.2` | **`+8.91 MiB`** |
| `pliron-arena0-def` | `534.73` | `524.86–539.66` | `5445.5` | multi-thread, 16 CGUs |
| `pliron-arena1-def` | `542.06` | `511.91–543.40` | `4802.8` | `+7.33 MiB` |
| `pliron-arena1-k0` | `532.91` | `529.29–544.18` | `2720.5` | `KEEP_MB=0` |

Stage ablation (2× median, `regex-syntax`):

| Configuration | Median RSS (MiB) | Wall (ms) | Delta vs control |
|---|---:|---:|---|
| `full-cgu1` | `412.31` | `4157.6` | control |
| `full-cgu1-a1` | `428.91` | `4232.0` | `+16.60 MiB` |
| `full-cgu1-a1-k0` | `416.83` | `4348.1` | `+4.52 MiB` |
| `no-ir-inline` (`cgu1`) | **`308.84`** | `2351.0` | **`−103.47 MiB`** |
| `no-xcgu` (`cgu1`) | `410.79` | `4242.3` | `−1.52 MiB` |
| `no-iropt` (`cgu1`) | `409.06` | `4169.0` | `−3.25 MiB` |
| `no-clif-pipeline` (`cgu1`) | **`615.11`** | `3568.7` | **`+202.80 MiB`** |
| `opt-level=0-cgu1` | `254.35` | `1184.5` | `−157.96 MiB` |
| `cgu16-def-no-memcache` | `520.11` | `2832.7` | `−6.29 MiB` |
| `cgu16-def-a0` | `526.40` | `2997.0` | control |
| `cgu16-def-a1` | `553.62` | `3199.8` | `+27.22 MiB` |
| `cgu16-def-no-xcgu` | `538.84` | `3722.8` | `+12.44 MiB` |
| `cgu16-def-no-pipe` | **`701.64`** | `2536.7` | **`+175.24 MiB`** |
| `cgu16-def-o0` | `267.31` | `1012.7` | `−259.09 MiB` |

### 2. `syn` (`bumped=766.3 MiB`, `2,856,599` allocs, `54,016` resets, `max_peak=7.69 MiB`)

3× median (`PLIRON_STEPCACHE=0`):

| Configuration | Median RSS (MiB) | Range (MiB) | Wall (ms) | Delta vs `syn-pliron-a0` |
|---|---:|---:|---:|---|
| `syn-stock-llvm` | `516.11` | `515.21–524.45` | `6612.4` | baseline |
| `syn-pliron-a0` | `1043.72` | `1029.89–1048.23` | `8667.7` | control |
| `syn-pliron-a1` | `1107.95` | `1054.88–1124.22` | `8480.9` | **`+64.23 MiB` (`+6.15%`)**, `−2.16%` wall |
| `syn-pliron-a1-k0` | `1067.20` | `1039.56–1102.40` | `8200.2` | **`+23.48 MiB` (`+2.25%`)**, `−5.39%` wall |
| `syn-pliron-no-inline` | **`690.71`** | `675.84–701.14` | `5215.5` | **`−353.01 MiB` (`−33.8%`)** |
| `syn-pliron-no-pipe` | **`1285.99`** | `1232.27–1322.74` | `6269.7` | **`+242.27 MiB` (`+23.2%`)** |
| `syn-pliron-cgu1-a0` | **`704.45`** | `699.81–725.54` | `11549.9` | **`−339.27 MiB` (`−32.5%`)** |
| `syn-pliron-cgu1-a1` | `738.02` | `715.45–740.65` | `11381.3` | **`+33.57 MiB` (`+4.77%`)** vs `cgu1-a0` |

## Why `BumpArena` raised peak RSS

1. **Layering on top of jemalloc**: `BumpArena` retains chunks up to `PLIRON_ARENA_KEEP_MB` (default `4 MiB`) per worker thread *in addition to* jemalloc's own arenas and `tcache`. On `syn` (~16 worker threads), `16 × 4 MiB = 64 MiB` matches the measured `+64.23 MiB` regression; setting `KEEP_MB=0` cut the regression from `+64.23` to `+23.48 MiB`.
2. **No intra-scope reuse**: `with_tls_scope` only rewinds at pass exit, keeping dead grown `Vec`/`HashMap` buffers live for the whole pass (`max_peak` `7.69–11.87 MiB`), whereas jemalloc recycles freed buffers immediately within the same thread's `tcache`.
3. **Wrong target**: `pliron-clif-opt` transient scratch is not what drives the peak RSS gap. The real `MEM` multipliers are identical on both crates:
   - **16 CGUs vs 1 CGU**: `+88.14 MiB` on `regex-syntax` even with `PLIRON_FNPOOL_CAP=1` (1 thread!) and `+339.27 MiB` on `syn`.
   - **IR inlining expansion**: `PLIRON_INLINE=0` saves **`−103.47 MiB`** on `regex-syntax` (`cgu1`) and **`−353.01 MiB`** on `syn`.
   - **Cranelift/regalloc2 working memory on un-shrunk functions**: `PLIRON_PIPELINE=''` explodes RSS by **`+175..+203 MiB`** on `regex-syntax` and **`+242.27 MiB`** on `syn` (`clif-opt` shrinks functions before Cranelift sees them).

## Stabilized `Allocator` API notes (`wg-allocators`, `rustc 1.103.0-nightly`)

- `core::alloc::Allocator`, `Vec::new_in`, `Vec::with_capacity_in`, `Box::new_in`, and `hashbrown 0.17` + `allocator-api2` all work stably with zero `#![feature(...)]`.
- Gaps encountered during real-compiler conversion:
  - `Vec::splice` and `Vec::drain` still require unstable `AllocatorNightly` (worked around via `insert` + `copy_within` + `truncate` in `slotmerge::add_seg`, and `into_iter()` in `slotprom::run_lt_inner`).
  - `std::collections::HashMap::new_in` remains behind `#![feature(allocator_ext)]`.
- On allocator-throughput alone, `syn` showed `-2.2%` wall at `KEEP_MB=4` and `-5.4%` at `KEEP_MB=0` with `16/16` byte-identical objects — confirming bump allocation is sound and slightly faster for scratch, just not an RSS reducer next to jemalloc.
