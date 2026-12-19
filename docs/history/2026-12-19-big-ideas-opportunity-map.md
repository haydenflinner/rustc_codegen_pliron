# 2026-12-19: Big-Ideas Ranked Opportunity Map

Lane: `big-ideas-investigation` (`task_c4af458a790f`).
Base commit: `01574690` (`main`).
Goal: step-function opportunities and measurement-infrastructure multipliers,
grounded in the **actual** current codebase (not stale doc comments).

## 0. Current Scoreboard Snapshot (`docs/PARITY.md`, `01574690`)

- **macOS `aarch64-apple-darwin` (`ctime-v2`, 8 inputs)**:
  **Overall 100 (`100.18`)** — `SPD 107 (0.902x)`, `CMP 99 (1.012x; v1 0.950x)`,
  **`MEM 88 (1.187x)`**, **`SIZ 92 (1.124x)`**, `STK 101 (0.986x)`, `COR 100`.
- **x86-64 Linux (`big-vps`, `ctime-v2`)**:
  `CMP 87 (1.146x)`, **`MEM 68 (1.477x)`**, **`SIZ 84 (1.196x)`**;
  8-app PMU (`appbench`): `cycles 0.967x`, `insns 0.989x`, `wall 0.970x`.
- **Windows x86-64**: sanity-checked `2026-12-19` (`STD_EXACT_MATCH=OK`),
  full card 20 days stale (`2026-11-29`).

## 1. Stale Assumptions Corrected Against the Code

Before ranking, inspecting the code killed or narrowed several assumptions
carried over from older docs:

1. **SLP vectorizer already exists (`pliron-clif-opt/src/slp.rs`, 5,279 LOC).**
   `pliron-ir-opt/src/irunroll.rs:1119` still says "(there is no SLP vectorizer)",
   but `slp.rs` implements both store-seeded SLP and `xpack` op-pair packing,
   and `vecable()` already lists integer ops (`iadd`, `isub`, `imul`, `band`,
   `bor`, `bxor`, `umin`, `umax`, `smin`, `smax`, `ineg`, `bnot`). What is
   actually missing is (a) `shape::SLP` in `pipeline.rs:609-688` skips integer
   duplicate ops (only stores, floats, and existing vectors set it), and
   (b) horizontal/associative integer reduction seeding.
   **Pre-pipeline census on 4,350 real `std` CLIF functions (`big-vps`):**
   - `shape::SLP` already triggers on **680/4,350 (15.6%)**: `store=424 (9.7%)`,
     `vec=351 (8.1%)`, `flt=3 (0.1%)`.
   - Integer reduction chains (`depth >= 4` in one block): **10/4,350 (0.2%)**
     total, only **3/4,350 (0.1%)** missed by `shape::SLP`.
   - Heavy integer duplicates (`>= 4` of `mul`/bitwise/`minmax`) missed by
     `shape::SLP`: **55/4,350 (1.3%)**, and spot inspection shows they are
     either index scaling (`median3_rec`: `imul * 8`, `* 4`, `* 32`) or
     store-seeded loops whose offsets fold after `egraph` (`Ipv6Addr::bitor`
     stores `v0+0..v0+15`). *Follow-up in `2026-12-19-big-ideas-spikes.md`*:
     `Ipv6Addr::bitand_assign` actually stays 64 scalar x86-64 insns
     because `slp::may_overlap` ignores distinct function-level `noalias`
     entry params — prototyped behind default-off `PLIRON_SLP_NOALIAS=1`.
2. **`PLIRON_MEMCACHE` is already default-off (`dfed24b9`).**
   `pliron-cfg/src/lib.rs:1293` sets `("PLIRON_MEMCACHE", "0")` (stale prose
   in `PARITY.md:966` and `stepcache.rs:194` still says "default on"). Hit
   rates in-process were only `2.89%` (`syn`) / `3.96%` (`regex-syntax`), at
   higher RSS (`+23..27 MiB`).
3. **Already landed on `main` (do not duplicate):**
   - `PLIRON_LICM_PROMOTE_MAXEXITS=4` (`891be6e9`),
   - `PLIRON_RA2_FIXDETACH=4` (`278335ed`, `mov_reg -11.5%` on `regex-automata`),
   - `PLIRON_VCONST_DEDUP=1` (`0f90a929`, `-5,216 B` aarch64),
   - `PLIRON_X16_BASECACHE=1` (`650084ba`),
   - `PLIRON_REPART_PRUNE_FREF` (`7c797dd1`, `-5,232 B` native),
   - `PLIRON_NOWRITE_FAST` (`7c797dd1`, `-7.8 MiB` `regex-wasm`),
   - `PLIRON_RA2_POSTOPT_STATS` OOB panic fix (`75a82618`).

## 2. Ranked Opportunity Map (by upside / cost)

| Rank | Candidate | Axis | Quantified Upside (evidence) | Est. Cost | Risk | Next Action |
|---|---|---|---|---|---|---|
| **1** | **Measurement infra: paired stats + MDE in `placement.py` & deterministic LLVM baseline cache in `ctime.py`** | Multiplier (all lanes) | Cuts `ctime.py` wall **~40–50%** on iteration reruns (avoids 24 redundant stock `rustc` runs; caches deterministic `llvm_bytes` + opt-in same-host timing); upgrades `placement.py` from fragile `min..max` non-overlap to phase-paired (`cand[i]-base[i]` at identical `PLIRON_PLACE_PHASE`) Hodges-Lehmann / bootstrap 95% CI + permutation p-value + MDE | Low (1–2 h) | Very low | **Spike #1**: implement + validate on synthetic + real logs |
| **2** | **PGO quality: `memcpy`/`memmove` length value profiling + PGO block-placement audit** | SPD (held-out & real apps) | `docs/pgo.md:211`: `pliron-pgo/pliron 0.974` vs `llvm-pgo/llvm 0.938` (**3.6% gap!**). `2026-11-12-pgo-baseline.md:134`: LLVM's #1 and #2 PGO wins are block placement and `memcpy` size specialization. Today `pgo.rs` has **0** `memcpy` size profiling (only `PLICALL2` icall profiling) | Medium (1–2 d) | Low (PGO-only) | **Spike #2**: census runtime-size `memcpy`/`memmove` calls in `std` + `regex-automata` + held-out; check why `PLIRON_PGO_FREQ` underperforms LLVM placement |
| **3** | **Jump threading (`jumpthread.rs`) algorithmic cleanup** | CMP (`615–653 ms` on `ra`/`syn`, ~8–10% of `*pipeline*`; macOS CMP `1.012x`, x64 `1.146x`) | Round 17 already cut constant factors `-4.6..-30.3%`. Remaining helpers (`users`, `reach_avoid`, `region`) still allocate `FxHashSet`/`FxHashMap` per query instead of generation-stamped `SecondaryMap` / CSR arrays; realistic upside **~15–35% of `jumpthread` = ~1–2% total CMP** (+1 pt) | Low–Med (0.5–1 d) | Low (SHA256 byte-identical check) | **Spike #3**: profile/inspect hot loops in `jumpthread.rs` and test minimal byte-identical patch |
| **4** | **Linux x64 `MEM 1.477x (68)` reclamation & macOS `MEM 1.187x (88)`** | **MEM** (worst axis on both platforms!) | `big-vps`: `MALLOC_CONF=dirty_decay_ms:0` cuts Linux `MEM` **`1.53x (69) → 1.16x (89)`** (+20 pts), proving 85–90% is dirty-page retention across jemalloc's 32 arenas (`mallctl` unexported in rustc). Round 13 showed `Context` slabs are only 10–15% (`-9..-28 MiB`). Need a way to bound/reuse transient pass allocations (or measure `dirty_decay_ms` Pareto curve + per-worker `Arena`/allocator feasibility) | High (2–4 d for worker allocator) | High (churn/wall tax) | **Spike #4**: measure `std`/pass transient peak sources & evaluate `MALLOC_CONF` / allocator options (e.g., `LD_PRELOAD` mimalloc ceiling test on `big-vps`) |
| **5** | **Regalloc2: intrablock copy-chain forwarding + `tryHintsRecoloring`** | SPD + SIZ (`regex-automata` `1.446x`) | `2026-12-19-ra2-fixdetach4`: `684` intrablock `mov d, s` copy chains = **`4.3%` of all `mov_reg`** in `regex-automata` noprom. `tryHintsRecoloring` addresses edge moves left after `POTTS` | Med (copy-chain 0.5–1 d) / High (`tryHintsRecoloring` 3–5 d) | High (`rafuzz` required) | Hand off / scope after confirming with `mem-siz` lane (avoiding vendor/regalloc2 collision) |
| **6** | **Cross-run `stepcache.rs` expansion (multi-crate CI / `pliron-ir-opt` copy cache)** | CMP (dev/CI/workspace) | `stepcache.rs` (1,690 LOC) already implements content-addressed disk caching, but is opt-in and CLIF-only; `pliron-ir-opt` reruns on live `xcgu` copies. Zero cold `ctime-v2` gain (`MEMCACHE` hit 2.9–4.0%), meaningful upside on incremental/CI/multi-crate builds | Medium (1–2 d) | Medium (key soundness; `bd6541e2` just fixed missing keys) | Audit `stepcache_probe.py` / key completeness & measure realistic hit rates before proposing workflow use |
| **7** | **SLP vectorizer: widen `shape::SLP` to integer ops + horizontal reductions** | SPD (narrow int/crypto niche) | **Census measured**: only **3/4,350 (0.1%)** `std` fns have missed depth≥4 int reductions; **55/4,350 (1.3%)** heavy int dups (mostly `imul` scaling or post-`egraph` store-seeded `Ipv6Addr`). Near-zero upside on general Rust | Low–Med (spike 0.5 h) | Low | **Spike #5 (quick kill/confirm)**: verify on `clif-check` how many `std` fns actually pack with integer `shape::SLP` |
| **8** | **Wasm `REPART` + opt-in wasm density knobs (`CONSTLOCAL`/`BLKHOIST`)** | SIZ/SPD (multi-CGU wasm apps) | Card wasm inputs build at `-C codegen-units=1` (`REPART` = 0 on card). Real upside is multi-CGU apps like `dsa` (`39.4 MB` post-ICF); `CONSTLOCAL`+`BLKHOIST` already save `-3.1%` kernel module bytes (awaiting quiet wasm run) | Low (flip existing) / Med (wasm `REPART`) | Low | Documented; defer until quiet wasm machine + `dsa` builds |
| **9** | **Nested exact-trip loop straightening + small-matrix scalarization (`game_asteroids`)** | SPD (FEM niche) | `game_asteroids` wasm driver `1.163x` LLVM; 0 impact on card/kernels/8 held-out programs | High (3–5 d+) | Medium | Do not start without dedicated demand |
| **10** | **Windows x86-64 full card refresh** | COR / visibility | Last full Windows card `2026-11-29` (20 days old); sanity check green `2026-12-19` | Low (~1 h remote) | Zero | Low-priority infra task |

## 3. Execution Plan for This Session

1. **Quick kill/confirm Spike #5 (SLP integer gate)** using `big-vps`'s 4,350-fn `std` corpus.
2. **Spike #2 (PGO `memcpy` size specialization census)** — quantify exact dynamic/static runtime-size `memcpy`/`memmove` frequency in `std` and check PGO block placement gap (`docs/pgo.md`).
3. **Spike #3 (`jumpthread.rs` algorithmic hot spots)** — inspect and measure `reach_avoid`/`users`/`region` `FxHashSet` -> `SecondaryMap` / generation stamp.
4. **Spike #4 (Linux x64 `MEM 1.477x` ceiling probe)** — quick `LD_PRELOAD` or `MALLOC_CONF` decay-curve check on `big-vps` to quantify how much of the 32-point gap is reclaimable at `<5%` wall cost.
5. **Spike #1 (Measurement infra prototype)** — paired phase-matched statistics + bootstrap CI + MDE helper/enhancement in `harness/placement.py` (clean, low-collision, reusable by every lane immediately) + cached deterministic LLVM baseline option design/spike for `harness/ctime.py`.
