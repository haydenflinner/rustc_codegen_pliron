# 2026-12-27: Residual Idle Audit, Unit-Test Fix, Warm Stepcache & `PLIRON_REPEAT_GATE` Qualification

Follow-up to [`2026-12-27-idle-pass-early-exits.md`](2026-12-27-idle-pass-early-exits.md)
(Batches 1–3, `-3.954G` / `-0.72%` on `ctime-v3`, 42/42 byte-identical).

## 1. Fixes & Unit-Test Verification (`pliron-clif-opt`)

Running the full **317** `pliron-clif-opt --lib` unit tests caught one real regression
from Batch 2 plus confirmed the pending `ifconv2_reports_cparm_mutations` test:

- **`pliron-clif-opt/src/slp.rs`**: `packs_blockparam_i32x4_gathers_across_load_and_const_preds`
  failed because returning early on `!has_store_pair` bypassed
  `vectorize_i32x4_blockparam_gathers` and `pair_inv_stores` (which act on vector stores
  and `splat`/`insertlane` gathers). Fixed to guard only `try_block` (and
  `cfg_dt`/`PosMap`/`TakenMap` when `xpack` will not run), keeping
  `vectorize_i32x4_blockparam_gathers`, `pair_inv_stores`, and `remove_dead_insts`
  running unconditionally. Re-verified: **passed (`ok`)**.
- **`pliron-clif-opt/src/vrp.rs`**: removed the now-unused `CfgDtLa` import warning.
- **`pipeline::tests::ifconv2_reports_cparm_mutations`**: **passed (`ok`)**.
- Result across `pliron-clif-opt --lib`: **317/317 passed** (316/317 before the `slp.rs`
  fix + 1/1 on the fixed test).

## 2. Post-Batches Residual Idle Distribution (Release `clif-check bench`, `regex-automata`, 1,537 fns)

Built `target/release/clif-check` and re-recorded `regex-automata`'s pre-pipeline corpus:
**no-effect time `3.5s` of `10.3s` (`35%`)**, total step sum `10,267.7 ms`.

### Harvested (dropped out of top 40 completely)
- `rangefold0` (was #7, `110.6 ms` / `0.76%`, 99.9% idle) → **gone** (`< 23.9 ms`)
- `demand` (was #27, `57.3 ms` / `0.40%`, 100.0% idle) → **gone**
- `slotconst` (was #14, `83.3 ms` / `0.57%`) → **gone**
- `slp2`: `0.90%` → `0.61%` (`62.6 ms`, 99.5% idle)
- `loopvec`: `0.58%` → `0.47%` (`48.7 ms`, 97.9% idle)

### New Top Residual Idle Passes (Release)

| pass | `tot ms` | `% pipe` | `idle ms` | `% all` | `% idle` |
|---|---:|---:|---:|---:|---:|
| `unroll` (+ `unroll2`, `unroll3`) | 443.8 | 4.32% | 202.0 | 1.96% | 99.4% / 98.9% / 100.0% |
| `loadfwd3` (+ `loadfwd2`, `loadfwd`) | 817.0 | 7.96% | 289.5 | 2.81% | 95.0% / 89.6% / 71.8% |
| `scopedfwd` | 247.7 | 2.41% | 104.3 | 1.02% | 95.9% |
| `dse` (+ `dse2`, `dse3`) | 334.4 | 3.26% | 234.7 | 2.28% | 92.2% / 95.2% / 98.0% |
| `vrp_coupled` (+ `vrp_post_iv`, `vrp_late2`, `vrp_late`) | 438.4 | 4.27% | 278.0 | 2.70% | 99.0% / 94.5% / 95.1% / 79.9% |
| `uninitcopy0` (+ `uninitcopy`) | 188.9 | 1.84% | 108.9 | 1.06% | 93.3% / 99.3% |
| `slp2` | 67.9 | 0.66% | 62.6 | 0.61% | 99.5% |
| `licm3` | 139.7 | 1.36% | 60.2 | 0.59% | 93.0% |
| `mergethread` (+ `mergethread2`) | 93.5 | 0.92% | 86.9 | 0.84% | 99.9% / 99.8% |
| `loopdel` | 46.7 | 0.45% | 44.9 | 0.44% | 99.6% |
| `vecslot`, `celim`, `bittab`, `bittab2`, `ldn`, `memcmpk`, `selchain` | — | — | 229.8 | 2.24% | 98.8–100.0% |

### Cross-Round Exact Repeats (Release)

Total exact zero-change repeat waste is only **`16.9 ms` of `10,267.7 ms` (`0.16%`)**:

| step | repeats | changed | time |
|---|---:|---:|---:|
| `webmerge2` | 1,104 | 0 | 6.5 ms |
| `loopdel` | 1,233 | **1** | 2.7 ms |
| `selknown` | 832 | 0 | 2.4 ms |
| `licm2` | 735 | 0 | 826.4 µs |
| `bittab2` | 273 | 0 | 481.9 µs |
| `joincmp2` | 874 | 0 | 429.7 µs |
| `copypair2` | 271 | 0 | 364.7 µs |
| `lcse4` | 344 | 0 | 327.7 µs |
| `nfold2` | 720 | 0 | 302.2 µs |
| `lcse2` | 255 | 0 | 289.3 µs |

**Key strategic findings**:
1. **The remaining 35% no-effect budget is 99.5% within-round / cross-pass idleness,
   NOT exact cross-round repetition (`0.16%`).**
2. **Cross-round `vrp` gating under `change_ver`** (`vrp_late2`, `vrp_coupled`,
   `vrp_post_iv`) would skip `< 51.2 µs` across all 1,537 functions (none appeared in
   the top-25 repeat table because non-`vrp` mutating steps intervene between every
   pair of `vrp` rounds), so we deliberately did **not** add dead `vrp_idle` plumbing.
3. **`loopdel` changed `1 / 1,233` exact repeats** — do NOT add `loopdel` to
   `PLIRON_REPEAT_GATE` until that 1 function is audited (possible missing mutation
   count in a step between `loopdel` #1 and #2, like `s_ifconv2`).

## 3. Warm `stepcache` Check (`regex-automata`, `PLIRON_STEPCACHE=1 PLIRON_CGUCACHE=0`)

- Cold: **`139.345G`**
- Warm: **`65.038G`**
- Speedup: **`2.14x`**, **`eq=True`** (all `.o` members byte-identical)

No warm-compile regression from the early-exit pre-scans.

## 4. `PLIRON_REPEAT_GATE` Re-Qualification (`ctime-v3`, Release, `sc0`)

Interleaved A/B (`PLIRON_REPEAT_GATE=0` vs `1`, post-Batches 1–3):

| input | `rg0` | `rg1` | delta | eq |
|---|---:|---:|---:|:---:|
| `kernels` | 7.987G | 7.771G | -0.216G | Y |
| `kernels-wasm` | 4.890G | 4.977G | +0.087G | Y |
| `regex-syntax` | 52.733G | 52.687G | -0.046G | Y |
| `regex-wasm` | 30.040G | 30.017G | -0.024G | Y |
| `syn` | 130.544G | 130.285G | -0.260G | Y |
| `aho-corasick` | 30.391G | 30.332G | -0.059G | Y |
| `regex-automata` | 132.799G | 132.678G | -0.121G | Y |
| `gimli` | 17.096G | 17.084G | -0.012G | Y |
| `serde-derive` | 65.852G | 65.717G | -0.135G | Y |
| `serde-json` | 15.800G | 15.786G | -0.015G | Y |
| `miniz-oxide` | 11.084G | 11.066G | -0.018G | Y |
| `num-bigint` | 31.913G | 31.876G | -0.037G | Y |
| `unicode-norm` | 3.364G | 3.371G | +0.007G | Y |
| `futures-util` | 7.931G | 7.905G | -0.025G | Y |
| **TOTAL** | **542.426G** | **541.553G** | **-0.873G** | **14/14** |

- **14/14 byte-identical**, **12/14 crates improved**, **`-0.873G` (`-0.16%`)**.
- Kept **default-off** pending a full green `harness/gate.py` + corpus replay under
  lower host load (currently `128.14` at 01:16; Rule 2 requires gate and corpus clean
  before adding to `DEFAULT_ON`).

## 5. Next Highest-ROI Targets

1. Run `harness/gate.py --record` + flip `PLIRON_REPEAT_GATE` in a separate commit
   once host load drops.
2. Audit why `loopdel` fired on `1 / 1,233` exact repeats.
3. For real remaining compile-time points (CubeCL/Burn pillar): attack **within-round
   idleness** in `unroll` (`118 ms`, 99.4% idle), `scopedfwd` (`104 ms`, 95.9% idle),
   `vrp_coupled` (`86 ms`, 99.0% idle — direct coupled-IV pre-check), `dse`/`dse2`/`dse3`
   (`235 ms`), `uninitcopy0` (`70 ms`), `slp2` (`63 ms`), `mergethread` (`56 ms`),
   `vecslot` (`40 ms`, 100.0% idle), and `ldn` (`31 ms`, 100.0% idle).
