# 2026-12-27: CLIF Idle-Pass Early-Exit Audit (`regex-automata`, 1,537 fns)

Follow-up to [`2026-12-27-effect-gate-blockers.md`](2026-12-27-effect-gate-blockers.md).
Rather than building complex structural memory/dominance checks past `edgespec`,
`mergechain`, and `csweep2` for `loadfwd3` alone (`1.2 s` / `1.48%` of CLIF time), this
audits the full **36% no-effect budget** (`5.2 s` of `14.6 s` in
`target/debug/clif-check bench` on `regex-automata`, 1,537 functions; `14,493.9 ms` sum
of per-step timings) to rank passes by `idle_time × skip_feasibility`.

*(Note: `clif-check bench` ran the debug binary, so ratios — `% pipe`, `% idle`, and
relative step ranks — are exact for pass selection; absolute ms values are ~5× slower than
release.)*

## Prioritized Audit Table (Report Before Implementing)

| rank | pass | `% pipe` | `% idle` | `idle ms` (`us/call`) | proposed exact cheap skip condition | est. savings (`% pipe`)* |
|---:|---|---:|---:|---:|---|---:|
| 1 | `unroll` (+ `unroll2`, `unroll3`) | 3.90% (1.19 + 2.31 + 0.40) | 99.4% / 98.7% / 100.0% | 281.3 ms (129.2 / 47.9 / 41.1) | Require `shape::LOOPS` on all 3 rounds; iterate `la.loops()` headers directly in `unroll::run_round` instead of scanning every block via `blocks: Vec<Block>` + `candidate()`; skip `unroll3` when `unroll2` was idle with no `LOOP \| CFG \| CONST` change | **~1.2–1.6%** (~180–230 ms) |
| 2 | `scopedfwd` | 2.57% | 95.7% | 159.3 ms (134.3) | Before `scoped_probe` runs a full `run_deref` availability fixpoint, check in `O(insts)` that `func` has both a `Store`/`Call` AND a `Load` whose address is derived from a `SCOPED_REG` root (otherwise the scoped fact can never shelter a loc) | **~0.8–1.0%** (~115–145 ms) |
| 3 | `rangefold0` | 0.77% | 99.9% | 110.6 ms (81.4) | `rangefold::run_early` currently calls `func.clone()` whenever `>= 4` compares-to-const exist and throws the clone away 99.9% of the time (`1/1,359` fired). Require `>= 2` compares on the **same** resolved value (or dry-check `bound_pairs` read-only) **before** cloning `func` | **~0.7%** (~95–105 ms) |
| 4 | `uninitcopy0` (+ `uninitcopy`) | 1.44% (0.97 + 0.47) | 92.8% / 99.3% | 140.2 ms (58.4 / 44.8) | Both currently build `Uses::new(func)` + `slot_uses_untracked` + forward may-write dataflow on every function with any stack slot. In `O(loads)` before `Uses::new`, require an `ExplicitSlot` of size `>= 16` AND at least one plain `notrap` `store(load(ss+off), dst)` pair | **~0.7–0.85%** (~100–125 ms) |
| 5 | `vrp_coupled` (+ `vrp_late2`, `vrp_post_iv`, `vrp_late`) | 3.36%+ (0.95 + 1.01 + 1.01 + 0.39+) | 98.8% / 94.8% / 94.0% / 78.5% | 382.3 ms (95.6 / 81.6 / 63.1 / 41.1) | `vrp_coupled` targets coupled IV loops yet gates only on `shape::CONDBR` — check `shape::LOOPS` (after confirming no non-loop `vrp_late2` residue). Skip `vrp_late2`/`vrp_coupled`/`vrp_post_iv` when no compare/branch/constant/loop changed since the previous `vrp` round | **~1.1–1.8%** (~160–260 ms) |
| 6 | `slp2` (+ `slp`) | 2.68% (0.90 + 1.78) | 99.4% / 74.2% | 192.2 ms (91.5 / 49.9) | `slp::run_stores` calls `vecsel::merge_nested_eq_selects`, `run_acc` (loop accumulator scan), and `Uses::new(func)` on all 1,359 functions. Cheap pre-scan for `>= 2` same-block stores OR a loop (when `acc_on`) OR nested `eq`-selects before `run_acc`/`Uses` | **~0.6–0.8%** (~85–115 ms) |
| 7 | `dse3` (+ `dse`, `dse2`) | 2.65% (0.77 + 1.16 + 0.72) | 98.0% / 91.8% / 94.9% | 258.6 ms (76.9 / 65.0 / 48.4) | `dse::run` currently exits early only when there are **0** plain `notrap` stores (`dse.rs:857`). Require `>= 2` stores OR `>= 1` store to a stack slot (exit-dead candidate) before CFG/alias/iso/dataflow setup | **~0.4–0.9%** (~60–130 ms) |
| 8 | `demand` | 0.40% | 100.0% | 57.3 ms (42.2) | `demand::run` allocates a full-function `users: FxHashMap<Value, Vec<Inst>>` (`demand.rs:70`) before checking whether any `bxor(x, k)` with `0 < k < all` exists. 5-line `Bxor` + `iconst` pre-scan skips nearly 100% of calls | **~0.35–0.40%** (~50–55 ms) |
| 9 | `slotconst` | 0.65% | 89.5% | 83.3 ms (61.3) | Add `shape::SLOT \| shape::STORE` gate + `if func.sized_stack_slots.is_empty() { return 0; }` before `single_read_slots(func)` and the full `FuncCursor` walk | **~0.3–0.45%** (~45–65 ms) |
| 10 | `loopvec` | 1.16% | 98.2% | 83.7 ms (61.6) | Fast per-loop pre-filter before `gather`: skip loops containing calls, `black_box`, `try_call`, indirect branches, or lacking any load/reduction, plus skip loops whose CFG/memory did not change since an earlier failed check | **~0.3–0.45%** (~45–65 ms) |
| 11 | `loadfwd3` (+ `loadfwd2`, `loadfwd`) | 6.41% (1.51 + 1.36 + 3.54) | 94.8% / 88.7% / 70.6% | 303.3 ms (94.4 / 64.8 / 64.0) | Beyond Phase 1's `has_ldst` empty-block skip (landed in `04bd6eb0`): require `>= 2` loads OR `>= 1` store OR (`has_load && has_loop`) inside `ldst_of` (a single load with no store and no loop can never forward or hoist) | **~0.2–0.5%** (~30–70 ms) |
| 12 | `ovkill2`, `bittab2`, `mergethread2`, `webmerge2`, `loopdel` | 2.27% (0.45 + 0.36 + 0.56 + 0.47 + 0.40) | 99.7% / 99.9% / 99.8% / 99.0% / 99.6% | 300.1 ms | Flip `PLIRON_REPEAT_GATE` (covers `webmerge2`: 995/1,359 repeats, 0 changed) and extend to `loopdel` (1,113/2,718 repeats, 0 changed); add cheap shape pre-checks to `bittab2` (`>= 3` chained compares on one value) and `mergethread2` (join block with constant preds) | **~0.3–0.7%** (~45–100 ms) |

*\*Estimated savings assume conservative 60–90% capture of the idle time for exact cheap
O(relevant-state) pre-checks, subtracting ~1–5 µs/call for the pre-scan. Total estimated
savings across ranks 1–12: **~7.0–10.5% of the CLIF pipeline** (~1.0–1.5 s of the 5.2 s
idle budget — roughly **20–30%** of all no-effect time, or ~10× larger than the
`loadfwd3`-only ceiling).*

## Recommended Implementation Order

Start with the **smallest, highest-ROI, zero-risk** batch (all pure per-pass internal
early-exits, zero pipeline invalidation coupling, trivially byte-identical):

1. **Batch 1 (quick wins, ~1.9%–2.2% of CLIF pipeline)**:
   - `rangefold0` (dry-check / same-value compare pair before `func.clone()`)
   - `demand` (`bxor(x, const)` pre-scan before `users` map)
   - `uninitcopy` / `uninitcopy0` (`ExplicitSlot >= 16` + `store(load(ss+off), dst)` pre-scan before `Uses::new`)
   - `slotconst` (`sized_stack_slots.is_empty()` + `shape::SLOT | shape::STORE`)
2. **Batch 2 (biggest single passes, ~2.6%–3.4% of CLIF pipeline)**:
   - `unroll` / `unroll2` / `unroll3` (iterate `la.loops()` headers directly + `shape::LOOPS`)
   - `scopedfwd` (`SCOPED_REG`-rooted load + store/call pre-scan before `scoped_probe`)
   - `slp2` (`>= 2` same-block stores / loop / nested eq-selects before `run_acc` + `Uses`)
3. **Batch 3 (multi-round families, ~1.8%–3.2% of CLIF pipeline)**:
   - `vrp_coupled` / `vrp_late2` / `vrp_post_iv`
   - `dse` / `dse2` / `dse3`
   - `loopvec` per-loop pre-filter
   - `loadfwd` `>= 2 loads || >= 1 store || (load && loop)`
