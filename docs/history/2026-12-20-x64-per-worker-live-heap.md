# x64 per-worker live-heap attribution and `PLIRON_COLMAP_HASH` (`2026-12-20`)

Post-zigzag (`662fece0`), the remaining x64 MEM gap scales with concurrency
(`syn` decay-zero `+259 MiB` at `8/8`, near-parity at `1/1`). This note
attributes the live heap on `syn` and `regex-automata` at fixed concurrency
(`-C codegen-units=4`), ranks the top allocation sources by **live bytes**,
rules out `regalloc2::Ctx` / `TLS_CLCTX` retention, and lands the #1 lever as
default-off `PLIRON_COLMAP_HASH=1`.

Baseline revision: `2ea03004` (`x86_64-linux`, `big-vps`, release dylib).
All decay-zero runs set `MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0` in the
outer environment.

## 1. `cgu-4` decay-zero knob matrix (`harness/memattr.py`, 2 runs)

### `syn` `cgu-4`

| variant | med RSS (MiB) | range (MiB) | wall (ms) | Δ vs `cgu-4` (MiB) | size (KB) |
|---|---:|---:|---:|---:|---:|
| `stock-cgu4` | 336.2 | 336.2–336.3 | 6028 | — | 827.8 |
| `cgu-4` (default) | 439.8 | 435.5–444.2 | 5890 | — (`+103.6`, `1.308×`) | 859.6 |
| `cgu4-in0` (`PLIRON_INLINE=0`) | 399.0 | 398.0–399.9 | 4640 | −40.8 | 572.9 |
| `cgu4-par1` (`PLIRON_PAR=1`) | 431.9 | 429.3–434.5 | 6220 | −7.9 | — |
| `cgu4-fp1` (`PLIRON_FNPOOL_CAP=1`) | 436.6 | 436.0–437.2 | 9638 | −3.2 | — |
| `cgu4-eg0` (`PLIRON_COMPILE_EGRAPH=0`) | 440.4 | — | 7269 | +0.6 | — |
| `cgu4-fp0` (`PLIRON_FNPOOL_CAP=0`) | 441.5 | — | 8972 | +1.7 | — |
| `cgu4-xf0` (`PLIRON_XFACTS=0`) | 442.7 | — | 6749 | +2.9 | — |
| `cgu4-ic0` (`PLIRON_IRCOMPACT=0`) | 444.6 | — | 6202 | +4.8 | — |
| `cgu4-cgupar0` (`PLIRON_CGUPAR=0`) | 446.3 | — | 9355 | +6.5 | — |
| `cgu4-sc0` (`PLIRON_STEPCACHE=0`) | 447.7 | — | 11253 | +7.9 | — |
| `cgu4-inf1` (`INFLIGHT=1,ACAP=1`) | 453.4 | — | 13817 | +13.6 | — |
| `cgu4-pipe0` (`PLIRON_PIPELINE=`) | 460.8 | — | 7401 | +21.0 | 1128.2 |
| `cgu4-lf0` (`PLIRON_LOWERFREE=0`) | 462.7 | — | 8085 | +22.9 | — |

### `regex-automata` `cgu-4`

| variant | med RSS (MiB) | range (MiB) | wall (ms) | Δ vs `cgu-4` (MiB) | size (KB) |
|---|---:|---:|---:|---:|---:|
| `stock-cgu4` | 400.6 | 399.5–401.6 | 5710 | — | 513.5 |
| `cgu-4` (default) | 499.1 | 498.5–499.6 | 7459 | — (`+98.5`, `1.246×`) | 765.2 |
| `cgu4-in0` (`PLIRON_INLINE=0`) | 465.9 | 465.7–466.1 | 4551 | −33.2 | 619.7 |
| `cgu4-par1` (`PLIRON_PAR=1`) | 498.9 | 496.0–501.8 | 6013 | −0.2 | 765.2 |
| `cgu4-fp1` (`PLIRON_FNPOOL_CAP=1`) | 499.2 | 498.5–500.0 | 7141 | +0.1 | 765.2 |
| `cgu4-lf0` (`PLIRON_LOWERFREE=0`) | 496.3 | 494.8–497.8 | 5211 | −2.8 | 765.2 |
| `cgu4-ic0` (`PLIRON_IRCOMPACT=0`) | 520.2 | 515.6–524.9 | 6216 | +21.1 | 765.2 |
| `cgu4-inf1` (`INFLIGHT=1,ACAP=1`) | 543.9 | 543.9–543.9 | 9966 | +44.8 | 765.2 |

Most of the `cgu-4` gap is **per-CGU live state**, not concurrency:
`PLIRON_CGU_INFLIGHT=1` actually raises RSS (`+13.6 MiB` `syn`, `+44.8 MiB`
`regex-automata`) by holding parked CGUs in memory longer.

## 2. `valgrind --tool=massif --pages-as-heap=yes`

Ran on `syn -O -C codegen-units=4` (decay-zero, `--trace-children=yes
--ignore-fn=_dl_map_object_deps --depth=16`):

- **pliron** peak snapshot 55: `2226.9 MiB` virtual (`1259.9 MiB` libc `mmap`,
  of which `1025.5 MiB` jemalloc extents including `64+56+48+40+32+28+24 = 292 MiB`
  large contiguous chunks, `122.1 MiB` pthread stacks, `92.1 MiB` `memmap2`
  metadata; `964.1 MiB` `ld-linux` dylib mmaps).
- **stock** peak: `1496.2 MiB` virtual (`614.2 MiB` libc `mmap`, of which
  `488.0 MiB` jemalloc, `110.0 MiB` pthread stacks; `879.1 MiB` `ld-linux`).

Because `bin/rustc` is stripped and statically links jemalloc with
`config.stats: false` / `config.prof: false`, massif cannot unwind past
jemalloc's `mmap` caller (`0x4036F98: ???`). Exact live-byte attribution was
therefore measured directly inside the backend with temporary Linux
`/proc/self/status` (`VmRSS`/`VmHWM`) marks plus container-level capacity/len
reports.

## 3. Exact live-heap decomposition (`VmRSS` + container dumps)

### `regalloc2::Ctx` / `TLS_CLCTX` retention probe (`PLIRON_FRESH_CLCTX=1`)

Resetting `wcl = cranelift_codegen::Context::new()` after every function in
`fn_worker` and skipping `TLS_CLCTX` retention in `with_tls_clctx`:

| case | reuse (default) | fresh per fn | Δ RSS | wall (ms) |
|---|---:|---:|---:|---:|
| `syn cgu-4` | 460.2 MiB | 465.4 MiB | +5.2 MiB | 7501 → 7703 |
| `syn cgu-16` | 549.0 MiB | 554.7 MiB | +5.7 MiB | 8276 → 8341 |
| `regex-automata cgu-4` | 499.8 MiB | 498.3 MiB | −1.5 MiB | 7713 → 8555 |

**Verdict: ruled out.** `cranelift_codegen::Context` / `regalloc2::Ctx` reuse
is not a live-heap leak; dropping it increases churn/RSS on `syn` and adds
`+11%` wall time on `regex-automata`.

### Phase-by-phase `VmRSS` drops (`syn` and `regex-automata` `cgu-4`, decay-zero)

- `stageA+` (before pliron optimizes CGU 0): `syn` `331 MiB` (peak `455–471 MiB`),
  `regex-automata` `419 MiB` (peak `496–499 MiB`). On `regex-automata`, `VmRSS`
  drops from `468 → 265 MiB` at `573 ms` (`cgu.1` publish) once rustc finishes
  frontend/MIR submission.
- `lower-pre-free → lower-post-free` (`ctx_slot.release()`, `PLIRON_LOWERFREE`):
  - `syn`: `cgu.0` −20, `cgu.3` −43, `cgu.1` −40, `cgu.2` −42 (`~145 MiB` sum).
  - `regex-automata`: `cgu.1` −17, `cgu.0` −48, `cgu.2` −39, `cgu.3` −56 (`~160 MiB` sum).
- `phaseC-pre-drop → phaseC-post-drop` (`drop(jobs)` + `drop(shared)`):
  - `syn`: `cgu.0` −20, `cgu.3` −14, `cgu.2+1` −26 (`~60 MiB` sum).
  - `regex-automata`: `cgu.1` −4, `cgu.2` −9, `cgu.0` −14, `cgu.3` −25 (`~52 MiB` sum).
- `finishb-post-lower → doneB-post-st` (`drop(job.parts.st)`):
  - `syn`: `cgu.0` −16, `cgu.3` −31, `cgu.2+1` −54 (**`~101 MiB` sum**).
  - `regex-automata`: `cgu.1` −6, `cgu.0` −60, `cgu.2` −6, `cgu.3` −45 (**`~117 MiB` sum**).
  - End of `doneB`: `syn` `167–171 MiB`, `regex-automata` `177–179 MiB`.

### Top 3 live-heap sources (ranked by live bytes at `cgu-4`)

1. **`State`'s `ColMap::idx: Vec<u32>` sparse index waste — `96.7 MB` (`syn`) / `112.3 MB` (`ra`)**
   Per-field `State::mem_detail()` right before `drop(job.parts.st)`:
   - `syn cgu-4`: `cgu.0` `17.2 MB` (`idx=12.3, val=4.9`), `cgu.1` `34.3 MB`
     (`idx=26.4, val=7.9`), `cgu.2` `37.3 MB` (`idx=28.2, val=9.0`), `cgu.3`
     `38.7 MB` (`idx=29.8, val=8.9`). Total **`127.5 MB`** (`idx=96.7 MB`,
     **75.8%**).
   - `regex-automata cgu-4`: `cgu.0` `43.5 MB` (`idx=34.4, val=9.1`), `cgu.1`
     `8.8 MB` (`idx=6.4, val=2.5`), `cgu.2` `38.4 MB` (`idx=31.1, val=7.3`),
     `cgu.3` `50.6 MB` (`idx=40.4, val=10.2`). Total **`141.3 MB`**
     (`idx=112.3 MB`, **79.5%**).
   - Root cause: `ColMap::insert` resizes a flat `Vec<u32>` to the full
     `Context` ordinal span (`~250k–372k` entries) for all ~37 `ColMap`/`ColSet`
     fields in `State` (`ColSet` is `ColMap<K, ()>`). Extreme examples:
     - `syn cgu.1`: `rmw` has `n=4` entries and `0.8 MB` of `idx` (`200 KB/entry`).
     - `ra cgu.3`: `rmw` has `n=134` entries and `1.3 MB` of `idx` (`10 KB/entry`).
     - `syn cgu.3`: `expect` `n=406` (`1.0 MB`), `escape_copies` `n=1547` (`1.9 MB`).
   - **Estimated reduction**: replacing `idx` with a power-of-2 open-addressed
     Fibonacci-hash `Vec<u32>` shrinks `96.7–112.3 MB → ~2–3 MB`, cutting an
     estimated **45–80 MiB** at `cgu-4` (decay-zero) and even more under default
     jemalloc (eliminating large-size-class reallocation churn).

2. **`pliron::Context` IR arenas — `~153 MB` live peak cap (`syn cgu-4`), `~14–19 MiB` reclaimable**
   `Context::mem_detail()` at `publish` (`sizes: op=88B [raw=72], blk=120B
   [raw=104], ul=24B, ol=24B, bl=24B, loc=16B, id=24B`):
   - `syn cgu-4`: `449,268` live ops (`loc=0` on 100%, `regions>0` on only
     `6,279` = 1.4%); `117,161` live blocks (`loc=0` on 100%, `attributes=0`
     on 100%, `label=None` on 71.2%).
   - `ra cgu-4`: `467,597` live ops (`loc=0` on 100%); `108,418` live blocks
     (`loc=0` on 100%, `attributes=0` on 100%).
   - **Estimated reduction**: out-of-lining `CompactLoc` (16 B, empty without
     `-g`), `regions` (8 B), and block `label` (24 B) saves `~14–19 MiB` on
     `cgu-4` (not pursued yet; `Located` trait takes `&self` without `ctx`).

3. **Remaining `State` entries (`val = 29–31 MB`) retained past `free_ctx`, plus `jobs` (`52–60 MB` sum)**
   - After `PLIRON_COLMAP_HASH`, `State` retains `~7.5 MB/CGU` across `finish_jobs`
     (3–4 s after `Context` is dropped). `lower.rs` below line 3226 only reads
     `st.dbg` (`None` under `free_ctx`), `st.funcs` (only for `PLIRON_FNORDER=1`),
     `st.prof` (only for `PLIRON_FNORDER=pgo`/`PLIRON_FNORDER_FILE`),
     `st.loadfwd`/`st.jumpthread`, and `st.asm` (after return).
   - **Estimated reduction**: `State::shed_after_phase_a()` saves an additional
     `~15–22 MiB` live RSS across overlapping CGUs.

## 4. `PLIRON_COLMAP_HASH=1` (default-off) measurements

Implemented in `vendor/pliron/src/cols.rs` (`cols::set_compact`, called from
`src/lib.rs::codegen_crate` when `PLIRON_COLMAP_HASH=1`). Latches per map on
construction; uses Fibonacci hashing over `k.ord()` with power-of-2 open
addressing, load factor ≤ 0.5, backward-shift deletion (no tombstones),
`retain` rehash/shrink (with `shrink_to_fit` when capacity ≥ 4× needed),
stale-key version replacement parity, and ordinal-sorted `ordered()`
iteration. Unit test: `pliron-ir-opt::state::tests::colmap_compact_matches_dense`.

### `DECAY-0` (`MALLOC_CONF=dirty_decay_ms:0,muzzy_decay_ms:0`, 2 runs, `big-vps`)

| crate | CGUs | stock | `dense` | `PLIRON_COLMAP_HASH=1` | Δ RSS | ratio | Δ wall | rlib |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `syn` | 1 | 309.8 M | 415.8 M (1.342×) | **362.5 M** | **−53.3 M** | **1.170×** | −0.9% | `EQ` |
| `syn` | 4 | 336.1 M | 448.2 M (1.334×) | **401.0 M** | **−47.2 M** | **1.193×** | −3.9% | `EQ` |
| `syn` | 8 | 355.7 M | 520.7 M (1.464×) | **454.7 M** | **−66.0 M** | **1.278×** | +3.7% | `EQ` |
| `syn` | 16 | 359.4 M | 551.6 M (1.535×) | **512.9 M** | **−38.7 M** | **1.427×** | −31.1% | `EQ` |
| `regex-automata` | 1 | 375.0 M | 464.6 M (1.239×) | **431.5 M** | **−33.1 M** | **1.151×** | −1.9% | `EQ` |
| `regex-automata` | 4 | 401.5 M | 506.4 M (1.261×) | **456.1 M** | **−50.3 M** | **1.136×** | −20.9% | `EQ` |
| `regex-automata` | 8 | 417.3 M | 565.1 M (1.354×) | **510.5 M** | **−54.6 M** | **1.224×** | −14.4% | `EQ` |
| `regex-automata` | 16 | 406.0 M | 655.5 M (1.615×) | **606.4 M** | **−49.0 M** | **1.494×** | −24.5% | `EQ` |

### `DEFAULT-ALLOC` (stock jemalloc decay, 2 runs, `big-vps`)

| crate | CGUs | stock | `dense` | `PLIRON_COLMAP_HASH=1` | Δ RSS | ratio | Δ wall | rlib |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `syn` | 1 | 325.2 M | 537.1 M (1.651×) | **488.4 M** | **−48.7 M** | **1.502×** | +10.1% | `EQ` |
| `syn` | 4 | 425.5 M | 664.6 M (1.562×) | **582.1 M** | **−82.5 M** | **1.368×** | −9.5% | `EQ` |
| `syn` | 8 | 469.1 M | 794.0 M (1.693×) | **655.4 M** | **−138.6 M** | **1.397×** | −0.3% | `EQ` |
| `syn` | 16 | 414.6 M | 715.5 M (1.726×) | **640.5 M** | **−74.9 M** | **1.545×** | +8.2% | `EQ` |
| `regex-automata` | 1 | 387.2 M | 643.3 M (1.661×) | **567.0 M** | **−76.2 M** | **1.464×** | +11.3% | `EQ` |
| `regex-automata` | 4 | 419.0 M | 749.1 M (1.788×) | **666.5 M** | **−82.6 M** | **1.591×** | +15.6% | `EQ` |
| `regex-automata` | 8 | 439.7 M | 814.5 M (1.852×) | **725.0 M** | **−89.5 M** | **1.649×** | −12.6% | `EQ` |
| `regex-automata` | 16 | 423.8 M | 835.8 M (1.972×) | **754.6 M** | **−81.2 M** | **1.781×** | +6.8% | `EQ` |

Note on wall time: `big-vps` load average was `17.22` during `DEFAULT-ALLOC`
and the interleaved 4-pair check (`regex-syntax cgu-4`: `444.3 → 409.4 MiB`,
`−34.9 MiB`, `−2.7%` wall; `syn cgu-4`: `640.5 → 552.4 MiB`, `−88.1 MiB`,
`+12.2%` wall `[8075–9899]` vs `[9104–10505]`; `ra cgu-4`: `733.9 → 657.5 MiB`,
`−76.4 MiB`, `+26.6%` wall `[6506–10100]` vs `[7665–10216]`). In
`PLIRON_TIMING=1` on `syn cgu-1`, Cranelift's own `emit:Register allocation`
(`2224 → 2603 ms`, which does not touch `ColMap`) swung similarly, and
`*compile*` swung `5314 → 2947 ms`.

## 5. Verdict & next steps

- **Landed and flipped default-on (`DEFAULT_ON`)**: `PLIRON_COLMAP_HASH` after
  the `hyb64` optimizations (see section 6 below).

## 6. Follow-up: `hyb64` CPU fix, `DEFAULT_ON` flip, `PLIRON_LOWERFREE_STATE`, and `jobs`/`CompactLoc` reconciliation

### 6.1 Eliminating `PLIRON_COLMAP_HASH` lookup overhead (`hyb64`)

The initial `u32` hash table (`b2e00aa6`) regressed macOS ARM64 CPU `+3.0%` to
`+10.2%` and retired instructions up to `+7.20%` (`ra cgu-4`), `+3.82%`
(`syn cgu-1`). Four targeted fixes eliminated the regression completely:

1. Added `ColMap::{iter_unordered,values_unordered}` (`vendor/pliron/src/cols.rs`)
   for 8 unordered `FxHashSet` collectors across `pliron-ir-opt` and `src/cgupool.rs`.
2. Replaced `idx: Vec<u32>` hash slots with packed **`hslots: Vec<u64>`**
   (`((ord as u32 as u64) << 32) | (1 + pos as u64)`), so misses never chase
   into `ents` (e.g. ~200 B `CallInfo`).
3. Fixed `pliron-clif-opt/src/stepcache.rs:873` to iterate/sort only the
   function's `reps.keys()` by ordinal instead of scanning and sorting the
   entire CGU's `region_parent` table per function (`syn cgu-1` improved
   `84.70G -> 80.54G` in `hash64` and `81.03G -> 79.58G` in `dense`).
4. Kept the 3 hottest `State` maps (`calls`, `intrinsics`, `invokes`, ~3.6 MB
   dense total) explicitly `ColMap::new_dense()` in `src/context.rs`.

Result on macOS ARM64 (3 interleaved pairs, `/usr/bin/time -l`):

| crate | CGUs | Δ RSS | Δ wall | Δ CPU | Δ insns |
|---|---:|---:|---:|---:|---:|
| `regex-syntax` | 4 | −16.2 M | −3.3% | −0.4% | **+0.06%** |
| `syn` | 1 | −36.3 M | +6.4% | +5.2% | **+0.19%** |
| `syn` | 4 | −31.0 M | +3.8% | +1.7% | **+0.21%** |
| `syn` | 16 | −39.8 M | +1.2% | +1.4% | **+0.05%** |
| `ra` | 4 | −50.7 M | −3.4% | −2.1% | **+0.05%** |
| `ra` | 16 | −40.8 M | −4.0% | −2.2% | **+0.24%** |

Result on `big-vps` x86-64 (`hyb64` vs `dense`, 2 runs, **16/16 byte-identical
rlibs `EQ`**):

| crate | CGUs | `DECAY-0` `dense → hyb64` | Δ RSS | `DEFAULT-ALLOC` `dense → hyb64` | Δ RSS | `DEFAULT-ALLOC` Δ CPU |
|---|---:|---|---:|---|---:|---:|
| `regex-syntax` | 4 | `295.0 → 284.7 M` | −10.3 M | `431.9 → 411.5 M` | −20.4 M | +2.0% |
| `syn` | 1 | `415.1 → 370.3 M` | −44.8 M | `541.9 → 495.2 M` | −46.8 M | −1.1% |
| `syn` | 4 | `451.4 → 403.7 M` | −47.6 M | `632.9 → 590.8 M` | −42.0 M | −8.6% |
| `syn` | 8 | `501.5 → 460.2 M` | −41.2 M | `754.5 → 682.6 M` | −71.9 M | +4.4% |
| `syn` | 16 | `563.9 → 523.6 M` | −40.3 M | `694.8 → 632.0 M` | −62.8 M | +1.5% |
| `ra` | 4 | `500.6 → 463.9 M` | −36.7 M | `744.7 → 702.0 M` | −42.7 M | −9.6% |
| `ra` | 8 | `548.3 → 525.6 M` | −22.7 M | `828.6 → 765.2 M` | −63.5 M | +3.1% |
| `ra` | 16 | `663.8 → 609.7 M` | −54.1 M | `830.7 → 785.1 M` | −45.7 M | −2.2% |

Flipped into `DEFAULT_ON` in `pliron-cfg/src/lib.rs` (switching
`src/lib.rs` from `env_is` to `pass_enabled`). Off switch: `PLIRON_COLMAP_HASH=0`.

### 6.2 `PLIRON_LOWERFREE_STATE=1` (kept default-off)

Added `State::shed_after_phase_a(keep_funcs, keep_prof)` right after
`ctx_slot.release()` in `lower.rs`, gated by default-off
`PLIRON_LOWERFREE_STATE=1`. Verified byte-identical on 6/6 macOS crates and
14/14 `big-vps` runs (`EQ`), with flat CPU (`−0.6%` avg `DECAY-0`, `+0.7%`
avg `DEFAULT-ALLOC`):

- **`DECAY-0` (`big-vps`, on top of `hyb64`)**: `syn cgu-1` `−0.2 M`,
  `cgu-4` `+9.2 M`, `cgu-8` `+2.2 M`, `cgu-16` `−3.1 M`; `ra cgu-4` `+3.3 M`,
  `cgu-8` **`−19.8 M`**, `cgu-16` **`−15.0 M`**.
- **`DEFAULT-ALLOC` (`big-vps`, on top of `hyb64`)**: `syn cgu-1` `+3.3 M`,
  `cgu-4` `−9.4 M`, `cgu-8` `+7.6 M`, `cgu-16` **`−28.2 M`**; `ra cgu-4`
  `+9.3 M`, `cgu-8` `+12.9 M`, `cgu-16` `−8.8 M`.
- macOS ARM64 (`hyb64`): `−5.7` to `+7.1 M`, `−0.11%` to `+0.08%` retired insns.

Kept **default-off** because after `hyb64` removes the sparse `idx` waste,
shedding the remaining `State::ents` only meaningfully moves high-CGU `ra`.

### 6.3 Reconciling `jobs` (`52–60 MiB` → actual `13.8–15.5 MB` sum)

Direct `JOBSMEM` capacity inspection (macOS + `big-vps`) and isolated
`pre-drop`/`post-drop` `VmRSS` marks around `drop(jobs); drop(shared);` on
`big-vps` (`DECAY-0`, `hyb64+lfs`) show:

- **`syn cgu-4` (`n=2,080` fns)**: `−4.4 − 4.4 − 3.5 − 3.1 = −15.5 MB` total
  across all 4 CGUs (`inline` `FnJob` `4.96 MB`, `data` `0.87 MB`, `shared`
  `~1.1 MB`, remainder in `Box<MachBufferInner>`).
- **`ra cgu-4` (`n=1,523` fns)**: `−1.8 − 3.0 − 1.5 − 7.4 = −13.8 MB` total
  across all 4 CGUs (`inline` `FnJob` `3.64 MB`, `data` `0.79 MB`, `shared`
  `~0.9 MB`, remainder in `Box<MachBufferInner>`).

The earlier `52–60 MiB` drop included overlapping CGUs / earlier freed pages
decaying during `phaseC`. Streaming `define_function_bytes` is therefore only
worth ~3–4 MB/CGU — low priority.

### 6.4 `CompactLoc` / `regions` / `label` scoping

- Full out-of-lining of `CompactLoc` (16 B/op and 16 B/block) touches `118`
  `.loc(` call sites because `Located` lacks `&Context` (39 `.regions`, 36
  `.label`).
- A narrower alternative — packing `CompactLoc` from 16 B to 8 B via a tagged
  `usize` (`0` = `Unknown`, low bit `1` = `Dbg(u32)`, nonzero even = boxed
  `Location`) — saves `~4.5 MB` on `syn`/`ra cgu-4` without changing `Located`
  or any call site. Deferred to a standalone follow-up commit.
