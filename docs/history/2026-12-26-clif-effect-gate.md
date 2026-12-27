# 2026-12-26: CLIF Effect Gate PoC & `loadfwd` Empty-Block Skip

Implementation of Phases 1 and 2 from
[`2026-12-26-clif-invalidation-design.md`](2026-12-26-clif-invalidation-design.md):

1. **Phase 1 (`pliron-clif-opt/src/loadfwd.rs`)**:
   - Replaced the full-layout `InstructionData::Load` scan in `run_deref` with a single
     reachable-block `ldst_of(func, &rpo) -> (SecondaryMap<Block, bool>, bool)` pass that
     computes both `has_ldst` (breaking early on the first `Load`) and `has_load`.
   - Recomputes `has_ldst` after `pre` mutates the function (`k > 0`) for subsequent rounds.
   - Skips `transfer(...)` when `av.is_empty() && !has_ldst[b]` in both `pre` and the main
     forward fixpoint (exact identity: in `transfer`, only `Load` and `Store` arms insert
     into `av`; calls and other `can_store` ops only kill).
2. **Phase 2 (`pliron-clif-opt/src/pipeline.rs`)**:
   - Added `pub mod effect` with 8 coarse mutation domains (`CFG`, `MEM`, `ADDR`, `CONST`,
     `LOOP`, `SLOT`, `CALL`, `VALUE`), `ALL = u32::MAX`, and
     `LF_RELEVANT = CFG | MEM | ADDR | CONST | SLOT | CALL`.
   - Added `Step::effects: u32` (defaulting conservatively to `effect::ALL` in `step()`,
     `cstep()`, and every `Step { ... }` literal) plus `.effects(mask)` builder.
   - Narrowed the 6 audited steps between `loadfwd2` and `loadfwd3`:
     - `effect::VALUE`: `mask01`, `sgntest`, `selxor`, `coldret`
     - `effect::VALUE | effect::CONST`: `ovkill2`, `cmpcancel`
     - Kept `egraph2` at `effect::ALL` for this PoC.
   - Added `Analysis::dirty_lf2: Option<u32>` and `dirty_lf2_steps: Vec<&'static str>`,
     default-off `PLIRON_EFFECT_GATE=1`, and self-verifying `PLIRON_EFFECT_CHECK=1`
     (which disables skipping and asserts `k == 0 && s1 == s0` on `loadfwd3` whenever
     `dirty_lf2 & LF_RELEVANT == 0`).
   - Clears `an.dirty_lf2 = None` immediately once any `LF_RELEVANT` bit is OR'd in, so
     subsequent mutating steps stop paying for `sz0` snapshots.

## 1. Key Finding: `s_egraph` Unconditionally Returns `1`

`PLIRON_STATS=1` on `regex-automata` (`lg=0 eg=0`, `lg=1 eg=0`, `lg=1 eg=1`) showed
identical counts across all three configurations:

- `loadfwd2` firing lines: **246** (all three)
- `egraph2` firing lines: **1,532** / 1,537 functions (all three)
- Total `loads forwarded`: **11,003**; `peepholes`: **36,615** (all three)

Root cause: `s_egraph` (`pliron-clif-opt/src/pipeline.rs:3640`) unconditionally returns
`1` (`// 1 = the egraph ran on this function`) whenever `egraph_safe()` is true, even
when the egraph made no mutation. Because `egraph2` runs immediately before `loadfwd3` and
stays `effect::ALL`, it marks `fired = true` on 99.7% of functions and clears both
`an.lf2_idle` and `an.dirty_lf2` before `loadfwd3` is reached.

## 2. Audit (`PLIRON_EFFECT_CHECK=1`, Skipping Disabled)

All **14/14** `ctime-v3` inputs passed with exit code 0 and **0** `PLIRON_EFFECT_CHECK`
violations (`PLIRON_EFFECT_GATE=0 PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`).

*(Coverage caveat: because `s_egraph` always returns `1` when `egraph_safe()` is true,
`can_skip_eff` was only exercised on functions where `egraph2` returned `0`. Re-running
`PLIRON_EFFECT_CHECK=1` after teaching `egraph2` to report actual mutation vs "ran" is
required before declaring `PLIRON_EFFECT_GATE` default-on.)*

## 3. Verification & Measurements (`ctime-v3`, Release, `sc0`)

`PLIRON_EFFECT_GATE=0` vs `PLIRON_EFFECT_GATE=1` (`PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`,
`.o` members compared by SHA-256 inside `.rlib`, `--emit=obj` for `serde-derive`):

| input | `g0` | `g1` | delta | byte-eq |
|---|---:|---:|---:|:---:|
| `kernels` | 7.880G | 7.876G | -0.004G | **Y** |
| `kernels-wasm` | 5.036G | 4.931G | -0.104G | **Y** |
| `regex-syntax` | 53.442G | 53.497G | +0.055G | **Y** |
| `regex-wasm` | 30.403G | 30.382G | -0.020G | **Y** |
| `syn` | 132.169G | 131.804G | -0.365G | **Y** |
| `aho-corasick` | 30.653G | 30.675G | +0.022G | **Y** |
| `regex-automata` | 134.208G | 134.211G | +0.003G | **Y** |
| `gimli` | 17.225G | 17.252G | +0.027G | **Y** |
| `serde-derive` (`.o`) | 66.763G | 66.778G | +0.015G | **Y** |
| `serde-json` | 15.988G | 16.020G | +0.031G | **Y** |
| `miniz-oxide` | 11.212G | 11.192G | -0.020G | **Y** |
| `num-bigint` | 32.285G | 32.315G | +0.030G | **Y** |
| `unicode-norm` | 3.381G | 3.374G | -0.007G | **Y** |
| `futures-util` | 7.927G | 7.934G | +0.008G | **Y** |
| **TOTAL** | **548.571G** | **548.243G** | **-0.328G** | **14/14** |

- **Bookkeeping overhead on small crates**: `kernels -0.004G`, `unicode-norm -0.007G`,
  `futures-util +0.008G` — indistinguishable from noise thanks to immediate
  `an.dirty_lf2 = None` drop when `LF_RELEVANT` fires.
- **Phase 1 vs prior `g0` baseline**
  ([`2026-12-26-clif-pipeline-floor-audit.md`](2026-12-26-clif-pipeline-floor-audit.md),
  `548.928G`): `548.928G -> 548.571G` (`-0.357G`, `-0.07%`).

## 4. Tests

Passed (`cargo test -j 1 -p pliron-clif-opt --test ...`):
- `analysis_memo` (1/1)
- `loadpre_carry` (2/2)
- `loadpre_guards` (2/2)
- `loadpre_loopguard` (1/1)
- `no_hardcoded_pointer_type` (2/2)
- `stepcache_knobs` (2/2)

Not run due to sustained host load (`131.93` at 00:12): `pliron-clif-opt --lib`
(`ifconv2_reports_cparm_mutations`), `harness/gate.py`, and corpus replay.
`PLIRON_REPEAT_GATE` and `PLIRON_EFFECT_GATE` remain **default-off** per Rule 2.

## 5. Next Steps

1. Make `s_egraph` distinguish real mutation from "ran" (without altering
   `PLIRON_STATS`'s `egraph 1 <fn>` coverage denominator), then re-run
   `PLIRON_EFFECT_CHECK=1` across `ctime-v3` and the corpus to get full `loadfwd3`
   audit coverage and measure true skip counts/savings for both `PLIRON_LOADFWD3_GATE`
   and `PLIRON_EFFECT_GATE`.
2. Add a targeted `pliron-clif-opt` unit test covering `dirty_lf2` tracking and
   `PLIRON_EFFECT_CHECK` assertions independently of `egraph2`.
3. Under lower host load, run `ifconv2_reports_cparm_mutations` and `harness/gate.py`,
   then flip `PLIRON_REPEAT_GATE` default-on in a separate commit.
