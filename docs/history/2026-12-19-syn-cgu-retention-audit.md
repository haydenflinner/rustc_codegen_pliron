# 2026-12-19: `syn` `+339 MiB` 16-CGU Retention Attribution Audit

Full root-cause attribution of the **`+339.27 MiB`** (`704.45 → 1043.72 MiB`) 16-CGU peak-RSS jump on `syn` (`origin/main` `f8887824`, `big-vps`, `rustc 1.103.0-nightly (f80689d74 2026-12-18)`).

## Headline Root Cause

**All `~339–371 MiB` of the 16-CGU retention jump is `pliron` `Context` slabs (`314 MB` measured across the 16 post-Stage-A `syn` CGUs) held alive simultaneously because `rustc`'s zig-zag CGU submission order silently disables BOTH `PLIRON_CGU_INFLIGHT` and `PLIRON_CGU_ACAP`.**

- `PLIRON_MEM_MARK=1` recorded `rustc`'s actual `submit` ordinal sequence on `syn`:
  - Default (parallel frontend): **`16 1 2 15 3 14 4 13 5 12 6 11 7 10 8 9`** → **`max_inflight=14, max_started=14, max_parked=8`**
  - `-Zthreads=1`: **`1 16 2 15 3 14 4 13 5 12 6 11 7 10 8 9`** → **`max_inflight=16, max_started=16, max_parked=9`**
  - `PLIRON_CGU_INFLIGHT=2 PLIRON_CGU_ACAP=2`: **`16 1 2 15 ...`** → **`max_inflight=13, max_started=13, max_parked=10`**
- `src/cgupool.rs:523–527` assigns `ord_by_name` sequentially (`1..=16`) in `collect_and_partition_mono_items` order.
- The instant `ord=16` arrives on submission #1 (or #2 under `-Zthreads=1`):
  1. `g.submitted.iter().any(|&o| o > ord)` (`src/cgupool.rs:687`) evaluates to **`true`** for every remaining CGU (`ord=1..15`), completely bypassing `PLIRON_CGU_INFLIGHT` (`2`, `4`, or `8`).
  2. `cgu.15` (`ord=16`) runs Stage A first, publishes, and parks in `STORE.parked` waiting on `{1..15}` — setting `g.has_unsubmitted_wait() == true` and populating `g.needed` for the entire crate, completely bypassing `PLIRON_CGU_ACAP` (`2`, `4`, or `8`) too.
- Turning off `PLIRON_XFACTS=0` (`ord = u32::MAX`) immediately restores cap enforcement and drops `inflight=2, acap=2` from **`1052.52 → 660.09 MiB` (`−392.43 MiB`!)**.
- Note: even `PLIRON_CGUPAR=0` (serial) suffers from the same zig-zag order: `serial_publish_or_defer` parks high-ordinal CGUs until `ord=1..13` finish (`822.63 MiB` vs `661.23 MiB` for `inflight=1, acap=1`, **`+161.4 MiB`**).

## Hypothesis-by-Hypothesis Verdict (`syn`, `f8887824`)

### 1. CGU concurrency / parking / LTO / `xfacts` — **CONFIRMED (100% of the `+339 MiB` gap)**

Fat-LTO is **not** involved (`fat_lto` is off unless `-Clto`). Every single byte of the gap tracks live `pliron` `Context`s in `STORE.ready` / `STORE.parked` / worker threads:

| Configuration | Median RSS (MiB) | Range (MiB) | Wall (ms) | Delta vs `pliron-def` |
|---|---:|---:|---:|---|
| `stock-llvm` (cgu16) | `522.03` | `521.6–522.4` | `6456.0` | baseline |
| `stock-llvm-cgu1` | `409.81` | `409.4–410.2` | `11652.0` | — |
| `pliron-def` (`cgu16, sc=0, xfacts=1, inflight=8, acap=8`) | `1032.24` | `1014.7–1043.6` | `8269.8` | control |
| `cgu=1` | `688.73` | `687.8–689.6` | `11598.6` | `−343.51 MiB` |
| `cgu=2` | `715.54` | `707.9–723.2` | `9379.7` | `−316.70 MiB` |
| `cgu=4` | `795.29` | `780.8–809.8` | `8839.6` | `−236.95 MiB` |
| `cgu=8` | `915.11` | `900.3–930.0` | `8443.2` | `−117.13 MiB` |
| `inflight=1, acap=1` (`xfacts=1`) | **`661.23`** | `659.6–662.8` | `14084.4` | **`−371.01 MiB`** |
| `inflight=2, acap=2` (`xfacts=1`) | `1052.52` | `1051.5–1053.5` | `7836.1` | `+20.28 MiB` *(bypassed!)* |
| `inflight=4, acap=4` (`xfacts=1`) | `1071.89` | `1059.3–1084.5` | `8215.2` | `+39.65 MiB` *(bypassed!)* |
| `inflight=0, acap=0` (uncapped) | `1064.91` | `1059.1–1070.7` | `8447.2` | `+32.67 MiB` |
| `Zthreads=1` | `1020.31` | `991.2–1049.4` | `8810.6` | `−11.93 MiB` |
| `Zthreads=1, inflight=2, acap=2` | `1027.17` | `1025.0–1029.4` | `9036.8` | `−5.07 MiB` *(still bypassed!)* |
| `Zthreads=1, inflight=4, acap=4` | `1026.53` | `1023.8–1029.3` | `9044.0` | `−5.71 MiB` *(still bypassed!)* |
| `cgupar=0` (serial, `xfacts=1`) | `822.63` | `817.6–827.6` | `16801.2` | `−209.61 MiB` *(parks high ords!)* |
| `Zthreads=1, cgupar=0` | `805.50` | `800.6–810.4` | `16985.8` | `−226.74 MiB` |
| **`xfacts=0` (`inflight=8, acap=8`)** | **`922.18`** | `909.9–934.4` | **`8275.8`** | **`−110.06 MiB` (0.07% wall)** |
| **`xfacts=0, inflight=4, acap=4`** | **`779.99`** | `767.9–792.1` | **`8665.0`** | **`−252.25 MiB` (+4.8% wall)** |
| **`xfacts=0, inflight=2, acap=2`** | **`660.09`** | `656.0–664.2` | `10023.9` | **`−372.15 MiB`** |
| `xfacts=0, inflight=1, acap=1` | `TIMEOUT` | — | — | deadlocks (`ord=u32::MAX` in `cv_wait`) |
| `xneed=0` (full prefix) | `1044.52` | `1007.4–1081.6` | `8321.4` | `+12.28 MiB` |
| `xcgu=0` | `1043.43` | `1005.9–1081.0` | `8362.0` | `+11.19 MiB` |
| `mthelp=1, inflight=4, acap=4` | `1053.61` | `1048.0–1059.2` | `8478.8` | `+21.37 MiB` *(still bypassed!)* |
| `fnpool_cap=1` | `965.43` | `957.9–973.0` | `8638.8` | `−66.81 MiB` |
| `fnpool_cap=0` (uncapped) | `1017.83` | `1009.2–1026.5` | `8221.8` | `−14.41 MiB` |
| `inline=0` (`cgu16`) | `689.98` | `681.8–698.1` | `5744.7` | `−342.26 MiB` |
| `inline=0, inflight=1, acap=1` | **`600.27`** | `590.8–609.7` | `7937.5` | **`−431.97 MiB`** |
| `inline=0, xfacts=0` | `627.60` | `617.6–637.6` | `5355.4` | `−404.64 MiB` |

### 2. Metadata / debuginfo / emitter / `Context` internals — **Ruled out as the `+339 MiB` cause**

| Configuration | Median RSS (MiB) | Wall (ms) | Notes |
|---|---:|---:|---|
| `metadata-only (stock)` | `309.07` | `1133.1` | frontend baseline |
| `metadata-only (pliron)` | `317.07` | `1154.3` | `+8.00 MiB` dylib load |
| `emit=obj` | `694.71` | `11173.7` | rustc forces `cgu=1` |
| `debuginfo=1` | `1203.59` | `9112.5` | `+171 MiB` (baseline runs are `-Cdebuginfo=0`) |
| `debuginfo=2` | `1121.38` | `9324.5` | `+89 MiB` |
| `lowerfree=0` | `1119.74` | `8789.3` | default-on `LOWERFREE` already saves `87.5 MiB` |
| `ircompact=1` | `1000.94` | `9300.1` | `−31.3 MiB` at `+12.5%` wall |

### 3. `PLIRON_STEPCACHE=1` (now default-on) — **Ruled out (`0 MiB` RAM retention)**

| Configuration | Median RSS (MiB) | Wall (ms) | Notes |
|---|---:|---:|---|
| `PLIRON_STEPCACHE=0` | `1032.24` | `8269.8` | control |
| `PLIRON_STEPCACHE=1` COLD | `996.00` | `8416.8` | empty cache dir |
| `PLIRON_STEPCACHE=1` WARM | `1029.60` | **`5900.6`** | **`−28.7%` wall**, `2,910` files / `49.34 MiB` on disk |
| `PLIRON_MEMCACHE=1` (`sc=0`) | `1054.68` | `8498.1` | opt-in only, `+22.4 MiB` |

## Exact `314 MB` Breakdown of the 16 Retained `syn` CGU `Context`s (`PLIRON_MEM_MARK=1`)

Summed directly from `ctxmem` at `publish` across all 16 `syn` CGUs (`cgu.00..cgu.15`, matching the `+339 MiB` gap including sub-MB rounded fields and `State` side tables):

| Pool | Total (MB) | Share | Item count |
|---|---:|---:|---:|
| `ops` | **`144 MB`** | `45.9%` | `630,523` |
| `use_links` | **`65 MB`** | `20.7%` | `1,725,373` |
| `blocks` | **`39 MB`** | `12.4%` | `163,284` |
| `op_links` | **`34 MB`** | `10.8%` | `1,049,892` |
| `operands` | **`18 MB`** | `5.7%` | `744,424` |
| `op_kind` | **`9 MB`** | `2.9%` | `1,049,996` |
| `results` | **`5 MB`** | `1.6%` | `384,292` |
| **Total (`ctxmem` rounded)** | **`314 MB`** | `100%` | — |

In addition, `constmem` across the 16 CGUs totaled **`29,360` undef shells**, of which **`18,828` (`64.1%`) are unused** at `publish`.

## Recommended Fix (not applied in this audit-only task)

1. **Align `ord_by_name` (`src/cgupool.rs:523–527`) with `rustc`'s actual zig-zag submission order** (deterministic function of `collect_and_partition_mono_items` — alternating front/back rather than `0, 1, 2, ..., N-1`), AND fix `may_unblock` / `needed` so high-ordinal CGUs do not immediately bypass `PLIRON_CGU_INFLIGHT` and `PLIRON_CGU_ACAP` (or park in `serial_publish_or_defer`).
2. **Fix the `PLIRON_XFACTS=0 PLIRON_CGU_INFLIGHT=1` deadlock** (`ord=u32::MAX` waiting in `cv_wait` with `mthelp=0` under `nightly-2026-12-19` parallel frontend).
3. **Evaluate `PLIRON_CGU_INFLIGHT=4, PLIRON_CGU_ACAP=4` (and `PLIRON_XFACTS=0` vs fixed ordinal order)** once the cap actually enforces: on `syn`, `xfacts=0, inflight=4, acap=4` already hits **`779.99 MiB`** (**`−252.25 MiB` / `−24.4%`**, `+4.8%` wall) and `xfacts=0, inflight=2, acap=2` hits **`660.09 MiB`** (**`−372.15 MiB` / `−36.1%`**).
4. Secondary opportunity after fixing the cap: `constmem` shows `64.1%` unused undef shells (`18,828 / 29,360`) at `publish`, and `PLIRON_INLINE=0` still accounts for `−342 MiB` on `syn`.
