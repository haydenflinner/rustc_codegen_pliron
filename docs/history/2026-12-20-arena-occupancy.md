# Arena dead-node occupancy attribution (`2026-12-20`)

Follow-up to [`2026-12-20-x64-cgu16-live-heap.md`](2026-12-20-x64-cgu16-live-heap.md) §7,
which noticed `literate-seal` `operations` at `37.9%` live-of-`capacity` and
`literate-eval-gen` at `52.0%` live-of-`capacity`. This study separates
**untouched virtual `tail` capacity** from **touched interior `dead` holes**
and **shrinkable `taildead` slots** across `syn`, `regex-automata`, and
`num-bigint` at both `cgu-1` and `cgu-16`, measured at `20bce38d` (macOS
ARM64 release dylib; arena slot counts and 64-bit struct sizes are
platform-independent).

## 1. Headline verdict

**Do NOT build full relocating arena compaction `(a)`.** The 40%+ reclaimable
threshold does **not** hold against touched high-water memory (`hwm`):

- Earlier `37.9–52.0%` `live / cap` figures mixed **untouched virtual `tail`
  capacity** (from `reserve_ir(nitems * 160 + 4096)` and `Vec` doubling) with
  touched `dead` holes. Untouched tail pages consume no RSS.
- **Total `Context` `dead / hwm` at `pre-lower`** is **`9.5–13.6%` at `cgu-1`**
  and **`18.4–34.1%` at `cgu-16`** (5/6 runs well below 40%).
- **Non-pool arenas** (`ops`/`blocks`/`use_links`/`op_links`/`block_links`/
  `op_kind`) hit **`13.5–18.3%` at `cgu-1`**, **`24.4–25.8%` on
  `ra`/`num-bigint` `cgu-16`**, and **`42.2%` only on `syn cgu-16`** (where
  `~6/16` live CGUs at peak means at most **`~20–25 MB`** of peak RSS is even
  theoretically reclaimable, and only *after* `post-inline` already peaked).
- **`deadfn = 0 / 0 ops` (0.0%)** on all 6 runs (`PLIRON_DEADFREE=1` already
  erases dead bodies during `earlydead`/`earlydead2`).
- **`taildead = 0` (0.0–0.2%)** on all 6 runs — every dead slot is an interior
  hole, so zero-remap tail truncation + `shrink_to_fit()` reclaims **0 MB**.
- **Re-framing for `dsa` `cgu-1`**: against `op_kind` touched `hwm` (from
  §7.3), `ops` dead fraction is **`19.2%`** on `literate-eval-gen`
  (`92.3 M / 481.5 M`), **`20.0%`** on `literate-mls` (`17.8 M / 89.3 M`),
  and **`37.1%`** on `literate-seal` (`45.3 M / 121.9 M`). The dominant
  memory on `eval-gen` (`1.96 GB` reserved `Context`, `~389 MB` live `ops`
  alone) is **genuinely live IR**, not dead holes. The real lever for
  large `cgu-1` crates is **`(b)` streaming/chunked lowering** (releasing
  each function's IR as it is lowered).

## 2. Why `dsa` built at `cgu-1` (audit flags vs crate profile)

**Crate profile, not an audit flag.** `/root/dsa-pliron-bench/Cargo.toml`
declares:

```toml
[profile.release]
lto = "thin"
codegen-units = 1
```

`run_dsa_slice.py` / `run_dsa_widen.py` only overrode
`CARGO_PROFILE_RELEASE_LTO=off` (leaving `codegen-units = 1` intact,
confirmed on the `rustc` command line). `dsa` sets `codegen-units = 16` only
in `[profile.fastwasm]` and `[profile.android]`. Single-CGU `[profile.release]`
builds therefore **do** occur in the wild, and the `cgu-1` single-`Context`
scaling regime (`110–145 MB` per MB `.text` on `seal`/`mls`) is a real
workload shape independent of the `cgu-16` concurrency model.

## 3. Exact `cap` / `hwm` / `live` / `dead` / `tail` measurements (`20bce38d`)

Temporary `Context::occupancy_report()` (`PLIRON_MEM_MARK=1` +
`PLIRON_TRACE_FILE`, reverted after measurement) measured slot sizes
`ops=80B` (`RefCell<Operation>` 72 B + 8 B), `blocks=112B`, `use_links=20B`
(free-list walked exactly), `op_links=20B`, `block_links=20B`, `op_kind=10B`
(`u64` tag + `u16` id), `operands=32B`, `results=32B`, `succs=16B`, `bargs=32B`,
`regions=8B`, `attrs=8B`.

### 3.1 `pre-lower` summary (sum across all CGUs, MiB)

| crate | `cgu` | peak RSS | total `cap` | total `hwm` | `live` | `dead` (% `hwm`) | non-pool `dead / hwm` | `ops` % dead | `use_links` % dead | `ops` `taildead` | `deadfn` ops |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `syn` | 1 | 434 M | 166.2 | 101.5 | 91.8 | **9.7 (9.5%)** | 9.7 / 72.1 (13.5%) | 13.3% | 21.5% | 0 (0.0%) | 0 |
| `syn` | 16 | 500 M | 277.7 | 155.0 | 102.1 | **52.8 (34.1%)** | **52.8 / 125.0 (42.2%)** | **41.2%** | **46.7%** | 567 (0.2%) | 0 |
| `regex-automata` | 1 | 531 M | 174.6 | 110.2 | 95.5 | **14.7 (13.3%)** | 14.7 / 80.9 (18.2%) | 18.8% | 24.9% | 0 (0.0%) | 0 |
| `regex-automata` | 16 | 506 M | 245.8 | 132.3 | 108.0 | **24.3 (18.4%)** | 24.3 / 99.6 (24.4%) | 24.7% | 31.0% | 4 (0.0%) | 0 |
| `num-bigint` | 1 | 177 M | 37.4 | 25.0 | 21.6 | **3.4 (13.6%)** | 3.4 / 18.6 (18.3%) | 18.8% | 24.2% | 0 (0.0%) | 0 |
| `num-bigint` | 16 | 207 M | 65.1 | 36.5 | 29.3 | **7.2 (19.8%)** | 7.2 / 27.9 (25.8%) | 26.4% | 32.5% | 0 (0.0%) | 0 |

*(Span pools `operands`/`results`/`succs`/`bargs`/`regions`/`attrs` are
`0.0–0.5%` dead at `pre-lower` on every run thanks to `PLIRON_IRCOMPACT=1`.
Per-CGU peak dead fraction on `syn cgu-16`: `cgu.14` `53.6%`, `cgu.15` `53.4%`,
`cgu.05` `51.6%`, `cgu.07` `49.3%`, `cgu.04` `48.8%`, `cgu.10` `47.4%`,
`cgu.02` `46.1%`, `cgu.11` `45.5%`.)*

### 3.2 Pipeline trajectory (`hwm` / `live` / `dead`, MiB)

| crate | `cgu` | `pre-iropt` | `post-inline` | `post-sroa` | `pre-ircompact` | `post-ircompact` | `pre-lower` | `ircompact` reclaimed |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `syn` | 1 | 43.7 / 43.7 / 0.0 | 122.9 / 109.9 / 13.0 | 130.7 / 91.6 / 39.0 | 132.7 / 91.9 / 40.9 | 101.5 / 91.9 / 9.6 | 101.5 / 91.8 / 9.7 | −31.2 M |
| `syn` | 16 | 82.6 / 82.6 / 0.0 | 233.5 / 124.7 / 108.9 | 241.8 / 106.8 / 135.0 | 242.4 / 102.2 / 140.2 | 154.9 / 102.2 / 52.7 | 155.0 / 102.1 / 52.8 | −87.5 M |
| `regex-automata` | 1 | 53.1 / 53.1 / 0.0 | 153.1 / 120.7 / 32.4 | 160.6 / 100.6 / 60.0 | 160.8 / 95.5 / 65.3 | 110.2 / 95.5 / 14.7 | 110.2 / 95.5 / 14.7 | −50.6 M |
| `regex-automata` | 16 | 70.3 / 70.3 / 0.0 | 194.5 / 140.7 / 53.7 | 201.6 / 115.1 / 86.5 | 201.7 / 108.0 / 93.7 | 132.3 / 108.0 / 24.2 | 132.3 / 108.0 / 24.3 | −69.4 M |
| `num-bigint` | 1 | 9.2 / 9.2 / 0.0 | 31.4 / 27.3 / 4.1 | 33.0 / 23.3 / 9.7 | 33.0 / 21.6 / 11.4 | 25.0 / 21.6 / 3.4 | 25.0 / 21.6 / 3.4 | −8.0 M |
| `num-bigint` | 16 | 16.3 / 16.3 / 0.0 | 51.6 / 39.0 / 12.7 | 53.5 / 32.8 / 20.7 | 53.5 / 29.3 / 24.2 | 36.5 / 29.3 / 7.2 | 36.5 / 29.3 / 7.2 | −17.0 M |

### 3.3 Why `syn cgu-16` hits `42.2%` non-pool dead holes (`PLIRON_XCGU=0` / `PLIRON_DEADFREE=0`)

| `syn cgu-16` variant | peak RSS | total `hwm` | `live` | `dead` (% `hwm`) | non-pool `dead / hwm` | `livefn` ops |
|---|---:|---:|---:|---:|---:|---:|
| `default` | 490 M | 155.0 M | 102.1 M | 52.8 M (34.1%) | 52.8 / 125.1 (42.2%) | 408,970 |
| `PLIRON_XCGU=0` | 475 M | 155.0 M | 102.1 M | 52.8 M (34.1%) | 52.8 / 125.1 (42.2%) | 408,970 |
| `PLIRON_DEADFREE=0` | **563 M** | **300.0 M** | **209.1 M** | 90.8 M (30.3%) | 90.8 / 235.6 (38.5%) | **847,959** |

`PLIRON_XCGU` is not the source — **`PLIRON_DEADFREE=1` erases `~439k` ops of
dead rustc-emitted local/shared bodies**, cutting peak RSS by `−73 M` and `hwm`
by `−145 M`, while leaving interior holes behind in `operations`, `basic_blocks`,
`use_links`, `op_links`, `block_links`, and `op_kind`.

## 4. `dsa` `cgu-1` comparison (re-computed vs touched `hwm`)

From §7.3 (`big-vps`, `ecf5c274`, `op_kind_tags.len()` high-water mark):

| crate (`cgu-1`) | `ops` `cap` | `ops` touched `hwm` (`op_kind` × 80 B) | `ops` `live` | `ops` dead (`%` of `hwm`) | untouched virtual `tail` |
|---|---:|---:|---:|---:|---:|
| `literate-seal` | 202 M | 121.9 M (`1,598,196`) | 76.6 M (`1,004,669`) | **45.3 M (37.1%)** | 80.1 M |
| `literate-mls` | 113 M | 89.3 M (`1,170,514`) | 71.5 M (`936,956`) | **17.8 M (20.0%)** | 23.7 M |
| `literate-eval-gen` | 748 M | 481.5 M (`6,311,185`) | 389.2 M (`5,101,569`) | **92.3 M (19.2%)** | 266.5 M |

## 5. Minor bug noticed & recommended next step

1. **Minor `compact_ir_pools()` zero-headroom doubling**
   (`vendor/pliron/src/context.rs:261`): `compact_ir_pools()` allocates
   `Vec::with_capacity(total)` with zero slack, so the first push in
   `iropt_tail` immediately doubles `operands`/`results`/`succs`/`attrs`
   (`syn cgu-1`: `cap` `139.7 → 166.2 M`; `ra cgu-1`: `145.6 → 174.6 M`).
   Adding small headroom (or skipping rebuild when `dropped` is tiny) avoids
   needless `memmove` + 2× buffer reservation.
2. **Real next lever for `dsa` / large `cgu-1` crates: `(b)` streaming /
   chunked lowering.** Because dead-hole compaction `(a)` only offers `3–25 MB`
   on `ctime-v3` (`~90–250 MB` / `5–9%` on `dsa` `cgu-1`) at the cost of
   rewriting every `Ptr<Operation>`, `Ptr<BasicBlock>`, `Value`, `use_uid`,
   and all 40+ `State` maps, skip `(a)` and target streaming/chunked
   `Context` lowering for `cgu-1` crates (where `eval-gen` holds `~1.3 GB` of
   genuinely live IR for `113 s` before `lowerfree`).
