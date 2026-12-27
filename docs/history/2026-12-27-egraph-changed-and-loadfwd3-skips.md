# 2026-12-27: Separating `egraph` "Ran" vs "Changed" & Measuring Real `loadfwd3` Skips

Follow-up to [`2026-12-26-clif-effect-gate.md`](2026-12-26-clif-effect-gate.md), which
found that `s_egraph` unconditionally returned `1` on 1,532/1,537 `regex-automata`
functions, clearing both `lf2_idle` and `dirty_lf2` before `loadfwd3` on 99.7% of functions.

## 1. Mutation-Signal Consumer Audit

Every consumer of `s_egraph`'s return value `k`:

| consumer | location | needs |
|---|---|---|
| `p.log` (`PLIRON_STATS` / `pliron::stats`) | `pipeline.rs:2563` | **"ran"** (`egraph 1 <fn>` / `egraph2 1 <fn>` migration coverage denominator) |
| `stepcache::compute` / `lookup` | `stepcache.rs:2356` | stores/replays `k` alongside `st_out != st_in` (`Variant.func`) |
| `run_step` fixed-point / effect gates | `pipeline.rs:2438` | **"changed"** (`change_ver`, `licm2_idle`, `lf2_idle`, `dirty_lf2`, `licm_idle`, `webmerge_idle`, `memcmpk_idle`) |
| `run_step` `PLIRON_TIMING` `Stats::effect`/`repeat` | `pipeline.rs:2500` | **"changed"** (`eff_ver`, `idle_at`) |
| direct call in `run_pipeline` | `pipeline.rs:3131` | ignores return value |

Because `PLIRON_STATS` needs **ran** semantics while fixed-point/effect gates and
`Stats::effect`/`repeat` need **changed** semantics, we kept **two separate signals**
instead of redefining `k`:

1. **`vendor/cranelift-codegen/src/context.rs`**: added `Context::egraph_changed: bool`
   (documented in `vendor/cranelift-codegen/PLIRON_PATCH.md`), true iff
   `cfg_maybe_changed`, `!renames.is_empty()`,
   `elaborate_func_pre_insts != elaborate_func_post_insts`, or any mutating
   `egraph::Stats` counter (`pure_inst_deduped`, `pure_inst_subsume`,
   `pure_inst_insert_new`, `skeleton_inst_simplified`, `skeleton_inst_gvn`,
   `alias_analysis_removed_*`, `union`, `subsume`, `elaborate_remat`,
   `elaborate_licm_hoist`) is nonzero. Read-only eligibility counters (`remat`) are
   excluded.
2. **`pliron-clif-opt/src/pipeline.rs`**:
   - Added `Analysis::last_changed: Option<bool>`, cleared before every step in `run_step`
     and read via `changed_override.unwrap_or(k > 0)` by both the fixed-point/effect
     gate block and `Stats::effect`/`repeat`.
   - `s_egraph` tracks `changed` across `undefphi`, `divconst`,
     `eliminate_unreachable_code` (pre/post counts), `p.clctx.egraph_changed`, and
     `egraph_recanon`, writes `an.last_changed = Some(changed)`, logs
     `egraph-changed` / `egraph-noop` through `p.log`, and **continues returning `1`**.
   - `s_loadfwd3` logs `loadfwd3-skip-idle`, `loadfwd3-skip-eff`, `loadfwd3-ran`, and
     `loadfwd3-checked-ok` through `p.log` (no-op unless `PLIRON_STATS`/`pliron::stats`
     is enabled).
   - Warm `stepcache` hits leave `an.last_changed = None` (conservatively treated as
     `fired = true`, matching prior behavior).

## 2. Real Skip Counts & `PLIRON_EFFECT_CHECK=1` Audit (`PLIRON_STATS=1`)

All **14/14** `ctime-v3` inputs passed `PLIRON_EFFECT_CHECK=1` (`PLIRON_EFFECT_GATE=0`,
skipping disabled) with **0 violations**. Exact counters on the 6 measured crates:

| crate | `eg-chg` | `eg-nop` | `eg2 1` denom | `lf3-ran` (`lg0`) | `sk-idl` (`lg1 eg0`) | `sk-eff` (`lg1 eg1`) | `chk-ok` | `lf2-hit` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` | 920 | 226 (19.7%) | 572 | 572 | **40 (7.0%)** | 0 | 40 | 113 |
| `regex-automata` | 2,235 | 845 (27.4%) | 1,532 | 1,532 | **73 (4.8%)** | 0 | 73 | 246 |
| `syn` | 3,133 | 1,021 (24.6%) | 2,077 | 2,077 | **132 (6.4%)** | 0 | 132 | 477 |
| `serde-json` | 315 | 136 (30.2%) | 225 | 225 | **27 (12.0%)** | 0 | 27 | 50 |
| `num-bigint` | 341 | 70 (17.0%) | 205 | 205 | **18 (8.8%)** | 0 | 18 | 100 |
| `futures-util` | 42 | 16 (27.6%) | 29 | 29 | **1 (3.4%)** | 0 | 1 | 1 |
| **TOTAL (6 crates)** | **6,986** | **2,314 (24.9%)** | **4,640** | **4,640** | **291 (6.3%)** | **0** | **291** | **987** |

- `egraph2` kept its exact `1` coverage denominator across all 6 crates (`4,640`).
- `PLIRON_LOADFWD3_GATE=1` went from **0 skips → 291 real skips (6.3%)** with **291/291
  `chk-ok`** (0 violations).
- `PLIRON_EFFECT_GATE=1` still adds **0** extra skips (`sk-eff = 0`) because:
  1. Only **6 of the 83 steps** between `loadfwd2` (`pipeline.rs:7733`) and `loadfwd3`
     (`pipeline.rs:8369`) are narrowed out of `effect::ALL`.
  2. `egraph2` itself still reports `egraph_changed = true` on ~70%–83% of functions
     (in `regex-syntax` stats, `alias_analysis_removed_*` fired on only **0.5%–1.5%** of
     runs, while `elaborate_remat` and `pure_inst_deduped` fired far more often).

## 3. `ctime-v3` Byte-Identity & Retired Instructions (Release, `sc0`)

| input | `lg0` | `lg1` | `eg1` | `lg1 - lg0` | `eg1 - lg1` | byte-eq |
|---|---:|---:|---:|---:|---:|:---:|
| `kernels` | 7.891G | 7.867G | 7.879G | -0.024G | +0.012G | **Y** |
| `kernels-wasm` | 4.928G | 4.929G | 4.927G | +0.000G | -0.002G | **Y** |
| `regex-syntax` | 53.258G | 53.171G | 53.220G | -0.088G | +0.049G | **Y** |
| `regex-wasm` | 30.337G | 30.332G | 30.362G | -0.005G | +0.030G | **Y** |
| `syn` | 131.453G | 131.427G | 131.537G | -0.026G | +0.110G | **Y** |
| `aho-corasick` | 30.635G | 30.592G | 30.652G | -0.043G | +0.061G | **Y** |
| `regex-automata` | 133.862G | 133.913G | 134.189G | +0.051G | +0.276G | **Y** |
| `gimli` | 17.204G | 17.201G | 17.188G | -0.003G | -0.013G | **Y** |
| `serde-derive` (`.o`) | 66.647G | 66.559G | 66.557G | -0.088G | -0.002G | **Y** |
| `serde-json` | 15.940G | 15.950G | 15.945G | +0.009G | -0.005G | **Y** |
| `miniz-oxide` | 11.220G | 11.237G | 11.201G | +0.017G | -0.036G | **Y** |
| `num-bigint` | 32.199G | 32.206G | 32.173G | +0.007G | -0.032G | **Y** |
| `unicode-norm` | 3.374G | 3.369G | 3.381G | -0.005G | +0.013G | **Y** |
| `futures-util` | 7.898G | 7.899G | 7.886G | +0.001G | -0.013G | **Y** |
| **TOTAL** | **546.845G** | **546.649G** | **547.096G** | **-0.197G** | **+0.448G** | **14/14** |

- **14/14 byte-identical** across `lg0 == lg1 == eg1`.
- Default-on **`PLIRON_LOADFWD3_GATE=1`** (`lg1 - lg0`) saves **`-0.197G` (-0.04%)** now
  that `egraph_changed` stops falsely clearing `lf2_idle`.
- Default-off **`PLIRON_EFFECT_GATE=1`** (`eg1 - lg1`) shows **`+0.448G` (+0.08%)**
  because it currently adds `0` skips while paying extra `sz0` snapshots until an
  `LF_RELEVANT` step clears `dirty_lf2`.
- *(Note on cross-build totals: `lg0` was `546.845G` vs `548.571G` in the prior build,
  `-1.726G`; because `licm2`→`licm3` does not span `egraph` and single-threaded
  `kernels-wasm` also shifted by `0.105G` between consecutive runs of the prior binary,
  that cross-build delta is not attributed as a pass win.)*

## 4. What It Takes to Capture the Remaining `loadfwd3` Idle Budget

To convert the remaining ~88%–96% of `loadfwd3` calls into skips (and pay back the
`dirty_lf2` bookkeeping cost):

1. **Split `egraph_changed` into domain bits** (`CFG`, `MEM`, `ADDR`, `CALL`, `CONST`,
   `VALUE`): on `regex-syntax`, `alias_analysis_removed_*` fired in only ~0.5%–1.5% of
   runs. The gating question is whether `egraph2` changed any `Load`/`Store`/`Call`
   operand, memory op, or CFG edge — not whether it rematerialized or deduped a pure
   scalar integer.
2. **Narrow the top firing steps among the 77 un-narrowed steps between `loadfwd2` and
   `loadfwd3`** (instrument which step first clears `dirty_lf2` on `regex-automata` so
   we classify by actual block frequency rather than source order).
3. Keep **`PLIRON_EFFECT_GATE` default-off** until `sk-eff` is large enough to beat the
   `+0.448G` bookkeeping overhead (`sz0` snapshots). Consider replacing per-step `sz0`
   snapshots with direct pass-level dirty-bit reporting for zero snapshot overhead.
4. Notice `PLIRON_STATS` `egraph` lines showed `remat` (eligibility) was non-zero on
   92.9% of runs even though `elaborate_remat` was 67.9%; excluding `remat` from
   `egraph_changed` was essential to recover the 24.9% `egraph-noop` rate.
