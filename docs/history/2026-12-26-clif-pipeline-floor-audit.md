# 2026-12-26: CLIF Pipeline Fixed-Point Audit & Step-Cache Hit Economics

Follow-up to [`2026-12-26-inline-floor-audit.md`](2026-12-26-inline-floor-audit.md),
targeting the ~48% of cold `regex-automata` samples inside the 223-step CLIF pipeline
plus warm `stepcache` hit economics.

## 1. Exact Fixed-Point Repeat Measurement (`clif-check bench /tmp/ra_corpus`, 1,537 fns)

Recorded `regex-automata`'s pre-pipeline CLIF corpus (1,537 functions) and ran
`clif-check bench` (`PLIRON_STATS` / `Stats::effect` + `Stats::repeat`):

- **Exact no-change repeats** (`repeats with nothing changed since the family's last no-effect run`):
  **`221.6 ms` of `80.9 s` (`0.27%`)** total:
  - `webmerge2`: **1,104 repeats, 0 changed, `101.3 ms`** (45.7% of all exact-repeat waste)
  - `licm2`: **777 repeats, 0 changed, `32.0 ms`**
  - `loopdel`: 1,233 repeats, 1 changed, `26.7 ms`
  - `selknown`: 983 repeats, 9 changed, `24.8 ms`
  - `memcmpk2`: **207 repeats, 0 changed, `18.9 ms`**
  - `nfold2`: **720 repeats, 0 changed, `12.6 ms`**
- **Broader `no-effect time`**: **`29.5 s` of `80.9 s` (`36%`)** — dominated by
  `loadfwd3` (95.0% idle, 1.2s), `loadfwd2` (89.6% idle, 952ms), `vrp_coupled` (98.9% idle),
  `unroll` (99.3% idle), `uninitcopy0` (93.3% idle), `scopedfwd` (95.9% idle),
  `loopvec` (98.2% idle).

*(Note: exact-repeat skips are small because almost every repeat pass has at least one
mutating step firing between rounds; bigger gains require either cutting per-pass idle
work inside `loadfwd`/`jumpthread`/`egraph` or stronger pass-specific invalidation.)*

## 2. Pre-Existing Mutation-Count Bug Caught & Fixed (`s_ifconv2`, `s_licm`)

Byte-identity qualification of `PLIRON_REPEAT_GATE=1` across all 14 `ctime-v3` inputs
initially showed **13/14 `eq=True`** with **`futures-util` `eq=False`**
(`SharedPollState::stop_polling`, `0.rcgu.o`: `19,184 B` → `19,056 B`).

Root cause:
- **`pliron-clif-opt/src/pipeline.rs` (`s_ifconv2`)**: ran `clifpeep::cparm`
  (`k = 31`, mutating `stop_polling`), then shadowed `k` and returned only
  `ifconv::run_with`'s `k` (`0`). Exact fixed-point gates tracking `fired = k > 0 || s1 != s0`
  therefore failed to clear `licm_idle` through `ifconv2`, falsely skipping `licm2`.
- **`pliron-clif-opt/src/pipeline.rs` (`s_licm`)**: similarly dropped `folds` from
  `PLIRON_LICM_DOMCOND` (`fold_dominated_conds_at`) instead of returning `dom_folds + k`.

Fix: return `cparm_k + k` from `s_ifconv2` and `dom_folds + k` from `s_licm`.

## 3. Changes Landed

1. **`pliron-clif-opt/src/pipeline.rs`**:
   - Fixed `s_ifconv2` to return `cparm_k + k` and `s_licm` to return `dom_folds + k`
     (with regression test `ifconv2_reports_cparm_mutations`).
   - Added default-off **`PLIRON_REPEAT_GATE=1`** (Rule 2) skipping `licm2`, `webmerge2`,
     and `memcmpk2` when their first round returned 0 with unchanged size and no mutating
     step fired in between (`licm2` skip preserves `licm2_idle` for `licm3`).
2. **`pliron-clif-opt/src/loadfwd.rs` (`pre`)**:
   - Hoisted empty scratch sets/maps (`empty_set`, `empty_map`, `empty_col`, `invs_sc`,
     `invreg_sc`) out of the `work` loop in `pre`.
   - Switched the 4 `PLIRON_LOADPRE_*` env reads to `pliron_cfg::EnvMemo<bool>` (still
     recorded in `stepcache` read windows).
3. **`pliron-clif-opt/src/stepcache.rs` (`touch`, `read_with_mtime_check`)**:
   - Added `TOUCH_COOLDOWN = 3600s` and `read_with_mtime_check` (single `open()`,
     `metadata().len()` pre-sized `Vec`, skips `set_modified` when file mtime is `< 1h` old).

## 4. Verification

### `PLIRON_REPEAT_GATE=0` vs `1` across all 14 `ctime-v3` inputs (release, `sc0`)

| input | `g0` | `g1` | delta | byte-eq |
|---|---:|---:|---:|:---:|
| `kernels` | 7.944G | 7.855G | -0.089G | **Y** |
| `kernels-wasm` | 5.043G | 4.931G | -0.112G | **Y** |
| `regex-syntax` | 53.345G | 53.325G | -0.020G | **Y** |
| `regex-wasm` | 30.415G | 30.440G | +0.025G | **Y** |
| `syn` | 131.805G | 131.942G | +0.136G | **Y** |
| `aho-corasick` | 30.798G | 30.694G | -0.104G | **Y** |
| `regex-automata` | 134.505G | 134.511G | +0.006G | **Y** |
| `gimli` | 17.299G | 17.260G | -0.040G | **Y** |
| `serde-derive` (`.o`) | 66.866G | 66.760G | -0.105G | **Y** |
| `serde-json` | 16.044G | 16.044G | -0.001G | **Y** |
| `miniz-oxide` | 11.223G | 11.230G | +0.007G | **Y** |
| `num-bigint` | 32.282G | 32.262G | -0.020G | **Y** |
| `unicode-norm` | 3.385G | 3.385G | -0.001G | **Y** |
| `futures-util` | 7.974G | 7.988G | +0.014G | **Y** |
| **Net** | — | — | **-0.305G** | **14/14** |

### Warm `stepcache` Hit Economics (`regex-automata`, `PLIRON_STEPCACHE=1 PLIRON_CGUCACHE=0`)

- Before: `28,719` total samples (`__open` `256` / `0.9%`, `std::fs::read::inner` `185` /
  `0.6%`, `OpenOptions::_open` `90` / `0.3%`, `File::set_times` `48` / `0.2%`,
  `PassConfig::lookup` `64` / `0.2%`, `FunctionStencil::deserialize` `49` / `0.2%`,
  `FunctionStencil::clone` `12`). Total hit path ~`2.1%` of warm compile (vs `48.3%` cold).
- After (`read_with_mtime_check` + `TOUCH_COOLDOWN`): **`File::set_times` `48 → 0`**,
  duplicate `touch` `open()` **`90 → 0`**. Remaining hit path is irreducible single
  `open()` + `read()` + `postcard` decode + one-time `RS_OK` load.

### Remaining Big Opportunities (Next Step)

Because exact-repeat skipping across the 223-step pipeline only recovers ~0.3% (`-0.305G`),
the dominant remaining cold-compile surface is **per-pass idle execution** inside the 36%
no-effect budget (especially `loadfwd3` / `loadfwd2` / `vrp_coupled` / `unroll` / `scopedfwd`
/ `loopvec` — e.g. pass-specific change flags instead of global `change_ver`, and skipping
empty-load/store blocks inside `loadfwd::pre` / `run_deref`).
