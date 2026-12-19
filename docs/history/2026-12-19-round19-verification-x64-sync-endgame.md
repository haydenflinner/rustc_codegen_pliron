# 2026-12-19 (Round 19) — Fresh `COR 100`, wasm sysroot gate, `big-vps` x86-64 sync, and definitive endgame report

> **Update (Rounds 20–21, 2026-12-19):** The `flate2_deflate` `+14.4%` regression caught in §3c was bisected and **fixed in Round 20** (`e5d6bd47`, `instcombine::safe_leaf` revisited-operand `continue`; `flate2_deflate` `1.138x → 0.994x` LLVM insns, x64 8-app PMU geomean **`cyc 0.967x / ins 0.989x / wall 0.970x`**, `history/2026-12-19-round20-flate2-safe-leaf-fix-final-board.md`). Round 21 (`58cc92af`, `7c797dd1`, gate **159/159 green**) landed `PLIRON_REPART_PRUNE_FREF` (`-5,232 B` across 5/6 native `ctime-v2` crates) and `PLIRON_NOWRITE_FAST` (`regex-wasm` `-7.8 MiB`, 8/8 `IDENT`), bringing the committed board to **Overall `100` (`100.09`, `history/2026-12-19-round21-repart-prune-fref-nowrite-fast-closeout.md`)**.

Zero compiler code edits in Round 19 (`HEAD` compiler code unchanged from `19689078` / `7eda90ef`). No edits to `vendor/regalloc2`, `vendor/cranelift-codegen`, or `pliron-clif-lower/`.

## 1. Fresh correctness verification (`7eda90ef`, `aarch64-apple-darwin`)

- **`python3 harness/crates.py --tier 1 --profile release`**: **20/20 crates, 0 pliron-only problems** (`COR 100` is now **fresh** on `7eda90ef`, replacing the carried 2026-12-08 run).
  - Full log summary: `ryu 50/0`, `itoa 13/0`, `lexical-core 35/0`, `memchr 136/0`, `aho-corasick 252/0`, `regex-syntax 195/0`, **`regex-automata 723/0` (`107.7s` vs stock `165.3s`)**, `regex 319/0`, `hashbrown 388/0`, `indexmap 224/0`, `smallvec 77/0`, `bytes 1303/0`, `num-traits 245/0`, `num-bigint 202/0`, `libm 115/1` (matches stock `115/1`), `sha2 16/0`, `blake3 50/0`, `crc32fast 17/0`, `miniz_oxide 31/0`, `png 77/14` (matches stock `77/14`).
  - Report: `target/crates/report.md` (1.7 GiB `target/crates`, kept clean on a host with 42 GiB free).
- **`PLIRON_PROFILE=release python3 harness/gate.py --only wasm`**: **`ok wasm 23.6s` — `gate: passed — 2 jobs in 36.3s (7eda90ef)`**.
- Combined with Round 18's full gate (`159/159 green in 766.8 s` on `19689078`, identical compiler code), both native and wasm sysroot legs are verified green at `HEAD`.

## 2. Final macOS `aarch64-apple-darwin` parity board (`ctime-v2`)

Backend `19689078` (`parity.py` measured in Round 18, `COR` refreshed on `7eda90ef` in Round 19; `history/2026-12-19-round18-dse-proots-loadfwd-parity.md`).

| category | weight | pliron/LLVM | rating | notes |
|---|---|---|---|---|
| SPD runtime speed | 30 | `0.916` | **`106`** | native `0.901` (19 kernels) · wasm `0.930` (16 kernels, single-layout) |
| CMP compile time | 15 | **`1.015`** | **`99`** | `ctime-v2` 8 inputs (`v1`: **`0.964`**) |
| MEM compile memory | 10 | `1.199` | **`87`** | `ctime-v2` 8 inputs (`v1`: **`1.181`**) — worst axis |
| SIZ code size | 10 | `1.148` | **`90`** | `ctime-v2` `1.149` (`v1`: **`1.125`**) + `wasmbench.wasm` `110,958 / 97,403 B` (`1.139x`) |
| STK stack frames | 15 | `0.975` | **`102`** | `regex-syntax`, 339 shared fns (`48,096 / 49,312 B`) |
| COR correctness | 20 | `1.000` | **`100`** | **fresh** 20/20 `crates.py --tier 1` on `7eda90ef` (2026-12-19) |

**Overall: `100`** (`99.65` weighted incl. `COR 100`; `100` without `COR`).

## 3. `big-vps` x86-64 Linux synchronization (`7eda90ef`, `nice -n 10`)

### 3a. `ctime-v2` (`runs=3`, `release`, `/root/pliron-wt-memsiz/target/parity/ctime_r19_x64.json`)

Load averages: `LOAD_START: 5.34, 2.87, 2.14` → `LOAD_POST_CTIME: 6.72, 6.33, 3.90` (shared host).

| input | CMP (pliron / LLVM) | MEM RSS (pliron / LLVM) | SIZ bytes (pliron / LLVM) |
|---|---:|---:|---:|
| `kernels` | `1.314` (`611 / 465 ms`) | `1.288` (`209.3 / 162.4 M`) | `1.384` (`42,994 / 31,062 B`) |
| `kernels-wasm` | **`0.910`** (`506 / 556 ms`) | `1.203` (`171.1 / 142.2 M`) | `1.196` (`32,082 / 26,827 B`) |
| `regex-syntax` | `1.502` (`2889 / 1923 ms`) | `1.657` (`438.1 / 264.4 M`) | `1.369` (`347,978 / 254,253 B`) |
| `regex-wasm` | `1.075` (`3631 / 3378 ms`) | `1.274` (`323.7 / 254.0 M`) | `1.162` (`241,662 / 207,914 B`) |
| `syn` | **`0.990`** (`6925 / 6996 ms`) | `1.790` (`716.1 / 400.1 M`) | **`0.841`** (`925,750 / 1,101,100 B`) |
| `aho-corasick` | **`0.936`** (`3289 / 3515 ms`) | `1.768` (`459.9 / 260.1 M`) | `1.243` (`266,264 / 214,178 B`) |
| `regex-automata` | `1.540` (`6784 / 4404 ms`) | `2.039` (`859.3 / 421.5 M`) | `1.456` (`861,461 / 591,810 B`) |
| `gimli` | `1.080` (`2115 / 1957 ms`) | **`1.075`** (`358.5 / 333.6 M`) | **`1.043`** (`55,801 / 53,507 B`) |
| **`v2` geomean (8)** | **`1.146x` (`87`)** | `1.477x` (`68`) | **`1.196x` (`84`)** |
| **`v1` geomean (5)** | **`1.138x` (`88`)** | `1.424x` (`70`) | **`1.172x` (`85`)** |

Transfer verdict:
- **`LUTCORR` + `LUTCORR_SPLIT` transferred strongly to x86-64**: `gimli` dropped to **`1.043x`** (`55,801` vs `53,507 B`, macOS `0.901x`), `syn` is **`0.841x`** (`925,750` vs `1,101,100 B`), and both wasm inputs are byte-identical to macOS (`32,082`, `241,662 B`).
- **Round 17–18 pass speedups transferred strongly on large crates**: `v1` CMP moved from Dec 15 `1.409x` (`75`) to **`1.138x` (`88`)** (`syn 0.990x`, `aho-corasick 0.936x`, `kernels-wasm 0.910x`, `gimli 1.080x`).
- **Linux `MEM` remains dominated by single-arena 10 s `dirty_decay_ms` retention**: `regex-automata 2.039x`, `syn 1.790x`, `aho-corasick 1.768x`, `regex-syntax 1.657x` vs macOS `1.370x`, `1.023x`, `1.317x`, `1.310x`.

### 3b. 8-app PMU check (`/persist/pliron/appbench`, `perf stat` interleaved 3×, checksums 8/8 match)

Load averages: `LOAD_BEFORE: 1.71 4.79 3.56` → `LOAD_AFTER: 5.09 5.41 3.85`. `.text` sizes: `llvm 4,162,689 B`, `def(Dec 16) 4,821,040 B`, **`r19(7eda90ef) 4,806,110 B`** (`-14,930 B` vs `def`, `1.155x` LLVM).

| Workload | Cyc `r19/L` | Ins `r19/L` | Ins `r19/def` | IPC `L/r19` | BrMiss | L1iMiss | Wall `r19/L` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `syn_parse` | **`0.989x`** | **`0.991x`** | `0.997x` | `2.04/2.04` | `0.926x` | `1.571x` | `0.989x` |
| `serde_json` | `1.001x` | **`0.981x`** | `1.000x` | `2.44/2.39` | `0.975x` | `1.303x` | `1.007x` |
| `toml_roundtrip` | `1.028x` | `1.055x` | `1.000x` | `2.29/2.35` | `1.018x` | `2.754x` | `1.027x` |
| `regex_search` | `1.022x` | `1.032x` | `1.000x` | `2.74/2.76` | `0.966x` | `0.979x` | `1.023x` |
| **`flate2_deflate`** | `1.101x` | `1.138x` | **`1.144x`** | `1.58/1.64` | `1.013x` | `1.388x` | `1.108x` |
| `sha256` | **`0.975x`** | `1.006x` | `1.000x` | `3.34/3.45` | `1.113x` | `1.294x` | `0.975x` |
| `tiny_skia_2d` | **`0.894x`** | **`0.901x`** | `1.009x` | `2.44/2.46` | `0.916x` | `1.159x` | `0.899x` |
| `hashbrown_100k` | **`0.848x`** | **`0.960x`** | `1.004x` | `1.60/1.81` | `0.567x` | `0.972x` | `0.856x` |
| **GEOMEAN** | **`0.979x`** | `1.006x` | `1.018x` | — | — | — | **`0.983x`** |

### 3c. New regression caught: `flate2_deflate` `+14.4%` exact instructions on x86-64

- `miniz_oxide::deflate::core::compress_inner` (86.4% of `flate2_deflate` samples) grew **`+72 B`** (`0x1ee0` → `0x1f28`), while exact instructions jumped **`1,318,039,649` → `1,507,831,672` (`+14.4%`, `+189.8M`)**.
- Prebuilt `.so` bisection on `big-vps` pins the regression strictly between **Dec 17 07:50 UTC** and **`7eda90ef`**:
  - `wt-x64` (`Dec 17 05:02`): `1,318,038,090` (`0x1ee0`)
  - `wt-x64-base` (`Dec 17 06:14`): `1,318,038,126` (`0x1ee0`)
  - `/persist/pliron/rustc_codegen_pliron` (`Dec 17 07:50`): `1,318,039,649` (`0x1ee0`)
  - `def` (`Dec 16 00:08`): `1,318,040,315` (`0x1ee0`) vs LLVM `1,324,518,456` (`0x1d7f`)
  - `7eda90ef` (`Dec 19`): **`1,507,831,672` (`0x1f28`)**
  - (Note: `wt-old` `Dec 17 05:11` is much earlier branch state: `2,366,169,727`, `0x36d0`.)
- Ruled out on `7eda90ef`: `PLIRON_CONSTINTER=0`, `PLIRON_MEMFAST_NOCOLD=0`, `PLIRON_MEMFAST_NODROP=0`, `PLIRON_CONSTLOAD_UNIFORM=0`, `PLIRON_LUTCORR=0`, `PLIRON_IRUNROLL=0`, `PLIRON_UNROLL=0` all stay at `1,507,831,6xx`–`1,507,833,2xx`. `irunroll` loop counts on `miniz_oxide@0.9.1` are unchanged (`adler2: 2`, `cgu.0: 3`, `cgu.2: 8`).
- `PLIRON_STATS=1` diff on `miniz_oxide@0.9.1` (Dec 17 07:50 `.so` vs `7eda90ef`) isolates only 3 pass-stat deltas: `cgu.2` `loadfwd` peepholes `778 → 754` (`-24`), `jumpthread` edges `1083 → 1091` / exit blocks merged `78 → 74`, `instcombine` operand folds `28 → 25`.
- Fixing this single regression brings x64 8-app `Ins` geomean below **`0.99x` LLVM** (with `Cyc` already `0.979x`).

## 4. Optional `nowrite.rs` check (skipped)

Quick `PLIRON_STATS=1` check on `regex-automata` shows `nowrite` runs over only `36–51` function nodes per CGU (unlike `nocap`, whose `ascent!` table tracked thousands of pointer-value nodes per CGU and yielded the 23 MiB `PLIRON_NOCAP_FAST` win). Left untouched to avoid unnecessary churn in `pliron-ir-opt` at mission close.

## 5. What is irreducible (with exact attribution pointers)

| area | status / reason | pointer |
|---|---|---|
| **Linux x64 `MEM` (`1.477x` `v2`)** | Single-arena 10 s `dirty_decay_ms` retention inside rustc's statically linked unprefixed `tikv_jemalloc_sys` (`mallctl` absent from `.dynsym`; `jearena.rs` is a no-op on Linux). Even serial `par1-inf1` retains `108–191 MiB`; `Context` slabs are only `-9..-28 MiB` (`10–15%`). `MALLOC_CONF=dirty_decay_ms:0` collapses RSS to `1.16x` (`syn 1.41x`) at `+9..41%` wall. | `2026-12-19-round12-ra-gimli-linux-alloc.md`, `2026-12-19-round13-lutcorr-linux-mmap-smallfn.md`, `2026-12-19-round14-lutcorr-trampoline-mfmax-linux-dirt.md` |
| **macOS `MEM` (`1.199x` `v2`)** | `vmmap` on live 16-CGU `regex-automata`: `523.0 MiB` dirty heap (`97.7%`), thread stacks only `3.8 MiB` across 21 threads, caches/inflight ~0. Worker RSS is concurrent active compile working sets, not persistent high-water (`Context` reset saves `0–14.9 MiB`, `b500` overlaps base; `FNPOOL_CAP=4` overlaps base RSS at `+0.5..+3.2%` wall). | `2026-12-19-round15-ra-spills-worker-mem-lutcorr-split.md`, `2026-12-19-round16-cmp-v2-clctx-fnpool4-inline-pressure.md` |
| **`regex-automata` `cgu.01` `CMP` skew (`1.361x`)** | rustc assigns `35.5–41.2k` raw ops to `cgu.01/02/03` vs `2.2–2.7k` to `cgu.05/12` (`15–19x`), and `cgu.01` costs `1.91x/op` vs `cgu.03` (`find_fwd`, `cache_next_state`, `PikeVM`). Cross-pass `CFG`/`DT`/`LA` recomputation is only `7.0%` of `*pipeline*` (`2.6%` total) across 18+ callers. | `2026-12-19-round17-ranges-rc-jumpthread-cgu-skew.md`, `2026-12-19-round18-dse-proots-loadfwd-parity.md` |
| **Rejected global SIZ knobs** | `PLIRON_MEMFAST_SMALLFN_MAX=2` (`serde_json +0.738%`, `hashbrown_100k +0.459%` exact insns for `-2.3 KB`); `PLIRON_INLINE_CALLER_MAX=4000` (`sortw +2.866%` insns/op, `+2.68%` cycles/op, `REAL loss`); `PLIRON_TAILDUP_COLD=1` (`-160 B` `<1%` on `regex-automata`). | `2026-12-19-round14-lutcorr-trampoline-mfmax-linux-dirt.md`, `2026-12-19-round16-cmp-v2-clctx-fnpool4-inline-pressure.md` |

## 6. Carbon-lane territory (`vendor/regalloc2`, `vendor/cranelift-codegen`)

- **`regex-automata` SIZ `1.454x` (and SPD)**: across 803 matched functions (`+22,032` insns / `+88 KB`), **`mov_reg +29.0%` + `ld_sp +20.0%` + `st_sp +16.9%` = `65.9%` of the gap** (`PikeVM::search_imp`: `5,040` vs `2,100` insns, `st=539/50u`, `ld=807/48u`; even with `PLIRON_INLINE=0`, `2.8x` stores / `2.0x` loads vs LLVM). Secondary non-regalloc contributor: `PLIRON_MEMFAST_SMALL=loop` inside inlined `btree::node::Handle::remove_kv` (`+14.5 KB`, `self.cycles.contains(&b)` in `lower.rs`). (`2026-12-19-round15-ra-spills-worker-mem-lutcorr-split.md`)
- **`regalloc` compile CPU**: `4.3–10.1%` of backend `pipe+comp` CPU time (`~90–96%` is our own passes, now tuned to `CMP v2 1.015x / 99`). (`2026-12-19-round17-ranges-rc-jumpthread-cgu-skew.md`)

## 7. Next-commander checklist (priority order)

1. ~~**Bisect & fix `flate2_deflate` `+14.4%` regression on x86-64**~~ — **DONE in Round 20 (`e5d6bd47`)**: `instcombine::safe_leaf` bug under `PLIRON_CONSTINTER=1`; recovered to `0.994x` LLVM insns (`0.999x` vs Dec 16 `def`), x64 8-app PMU **`cyc 0.967x / ins 0.989x / wall 0.970x`**.
2. **Hand off `PikeVM::search_imp` spill/move density to the `vendor/regalloc2` lane** (`65.9%` of `regex-automata`'s 803-fn gap).
3. **Linux x64 `MEM` (`1.477x` `v2`)**: only tractable if rustc stops statically linking unprefixed jemalloc or if we link/expose a `mallctl` decay hook (or ship an explicit `MALLOC_CONF=dirty_decay_ms:0` trade-off option for memory-constrained CI).
4. **Refresh `crates.py --tier 2` / `--tier 3`** and Windows x86-64 (last measured 2026-11-29) when doing the next cross-platform parity sweep.
5. **Cleanup note**: `/root/pliron-wt-memsiz` on `big-vps` holds `target/parity/ctime_r19_x64.json`; all `target-r19*`/`target-r20*` scratch dirs under `/persist/pliron/appbench` were deleted.
