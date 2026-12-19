# 2026-12-19: `PLIRON_PGO_MEMOP` E2E, PGO Layout Audit, Linux MEM Ceiling, Stable `Allocator` Arena Spike, and `stepcache` Audit

Branch: `haydenflinner/big-ideas-investigation` (`3dfd040a` memop E2E, `220935be` stable `Allocator` arena spike). Nothing landed on `main` yet (memop does not clear the real-app perf bar without post-inline instrumentation; arena spike is a validated mechanism needing pipeline-wide conversion to capture the ceiling).

## 1. `PLIRON_PGO_MEMOP=1` end-to-end (`3dfd040a`)

### Bugs found and fixed during bring-up
1. **Mach-O symbol mangling (`src/cgupool.rs`)**: `__pliron_prof_memop_register` needed `declare_fn_sym(..., Linkage::Import)` like `__pliron_prof_register` so the splice resolves the leading-underscore symbol on Mach-O.
2. **Critical-edge fingerprint drift (`src/cgupool.rs`)**: `pgo::instrument` calls `BasicBlock::new` to split critical edges, altering `fingerprint(ctx, fop)`. Moving `pgo::instrument_memop` *before* `pgo::instrument` ensures gen-time and use-time fingerprints match (`0 stale` across all runs).
3. **Raw parser OOM / `StorageFull` (`tools/pliron-prof/src/lib.rs`)**: `parse_raw_counts` did not skip `MEMHDR_MAGIC` (`PLMHDR01`), misreading 24-byte memop records as 40-byte counter records and allocating gigabytes via `ob.resize(nb, 0)`. Added the skip and extended `raw_memhdr_to_prof_roundtrip` to 2 records (`48 B >= REC_LEN`) asserting `pm.is_empty()`.

### Evidence bar
- **Non-profiled byte identity (`big-vps`, `f11102f2` vs `3dfd040a`)**: **PASS**.
  - Linked `pulldown-cmark` ELF: `7085a560e214751a2a2dd10743829a67545e1eb0bd2ea7d77610ba77cf9a2c3e` (both).
  - `.text` binary: `f27db1556e8945a6aa242da7d7e546dbf3f382486d85475f02c0d944af5d494a` (both).
  - Standalone `--emit=obj`: `b77ad24f4939ede7e2e7d6a59dd5bd12cfbccc417e6e90f62536d120745e3e61` (both).
- **`pgofuzz-memop 0:40` (`big-vps`, `PLIRON_PGO_MEMOP=1` in both gen & use)**: **40/40 PASS** on `gen-output`, `gen-output2`, and `use-output` parity with stock rustc; raw dumps `r1.raw` and `r2.raw` are byte-identical (`cmp -l` empty); sorted `pliron-prof dump` outputs are identical. (`.prof` byte order differs only from pre-existing `HashMap` iteration order in `serialize_all` / `serialize_memop_trailer`.)
- **Isolated AArch64 probe (10M iters, `PLIRON_VERIFY=full`, checksum `146272` all match)**:
  - `cpy_12`: `llvm-pgo` `484.6M` (`bl _memcpy`), `pliron-pgo` `254.5M`, `pliron-pgo-memop` **`175.0M`** (`−31.2%` vs `pliron-pgo`). Emits `cmp x2, #0xc; b.ne slow; ldur x0, [x30]; ldur x30, [x30, #0x4]; str x0, [x23]; stur x30, [x23, #0x4]`.
  - `cpy_24`: `llvm-pgo` `405.7M` (`bl _memcpy`), `pliron-pgo` `204.5M`, `pliron-pgo-memop` **`174.5M`** (`−14.7%` vs `pliron-pgo`).
  - `cpy_0`: `pliron-pgo` `174.4M` → **`84.5M`** (`−51.6%`).
  - `set_16`: `pliron-pgo` `334.5M` → **`134.4M`** (`−59.8%`).
  - `set_64`: `pliron-pgo` `365.5M` → **`134.4M`** (`−63.2%`).
  - (Note: `pliron`'s `black_box` emits `mov x2, #12` rather than LLVM's stack round-trip, so `memop` vs `pliron-pgo` is the apples-to-apples delta.)
- **7-app held-out `callgrind` exact `Ir` (`big-vps`, x86-64; `rust-protobuf` failed plain LLVM build too)**:

| App | `llvm` | `llvm-pgo` (`lpgo/llvm`) | `pliron` | `pliron-pgo` (`pgo/pliron`) | `pliron-pgo-memop` (`50%`) | `memop/pgo` | `memop/lpgo` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `pulldown-cmark` | 49.37M | 44.67M (`0.9048`) | 56.62M | 52.05M (`0.9194`) | 52.05M | `1.0000` (`−4`) | `1.1653` |
| `rust-html-rewriter` | 54.54M | 47.07M (`0.8631`) | 60.98M | 60.28M (`0.9885`) | 60.22M | **`0.9989` (`−64.7k`)** | `1.2793` |
| `blake3-scalar` | 8.16M | 8.14M (`0.9965`) | 8.21M | 8.19M (`0.9970`) | 8.19M | `1.0000` (`−316`) | `1.0065` |
| `blind-sig` | — | — (`0.9852`) | — | — (`0.9943`) | — | `1.0008` (`+30k`) | `1.2743` |
| `regex` | 49.52M | 46.73M (`0.9438`) | 47.21M | 50.03M (`1.0597`) | 50.02M | `0.9998` (`−8.7k`) | `1.0704` |
| `rust-compression` | 42.27M | 37.91M (`0.8968`) | 41.24M | 41.69M (`1.0109`) | 41.69M | `1.0000` (`−1.8k`) | `1.0997` |
| `rust-json` | 52.83M | 43.35M (`0.8205`) | 57.26M | 57.41M (`1.0026`) | 57.62M | **`1.0036` (`+207.6k`)** | `1.3292` |
| **Geomean (7)** | — | **`0.9139`** | — | **`0.9953`** | **`0.9957`** | **`1.0004`** | **`1.1695`** |

- **`PLIRON_PGO_MEMOP_MIN_PCT=90` follow-up**:
  - `pulldown-cmark`: `52,052,831` (`−30` vs `pgo`).
  - `rust-html-rewriter`: `60,218,937` (**`−64,494`**, kept 100% of win).
  - `rust-json`: `57,410,625` (vs `57,617,277` at `50%` and `57,409,669` off — **eliminates 99.5% of the regression**; caused by a `220x20B 190x24B 21x32B` site at `51%` dominance).
- **Why it missed LLVM's `−0.82%` geomean**: `src/cgupool.rs` runs `instrument_memop` *before* `iropt` (even under `PLIRON_PGO_OPT=1`, `pulldown-cmark` still recorded only `30` sites vs LLVM's `56`; `rust-html-rewriter` `79` vs `191`). Callers of `String::push_str` / `copy_nonoverlapping` collapse into one polluted 4-slot table (e.g. `pulldown-cmark`'s `other=103177 8969x7B 10482x3B 420x22B 23934x1B`, hiding `escape_html_scalar`'s `86.9% sz=4` site).
- **Verdict**: Keep `PLIRON_PGO_MEMOP=1` default-off on branch; do not merge to `main`. Next step to unlock the real prize: run memop instrumentation (and `load` matching) *post-inline*, with default `MIN_PCT=90`.

### Post-inline `PLIRON_PGO_MEMOP=1` follow-up (`478c2ddb`, `d67bd99e`)
- Moving `instrument_memop` and `load_memop` into `iropt_head` right after `inline2` jumped site capture by **5×–14×**: `pulldown-cmark` **`425`** sites (vs `30`; `m.raw` had **`710`** total sites and captured `escape_html_scalar`'s exact **`36,842 / 42,391 = 86.9% sz=4`**, plus `6589x1B`, `2824x6B`, `2824x7B`), `rust-html-rewriter` **`456`** (vs `79`), `regex` **`1,043`** (vs `246`), `rust-compression` **`706`**, `rust-json` **`690`**.
- **7-app sweep under default `PLIRON_PGO_INLINE=1` (`MIN_PCT=90`, `big-vps` `callgrind`)**: geomean `1.0002` because `PLIRON_PGO_HOT`/`XCGU` caused `use`'s `inline2` to differ from `gen`'s `sites.len()`, yielding `hinted = 0` on `pulldown-cmark` and `rust-html-rewriter` (while `rust-json`/`regex`/`rust-compression` matched 11/9/13 fns).
- **Controlled proof with matching `inline2` (`PLIRON_PGO_INLINE=0`, `MIN_PCT=80`, `big-vps` `callgrind`) — 3/3 wins, 0 regressions**:
  - **`pulldown-cmark`**: `56,330,153 → 55,972,883` (**`−357,270` / `−0.63%`** from 1 site: `escape_html_scalar` `86.9% sz=4`).
  - **`rust-html-rewriter`**: `62,281,129 → 62,248,709` (**`−32,420` / `−0.05%`**, 1 site hinted).
  - **`rust-json`**: `57,348,658 → 57,348,466` (**`−192` / `0.00%`**, 21 sites hinted).
- **Exact fix needed to combine with `PLIRON_PGO_INLINE=1`**: run `load_memop` on a pre-`PGO_HOT` plain-inline pass (or carry origin keys `(callee_sh, local_idx)` across `inline::run`) with default `MIN_PCT=80`. (Also update `pliron-prof dump` to print `mm` entries even when `fp_post != fp_pre`.)

### Aligned post-inline `PLIRON_PGO_MEMOP=1` + accidental blockbuster (`a44431f4`)
- Cherry-picked `2cf7c389` (stepcache soundness fixes) onto `origin/main` as **`bd2c4bec`**.
- Implemented `st.pgo_inline_suppress`: run plain `inline`/`inline2` without PGO thresholds first, run `pgo::load_memop` (default `MIN_PCT=80`), then re-run `inline`/`inline2` with full PGO thresholds (`inline.rs` propagates `st.memop_hints` onto cloned intrinsics). Updated `pliron-prof dump` to print post-inline `memop-only` entries (`35` active lines on `pulldown-cmark`, `31` on `rust-html-rewriter`).
- Profile-honesty check: if a pre-`PGO_HOT` callee `F` has divergent caller sizes, its aggregated profile fails `MIN_PCT=80` and abstains; if dominant (`>= 80%`), clones carry the guarded `if n == hot_sz` fast path safely to every caller.
- **7-app `callgrind` exact `Ir` (`big-vps`, x86-64, default `PLIRON_PGO_INLINE=1`, all 21 runs `ok=True`)**, separating plain-before-PGO inline order (`nohint`, `MIN_COUNT=999999999`) from pure memop specialization (`memop/nohint`):

| App | `pgo` | `nohint` (`nohint/pgo`) | `memop` (`MIN_PCT=80`) | `memop/nohint` (pure) | `memop/pgo` (total) |
|---|---:|---:|---:|---:|---:|
| `pulldown-cmark` | 52.05M | 50.61M (`0.9722`, `−1.45M`) | **50.25M** | **`0.9930` (`−356.7k`)** | **`0.9654` (`−1.80M`)** |
| `rust-html-rewriter` | 60.28M | 59.12M (`0.9808`, `−1.16M`) | **59.07M** | **`0.9990` (`−58.4k`)** | **`0.9798` (`−1.22M`)** |
| `blake3-scalar` | 8.19M | 8.19M (`1.0000`, `−0.3k`) | 8.19M | `1.0003` (`+2.6k`) | `1.0003` (`+2.3k`) |
| `blind-sig` | 39.13M | 39.09M (`0.9991`, `−33.5k`) | **39.04M** | **`0.9987` (`−52.8k`)** | **`0.9978` (`−86.3k`)** |
| `regex` | 50.03M | 47.74M (`0.9541`, `−2.29M`) | **47.74M** | `1.0000` (`−1.5k`) | **`0.9541` (`−2.30M`)** |
| `rust-compression` | 41.69M | 40.98M (`0.9829`, `−712.5k`) | **40.98M** | `1.0000` (`−0.1k`) | **`0.9829` (`−712.6k`)** |
| `rust-json` | 57.07M | 54.62M (`0.9571`, `−2.45M`) | **54.62M** | `1.0000` (`+0.3k`) | **`0.9571` (`−2.45M`)** |
| **Geomean (7)** | — | **`0.9779` (`−2.21%`)** | — | **`0.9987` (`−0.13%`)** | **`0.9766` (`−2.34%`)** |

- **Two independent, landable findings**:
  1. **Two-phase plain-before-PGO inlining (`nohint/pgo = 0.9779`, `−2.21%` geomean, 0 regressions)** — the `nohint` control caught that running plain `inline`/`inline2` *before* `PLIRON_PGO_COLDSITE` / `PLIRON_PGO_HOT` recovers `regex −4.59%`, `rust-json −4.29%`, `pulldown-cmark −2.78%`, `rust-html-rewriter −1.92%`, `rust-compression −1.71%` (over a quarter of the entire `8.1`-pt x86-64 PGO instruction gap vs `llvm-pgo`). Split this out as its own knob/commit for `main`.
  2. **Pure `PLIRON_PGO_MEMOP=1` (`memop/nohint = 0.9987`, `−0.13%` geomean)** — clean, honest win on top (`pulldown-cmark −356.7k`, `rust-html-rewriter −58.4k`, `blind-sig −52.8k`, zero meaningful regressions). Combined `memop/pgo = 0.9766` (`−2.34%` geomean).

## 2. PGO block-placement audit

- **Gap**: On the 7 apps above (`callgrind` exact `Ir`), `pliron-pgo/pliron = 0.9953` vs `llvm-pgo/llvm = 0.9139` (**8.1 pts** exact instructions; `rust-json` `18.2` pts, `rust-html-rewriter` `12.5` pts, `regex` `11.6` pts, `rust-compression` `11.4` pts).
- **`layout_score.py` (`pliron-pgo`) — unrotated loop latches dominate all 4 hot apps**:
  - `pulldown-cmark`: `0.496` transfers/block vs floor `0.005` (`65.52M` / `65.89M` taken jumps backward — `scan_containers` alone reports `64.51M` backward jumps + `64.60M` branches).
  - `rust-html-rewriter`: `0.427` vs floor `0.216` (`0.68M` / `1.09M` = `62%` backward).
  - `regex`: `0.397` vs floor `0.272` (`0.40M` / `0.42M` = `95%` backward).
  - `rust-json`: `0.447` vs floor `0.051` (`3.02M` / `3.12M` = `96.8%` backward — `Post::serialize` alone `2.80M` vs floor `8,136`).
- **`PLIRON_PLACE_ROT=1` A/B**:
  - `pulldown-cmark`: `52,052,861 → 52,049,790` (`−3.1k`), `scan_containers` unchanged (`64.51M`).
  - `rust-html-rewriter`: `60,283,431 → 60,278,894` (`−4.5k`), taken jumps `1.09M → 0.90M` (`unrotated 0.68M → 0.41M`), transfers/block `0.427 → 0.420`.
  - `rust-json`: `57,409,669 → 57,365,005` (`−44.7k` / `−0.08%`), `Post::serialize` unchanged (`2.80M`).
- **Root causes found in `vendor/cranelift-codegen/src/machinst/placement.rs`**:
  1. `PLIRON_PLACE_DEBUG=1` on `scan_containers` shows loop `(36, 7, 4096.0)` hitting `SCALE_CAP = 4096.0` with an empty header block `b36` skipped during emit, preventing `PLIRON_PLACE_ROT` from rotating it and inflating its synthetic `layout_score` weight by `4096x`.
  2. `placement::analyze` uses block counts rather than measured edge counts (`cap = counts[b]` can clamp a hot multi-pred merge target equally with a cold arm), and drops the entire branch back to static guesses whenever any single successor lacks a count (e.g. pass-created blocks).
  3. The `8.1`-pt exact-instruction gap vs `llvm-pgo` (`rust-json`, `rust-html-rewriter`, `regex`) is larger than placement alone explains — layout moves taken-branch cost (cycles/IPC), not most of the instruction delta; PGO inlining / cold-site / loop / memop specialization remain the primary instruction drivers.

## 3. Linux MEM ceiling probe (`big-vps`, x86-64, `regex-syntax`)

`nm -D librustc_driver*.so` confirms Linux `rustc` imports `malloc@GLIBC_2.2.5` (no `_rjem_mallctl`), and `pliron-je-default` (`452.1 MiB`) matches `pliron-default` (`454.6 MiB`), confirming static jemalloc with 10 s decay.

| Config | Peak RSS (MiB) | vs `llvm-stock` | vs `pliron-default` | Wall | vs `pliron-default` |
|---|---:|---:|---:|---:|---:|
| `llvm-stock` | 254.9 | `1.000x` | — | `2.03s` | — |
| `pliron-default` | 454.6 | `1.783x` | `1.000x` | `2.87s` | `1.000x` |
| `pliron-je-default` | 452.1 | `1.773x` | `−0.6%` (`−2.5 MiB`) | `2.91s` | `+1.4%` |
| **`pliron-je-decay100`** | **392.5** | **`1.540x`** | **`−13.7%` (`−62.1 MiB`)** | **`2.99s`** | **`+4.2%`** |
| `pliron-je-decay0` | 355.4 | `1.394x` | `−21.8%` (`−99.2 MiB`) | `3.24s` | `+12.9%` |
| **`pliron-je-narena2`** | **346.3** | **`1.358x`** | **`−23.8%` (`−108.3 MiB`)** | `3.26s` | `+13.6%` |
| `pliron-mimalloc` | 432.4 | `1.696x` | `−4.9%` (`−22.2 MiB`) | `2.91s` | `+1.4%` |
| `pliron-mimalloc-p0` | 446.3 | `1.751x` | `−1.8%` (`−8.3 MiB`) | `2.86s` | `−0.3%` |
| `pliron-mi-eager` | 431.4 | `1.692x` | `−5.1%` (`−23.2 MiB`) | `2.93s` | `+2.1%` |
| `pliron-cgu1` | 408.3 | `1.602x` | `−10.2%` (`−46.3 MiB`) | `4.51s` | `+57.1%` |

**Verdict**: **54.2% of the entire Linux `pliron` vs `llvm` RSS gap on `regex-syntax` (`108.3 / 199.7 MiB`) is allocator dirty-page retention.** `dirty_decay_ms:100,muzzy_decay_ms:100` reclaims `62.1 MiB` (`31%` of gap) at `< 5%` wall cost (`+4.2%`). `decay0` / `narena2` reclaim `99–108 MiB`, paying `+12.9–13.6%` wall specifically for `madvise` + page-fault churn — which a pipeline-wide per-worker bump arena avoids by recycling hot pages.

## 4. Stable `Allocator` API arena spike (`220935be`)

### Static transient allocation census
- `pliron-clif-opt/src`: **2,419 sites** (`1,170` maps/sets, `1,249` vecs). Top 8: `slotmerge.rs` (182), `licm.rs` (175, 169 maps/sets), `clifpeep.rs` (154), `jumpthread.rs` (143), `punroll.rs` (143), `loadfwd.rs` (134), `loopvec.rs` (109), `slp.rs` (109).
- `pliron-ir-opt/src`: **752 sites** (`246` maps/sets, `506` vecs).
- `pliron-clif-lower/src`: **325 sites** (`106` maps/sets, `219` vecs).

### `wg-allocators` dogfood findings on `rustc 1.101.0-nightly` (`nightly-2026-10-22`)
- `core::alloc::Allocator`, `Vec::new_in`, and `Box::new_in` **compile stably** with zero `#![feature(...)]`.
- `std::collections::HashMap::new_in` is still gated behind **`#![feature(allocator_ext)]` (#163177)**, forcing an `allocator-api2` bridge to `hashbrown 0.17` (`ArenaMap` / `ArenaSet` sharing the exact same bump slab).
- `VecDeque` and `cranelift_codegen::entity::SecondaryMap` also lack stable custom-allocator constructors (worked around with `ArenaVec` + head index).

### Spike prototype & measurement (`slotmerge::propagate` + `pipeline.rs` `reset_tls()`)
- Tests: `arena` **2/2 passed**, `slotmerge` **4/4 passed**.
- Telemetry (`PLIRON_ARENA=1 PLIRON_ARENA_STATS=1 PLIRON_TRACE=pliron::arena`, `regex-syntax`): `resets=512 allocs=8940 bumped=3.5MiB max_peak=0.14MiB`.
- 5 interleaved rounds on `big-vps` (`regex-syntax`, x86-64):
  - `PLIRON_ARENA=0`: median RSS **`439.3 MiB`** (`430.9–451.6`), median wall **`3.20s`**.
  - `PLIRON_ARENA=1`: median RSS **`432.0 MiB`** (`422.6–455.3`), median wall **`3.11s`** (`−7.3 MiB` / `−1.7%`, within noise; wall flat).
- **Verdict**: Mechanism validated cleanly on stable `Allocator` at zero wall cost, but a single pass moves only `3.5 MiB` of bumped churn. Capturing the `99–108 MiB` ceiling requires **pipeline-wide** scratch conversion (starting with `slotmerge` bulk tables, `loadfwd::Avail`, `licm`, `clifpeep`, `jumpthread`, `punroll`, `loopvec`, `slp`) or a worker-scoped slab/allocator covering Cranelift + `clif-opt`.

## 5. Cross-run `stepcache.rs` static soundness audit

Static audit of `pliron-clif-opt/src/stepcache.rs` and `pliron-clif-opt/build.rs`:
1. **Soundness gap (pipe-level)**: `p.dbg_slots` (read by `slotprom` at `pipeline.rs:2603`) is not hashed in `fn_inputs`. `-g` vs non-`-g` builds sharing a disk cache can collide.
2. **Soundness gap (pipe-level)**: `p.isa.flags()` / `p.isa.endianness()` / CPU feature flags (read directly by `egraph_pass`, `eliminate_unreachable_code`, `memcmpk`) are not hashed in `fn_inputs` (only `target`, 3 `tcfg` fields, `simd`, `cmp64`, `has_eh`). Different `-Ctarget-cpu` / `is_pic` / endianness builds can collide.
3. **Soundness gap (`PLIRON_STEPENTRIES=1`)**: per-step `in_hash` only covers `(stencil, params, derived)`, missing intra-pipeline mutations to `site_facts`, `slots_merged`, `lifetimes`, and `edge_kills` when an earlier step's variant flips.
4. **Cross-run invalidation**: `pliron-clif-opt/build.rs` hashes `git rev-parse HEAD` into `PLIRON_BUILD_ID`, invalidating the entire disk cache on non-compiler commits (docs/harness).
5. **Concurrency**: `store()` writes to a shared `path.with_extension("tmp")` rather than a pid/tid-unique temp file.
6. **Hit rate / doc drift**: `region_nn` is not seeded in `region_reps` (falls back to raw arena ordinal, splitting keys across CGUs); `stepcache.rs:194` comment still states `PLIRON_MEMCACHE` is default-on.

### Fixed in `2cf7c389` (ready to cherry-pick onto `main`)
Items 1, 2, 3, 5, and 6 above are fixed in `pliron-clif-opt/src/stepcache.rs` with 3 passing key-drift regression tests (`fn_inputs_tracks_dbg_slots_and_isa_flags`, `step_state_hash_tracks_intra_pipeline_mutations`, `store_writes_and_roundtrips_without_leaving_tmp`), verified on both macOS and `big-vps` x86-64. Item 4 (`PLIRON_BUILD_ID` hashing `git rev-parse HEAD` in `build.rs`) remains untouched as a follow-up.

### Arena scaling kit (`d67bd99e`)
- Guardrail lint: `pliron-clif-opt/tests/arena_scratch_lint.rs` (**2/2 passed** on macOS and `big-vps` x86-64).
- Conversion guide for `mem-siz`: `docs/arena-conversion-guide.md`.
