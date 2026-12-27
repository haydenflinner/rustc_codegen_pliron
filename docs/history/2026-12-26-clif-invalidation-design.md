# 2026-12-26: Pass-Specific Invalidation & Empty-Block Skipping Design

Design proposal for cutting the 36% no-effect budget in the 223-step CLIF pipeline
(follow-up to [`2026-12-26-clif-pipeline-floor-audit.md`](2026-12-26-clif-pipeline-floor-audit.md)).
No pipeline implementation changes in this commit — design review precedes implementation.

---

## 1. Current Ground Truth (`regex-automata`, `sc0`, release, 16 CGUs)

From `PLIRON_TIMING=1` (`target/release` dylib, load ~143 — treat deltas <100 ms as noise,
relative magnitudes as exact):

| family | round 1 | round 2 | round 3 | total | notes |
|---|---:|---:|---:|---:|---|
| `jumpthread` | 1,529–1,941 ms | 130–279 ms (`jtround`) | — | ~1,735–2,148 ms | #1 single family |
| `loadfwd` | 861–996 ms | 373–507 ms (90% idle) | 306–425 ms (95% idle) | ~1,757–2,246 ms | + `scopedfwd` 416–489 ms (96% idle) |
| `licm` | 557–743 ms | 385–583 ms | 244–434 ms | ~1,254–1,760 ms | |
| `ifconv2` | 1,433–1,509 ms | — | — | ~1,433–1,509 ms | includes `cparm` |
| `egraph` | 663–798 ms | 489–548 ms | — | ~1,230–1,330 ms | |
| `unroll` | 293–387 ms | — | — | ~293–387 ms | 99.3% idle |
| `vrp_coupled` | 149–252 ms | — | — | ~149–252 ms | 98.9% idle |

Key structural facts verified in the code:
- **`s_scopedfwd`** (`pipeline.rs:5194`) already has `.needs(shape::LOAD)`, but runs
  `loadfwd::scoped_probe(|| s_loadfwd2(p, an))` (a full `run_deref` pass) and then runs
  `s_loadfwd2(p, an)` **a second time** whenever the probe returns `> 0`.
- **`loadfwd::run_deref`** (`loadfwd.rs:3858`) scans every instruction of every block for
  `InstructionData::Load` even when `pipeline.rs` already gated it with `.needs(shape::LOAD)`.
- **`loadfwd3`** (`pipeline.rs:8196`) runs immediately after **`egraph2`** (`489–548 ms`),
  which exists specifically to GVN-merge addresses/constants that expose duplicate loads.
- **`PLIRON_LOADFWD3_NOPRE`** (`pipeline.rs:5102`) already notes the 3rd `LOADPRE` pass
  (`pre` = 39% of `loadfwd`) is often redundant, though toggling it changes codegen and is
  a separate runtime-verified lever (not output-neutral).

---

## 2. Granularity Decision: `u32` Effect Domain Bitmask (NOT Per-Block / Per-Value)

**Recommendation: coarse `u32` effect/dirty-domain bitmask right next to `shape: u32`.**

Why per-block / per-value tracking is a trap here:
1. `loadfwd`, `licm`, `egraph`, and `jumpthread` are **global** dataflow/CFG/GVN passes.
   A single changed store, alias, edge, or constant in block `b` invalidates memory facts in
   every block reachable from or dominated by `b` (and any enclosing loop). Maintaining
   per-block/per-value dirty sets across 200+ steps adds allocation, merge, and reachability
   cost that can exceed the block scan it tries to skip.
2. Correctness fragility scales with granularity: even scalar mutation counting broke
   `futures-util` when `s_ifconv2` dropped `cparm_k` and `s_licm` dropped `dom_folds`
   (fixed in `b07a1d9f`). Per-block dirty tracking multiplies that silent-miscompile surface
   across every pass in `DEFAULT`.

What pays off at near-zero cost (**0 heap allocs, 1 bitwise OR per fired step, 1 AND per gate**):

```rust
pub mod effect {
    pub const CFG: u32   = 1 << 0; // edges, blocks, terminators
    pub const MEM: u32   = 1 << 1; // loads, stores, atomics, stack ops, aliasing calls
    pub const ADDR: u32  = 1 << 2; // pointer/address arithmetic, GVN merges, ptr selects
    pub const CONST: u32 = 1 << 3; // folded/materialized constants, branch/select conds
    pub const LOOP: u32  = 1 << 4; // loop headers, latches, preheaders, unrolling
    pub const SLOT: u32  = 1 << 5; // stack slot promotion, merging, splitting
    pub const CALL: u32  = 1 << 6; // calls added/removed/rewritten/expanded
    pub const VALUE: u32 = 1 << 7; // pure-ALU/bitwise/compare rewrites (non-addr, non-const)
    pub const ALL: u32   = u32::MAX; // conservative default until audited
}
```

Integration in `Step` and `Analysis`:
- `Step::effects: u32` — **defaults to `effect::ALL`** (exact same semantics as global
  `change_ver` until a step is explicitly audited and narrowed).
- On each gated consumer (starting with `loadfwd3`, then `loadfwd2`), keep one `u32`
  dirty mask in `Analysis`:
  - `dirty_lf2: u32` cleared when `loadfwd2` runs idle (`!fired`), set to `u32::MAX` when
    `loadfwd2` fires (or wasn't run).
  - Whenever **any** `s.mutates` step fires (`k > 0 || size_changed`), execute
    `an.dirty_lf2 |= s.effects`.
  - `loadfwd3` skips iff `(an.dirty_lf2 & LF_RELEVANT) == 0`, where:
    `LF_RELEVANT = effect::CFG | effect::MEM | effect::ADDR | effect::CONST | effect::SLOT | effect::CALL`.
    (Notice `CONST` and `ADDR` are included conservatively because `egraph2` GVN-merges
    addresses and `cmp3`/`demanded` can fold dynamic offsets or pointer selects.)
- If `egraph2` itself fires, keeping it as `effect::ALL` initially is conservative; only if
  measurement shows `egraph2` blocks too many skips do we have `egraph2` report a 2-bit
  `(changed_any, changed_mem_or_addr)` flag (still O(1), zero heap alloc).

---

## 3. Correctness & Miscompile Prevention

1. **Conservative default**: every step starts with `effects: effect::ALL`. Under-declaring
   is impossible for unaudited steps; narrowing is opt-in per step after code audit.
2. **Self-verifying audit mode (`PLIRON_EFFECT_CHECK=1`)**: never skips the gated pass;
   when the gate *would* have skipped, runs the pass anyway and asserts
   `k == 0 && size_unchanged` (recording the offending `s.name` mask on failure). Running
   `std`, `clcg`, `smoke`, and `fuzz` under `PLIRON_EFFECT_CHECK=1` turns corpus replay
   into an automatic soundness check.
3. **Hard mutation invariant**: `run_step` tracks `k > 0 || size_changed` (with the
   `s_ifconv2`/`s_licm` fixes already landed in `b07a1d9f`). Under `PLIRON_EFFECT_CHECK=1`,
   optionally assert no step returning `k == 0 && s1 == s0` changes `edge_fp` / inst hash.
4. **Output-neutrality gate**: `diffcheck`, corpus replay, and **14/14 `ctime-v3`
   byte-identical `.o` comparisons** before any new gate flips default-on.

---

## 4. Orthogonal Cheaper Win: Empty/Pure-Block Skipping in `loadfwd::pre` & `run_deref`

This win is **provably 100% output-neutral** (exact mathematical identity) and needs no
cross-pass effect declarations:

- Inside `loadfwd::pre` (`loadfwd.rs:5352`, 39% of `loadfwd`):
  - Track a dense `has_mem: SecondaryMap<Block, bool>` (~1 byte/block, built during the
    initial `rpo` walk or lazily on first visit): `true` iff the block contains any load,
    store, atomic, stack access, or call that can mutate `Avail`.
  - In the `work` loop, when `av.is_empty() && !has_mem[b]`, **skip calling `transfer(...)`
    completely** (`transfer(empty, no-mem-block) == empty`): just record empty `Avail` if
    `out[b]` was absent and enqueue successors on that first visit.
  - Because `loadfwd` runs 3–4× per function (`scopedfwd`, `loadfwd`, `loadfwd2`,
    `loadfwd3`), every pure arithmetic / forwarding / branch block skips `transfer` and
    its `NrMemo` probes on every round.
- Inside `loadfwd::run_deref` (`loadfwd.rs:3858`):
  - Skip the redundant full-function `InstructionData::Load` scan when the caller already
    verified `shape::LOAD` (pass `known_has_load: bool` or rely on `.needs(shape::LOAD)`).
- Secondary follow-up for `s_scopedfwd` (`pipeline.rs:5194`):
  - Measure how often `scoped_probe` returns `> 0` and triggers a **second** full
    `run_deref` pass; if significant, avoid double-executing `run_deref` on hits.

---

## 5. Phased Rollout Plan

1. **Phase 1 — Zero-risk, strictly exact wins**:
   - Implement `has_mem` empty-block skip in `loadfwd::pre` (and main forward pass when
     `av.is_empty()`). Measure + verify 14/14 `ctime-v3` byte-identical.
   - Skip redundant `InstructionData::Load` pre-scan in `run_deref` when caller already
     checked `shape::LOAD`.
   - Once host load drops below current `143` (where `pliron-clif-opt --lib` test compiles
     hit `SIGTERM`), run `ifconv2_reports_cparm_mutations` + `gate.py` and flip
     `PLIRON_REPEAT_GATE` default-on in its own commit (already 14/14 byte-identical,
     net `-0.305G`).
2. **Phase 2 — `u32` effect-bitmask PoC on `loadfwd3` (default-off `PLIRON_EFFECT_GATE=1`)**:
   - Add `pub mod effect`, `Step::effects` (default `ALL`), `Analysis::dirty_lf2`, and
     `PLIRON_EFFECT_CHECK=1`.
   - Audit non-memory/non-address passes between `loadfwd2` and `loadfwd3`; verify 0
     violations across `smoke`, `std`, `clcg`, and `ra_corpus` under `PLIRON_EFFECT_CHECK=1`.
   - Measure skip rate and `ctime-v3` delta (14/14 byte-identical).
3. **Phase 3 — Expand only if Phase 2 pays off**:
   - Add `dirty_lf` (`loadfwd2`), `dirty_licm` (`licm2`/`licm3`), `dirty_vrp` (`vrp_coupled`).
   - Only if `egraph2` blocks most `loadfwd3` skips, add a 2-bit summary return from
     `egraph2` (no per-block/per-value tracking).
   - Inspect `scopedfwd` double-run on probe hits.

---

## 6. Pending Verification Note (`PLIRON_REPEAT_GATE` & Unit Test)

- Current host load is **`143.38`** (`26 GiB` free). Earlier `pliron-clif-opt --lib` test
  compiles hit `SIGTERM` at load `145–229`, so `ifconv2_reports_cparm_mutations` has not yet
  been executed as a `--lib` binary (it passed typecheck; `10/10` integration tests passed).
- Per Rule 2, `PLIRON_REPEAT_GATE` remains default-off until the gate/unit test runs cleanly
  and we flip it in its own commit (evidence already ready: `14/14` `ctime-v3` byte-identical,
  net `-0.305G`).
