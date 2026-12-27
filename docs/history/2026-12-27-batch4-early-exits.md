# 2026-12-27: Batch 4 Within-Round Early Exits & `loopdel` Exact-Repeat Fix

Follow-up to [`2026-12-27-residual-idle-audit.md`](2026-12-27-residual-idle-audit.md)
(which showed the residual 35% no-effect budget is 99.5% within-round idleness,
not exact cross-round repetition at `0.16%`, and flagged `loopdel` as changing
`1 / 1,233` exact repeats).

## 1. Batch 4 Changes (5 files)

1. **`pliron-clif-opt/src/clifpeep.rs` (`vecslot`)** — returns `0` immediately
   when `func.sized_stack_slots.is_empty()` or when any of
   `(StackAddr, Store, Load)` is absent, skipping `uses`, `edgevals`, `slotval`,
   and the 8-round fixpoint loop.
2. **`pliron-clif-opt/src/pipeline.rs` (`vecslot`)** — tightened
   `.needs(shape::MEM)` to `.needs(shape::SLOT | shape::LOAD | shape::STORE)`.
3. **`pliron-clif-opt/src/ldn.rs` (`run`)** — single pre-scan collects
   `load_blocks` (`>= 3` `vload`s) and `store_blocks` (`>= 3` `vstore`s);
   returns `0` immediately when both are empty (skipping both `Uses::new(func)`
   calls), skips `plan_stores` when `store_blocks` is empty, and reuses the
   first `Uses` for `plan_stores` when `n == 0`.
4. **`pliron-clif-opt/src/mergethread.rs` (`run_with`)** — adds a
   terminator-only pre-check requiring a non-entry block ending in `Brif` to
   two distinct successors neither equal to `b` (and matching a block param of
   `b` when `!eval && !allow_backedge`). Moves `uses_at` construction inside
   `if let Some(p)` so it runs only when a `Plan` succeeds (~0.1% of calls).
5. **`pliron-clif-opt/src/loopdel.rs` (`run`)** — stops dropping
   `fold_inc_overflow(func)`'s return count (`let folded = fold_inc_overflow(func);
   if folded > 0 { an.invalidate(func); }`, returns `folded + n`). This fixes the
   missing mutation report behind the `1 / 1,233` `loopdel` exact-repeat change
   spotted in the residual audit. Also skips `cfg_dt_la` and the loop-deletion
   loop when `an.shape_bits(func) & shape::LOOPS == 0`.

## 2. Unit Tests & Build

- `cargo test -j 1 -p pliron-clif-opt --lib`: **`317 passed; 0 failed`**.
- `cargo build --release -j 1`: succeeded cleanly (zero new warnings).
  Note: `-j 1` was used because `earlyoom` was active on the host alongside
  other lanes.

## 3. `ctime-v3` A/B (`b3` vs `b4`, Release, `sc0`)

| input | `b3` (G) | `b4` (G) | delta (G) | pct | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 7.856 | 7.837 | -0.019 | -0.24% | Y |
| `kernels-wasm` | 4.897 | 4.956 | +0.060 | +1.22% | N |
| `regex-syntax` | 52.755 | 52.664 | -0.090 | -0.17% | N |
| `regex-wasm` | 30.055 | 29.980 | -0.075 | -0.25% | N |
| `syn` | 130.415 | 130.149 | -0.266 | -0.20% | Y |
| `aho-corasick` | 30.346 | 30.472 | +0.126 | +0.41% | N |
| `regex-automata` | 133.177 | 133.211 | +0.034 | +0.03% | N |
| `gimli` | 17.110 | 17.093 | -0.017 | -0.10% | Y |
| `serde-derive` | 65.757 | 65.544 | -0.213 | -0.32% | Y |
| `serde-json` | 15.761 | 15.738 | -0.023 | -0.15% | Y |
| `miniz-oxide` | 11.053 | 11.119 | +0.066 | +0.60% | N |
| `num-bigint` | 31.889 | 31.967 | +0.078 | +0.24% | N |
| `unicode-norm` | 3.366 | 3.356 | -0.010 | -0.29% | Y |
| `futures-util` | 7.874 | 7.894 | +0.020 | +0.25% | Y |
| **TOTAL** | **542.310** | **541.979** | **-0.330** | **-0.06%** | **7/14** |

> **Attribution caveat**: `/tmp/pliron_b3.dylib` was saved from pre-rebase
> `b9b21547`, before `pliron-ir-opt` picked up upstream `f36d23ba` ("Eliminate
> debug-level codegen divergence in clean_fn, irunroll, and inline_move").
> Therefore `b3 -> b4` mixes `f36d23ba` and Batch 4, and the 7 byte-identity
> diffs must **not** be read as Batch 4 regressions or pure 14/14 byte-identity.
> Isolation proof on `kernels-wasm` with **all** Batch 4 passes disabled
> (`PLIRON_VECSLOT=0 PLIRON_MERGETHREAD=0 PLIRON_MERGETHREAD2=0 PLIRON_LOOPDEL=0`;
> `ldn` is aarch64-only): `b3` emitted **`40408 B`** and `b4` emitted
> **`40232 B`** — identical to the unflagged runs, confirming the diff comes
> from `f36d23ba`.

## 4. Cold & Warm `stepcache` Check (`regex-automata`, `PLIRON_CGUCACHE=0`)

Measured with isolated `PLIRON_CACHE_DIR` temporary directories (so neither
side hits or evicts the shared default cache):

| build | `sc0` (G) | cold (G) | warm (G) | speedup | `eq(sc0, cold)` | `eq(cold, warm)` |
|---|---:|---:|---:|---:|:---:|:---:|
| `aa9d2c63` (prior baseline) | — | 139.345 | 65.038 | 2.14x | — | `True` |
| `b3` (`b9b21547`, pre-`f36d23ba`) | 133.122 | 140.680 | 65.391 | 2.15x | `True` | `True` |
| `b4` (`aa9d2c63` + Batch 4) | 133.155 | 141.248 | 65.652 | 2.15x | `True` | `True` |

- Cold compile is essentially flat (`140.680G -> 141.248G` across `f36d23ba` +
  Batch 4, and `133.122G -> 133.155G` with `PLIRON_STEPCACHE=0`), relevant to
  single-shot CubeCL/Burn JIT compilation.
- Warm `stepcache` remains **`2.15x`** faster than cold and 100% byte-identical
  (`eq(sc0, cold)=True`, `eq(cold, warm)=True`).
- *Measurement note*: an initial probe accidentally set `PLIRON_STEPCACHE_DIR`
  (not parsed by `stepcache.rs`), which hit/evicted the shared default cache
  (`199.801G` cold, `65.656G` warm); the table above uses the real
  `PLIRON_CACHE_DIR` env var.

## 5. Remaining Targets & Pending Gates

- **`PLIRON_REPEAT_GATE` and `PLIRON_EFFECT_GATE`** remain **default-off**
  (Rule 2): flip `PLIRON_REPEAT_GATE` in a separate commit only after
  `harness/gate.py --record` and corpus replay are green under lower host load.
- **Re-verify `loopdel` on exact repeats**: confirm `loopdel`'s `1 / 1,233`
  exact-repeat change drops to `0` once `fold_inc_overflow` is counted.
- **Top residual within-round idle passes** (from
  [`2026-12-27-residual-idle-audit.md`](2026-12-27-residual-idle-audit.md)):
  - `unroll` (+ `unroll2`, `unroll3`) — `202.0 ms` idle (`1.96%`, `98.9–100.0%` idle)
  - `loadfwd3` (+ `loadfwd2`, `loadfwd`) — `289.5 ms` idle (`2.81%`)
  - `vrp_coupled` (+ `vrp_post_iv`, `vrp_late2`, `vrp_late`) — `278.0 ms` idle (`2.70%`)
  - `dse` (+ `dse2`, `dse3`) — `234.7 ms` idle (`2.28%`)
  - `uninitcopy0` (+ `uninitcopy`) — `108.9 ms` idle (`1.06%`)
  - `scopedfwd` — `104.3 ms` idle (`1.02%`, `95.9%` idle)
  - `slp2` — `62.6 ms` idle (`0.61%`, `99.5%` idle)
  - `licm3` — `60.2 ms` idle (`0.59%`, `93.0%` idle)
