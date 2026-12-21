# Inliner Cost-Model Structural Reform: Design Doc (2026-12-21)

Follow-up to the three 2026-12-20 inliner attributions:
- [`2026-12-20-inline-cost-calibration.md`](2026-12-20-inline-cost-calibration.md) (`PLIRON_INLINE_WARMCALLW=1` and `PLIRON_INLINE_NOSCAFFOLD=1..4`)
- [`2026-12-20-pulldown-inline-cost-attribution.md`](2026-12-20-pulldown-inline-cost-attribution.md) (`pulldown-cmark` `in6k` `-4.72M` ins, 3-layer inflation, 46–86% pre-`srcfwd2` shrinkage)
- [`2026-12-20-inline-switchshape.md`](2026-12-20-inline-switchshape.md) (bottom-up self-blinding, stale `single` snapshot, free-callee growth accounting)

---

## 1. What the inliner cost model is FOR

A single sentence:

> **Rank every candidate call site by `(expected execution frequency × post-optimization speedup) / post-optimization code-size growth`, and inline the highest-ratio sites within the code-size budget — without paying quadratic compile time.**

More concretely, at a call site `caller → callee`:
1. **Size term (denominator / budget charge)**: the **net post-optimization machine-code size** added to `caller` after `sroa`, `srcfwd`, `phisimp`, `constload`, `devirt`, `guardelim`, `constbr_ir`, lowering, and CLIF passes run — **not** the raw pre-optimization LLVM-dialect IR op count.
2. **Benefit term (numerator)**:
   - Call/prologue/ABI-marshalling overhead eliminated (weighted by **warm** execution frequency — `#[cold]` / noreturn panic blocks contribute ~0 runtime cycles).
   - Downstream simplification unlocked by exposing site constants, non-escaping allocas, constant fn pointers, or eliminated memory round-trips inside `callee`.
3. **Frequency weight**: how often the call site runs relative to the module (PGO counts when available; loop depth and cold/doomed dominance statically).
4. **Compounding / phase-ordering requirement**:
   - Bottom-up inlining + post-inline simplification (`sroa`/`constload`/`guardelim`) compound: tiny `#[inline(always)]` adapters must inline early, AND post-inline callers must still get `sroa`/`constload`.
   - Callers must be scored **without** compensating errors so that improving one estimator strictly improves ranking instead of acting as a disguised global threshold bump.

---

## 2. Every place the current implementation diverges

Grounded in `pliron-ir-opt/src/inline.rs`, `pliron-ir-opt/src/inline_cost.rs`, `src/cgupool.rs`, and the 2026-12-20 attributions:

### D1. Wrong unit measured — raw pre-opt IR ops instead of surviving post-opt ops
- `callee_info` (`inline.rs:565-692`) counts every op (except `llvm.assume`) as `+1`: `BrOp`, `AllocaOp`, `ConstantOp`, `UndefOp`, `PoisonOp`, `BitcastOp`, `AddrSpaceCastOp`, `FreezeOp`, `llvm.lifetime.*`, `llvm.dbg.*`, and dead pure ops.
- Measured inflation (2026-12-20 attribution, `pulldown-cmark`):
  - `append_text`: `467` IR ops → `92` ARM64 insns (`-80.8%` gone)
  - `scan_nextline`: `923` IR ops (`323` `llvm.br` = 27% of `1,187` total!) → `172` ARM64 insns (`-85.5%` gone)
  - `escape_html_scalar`: `577` IR ops → `337` ARM64 insns (`-45.9%` gone)
  - `parse_line::{closure#0}`: `5,265` IR ops → `1,716` ARM64 insns (`-71.1%` gone)
- Meanwhile, `inline_cost.rs` **already implements** `free_op` (`inline_cost.rs:59-71`) and `lean_cost` (`inline_cost.rs:1020-1165`), which strips scaffolding, unescaped slot loads/stores, and dead pure ops — yet `inline.rs` only invokes it as a narrow fallback (`lean_k <= 32`, `ci.fp >= 4`, or `specref`).

### D2. Pre-simplification measurement timing (`src/cgupool.rs:1893` vs `:2115-2331`)
- `inline` / `inline2` run at `src/cgupool.rs:1893-1934`, **before**:
  - `phisimp`
  - `memcpyopt::run_srcfwd` (`:2115`)
  - `sroa` (`:2125`)
  - `constload` (`:2130`)
  - `devirt` / `guardelim` / `constbr_ir`
- Measured shrinkage: `append_text` drops `479 → 451` through `sroa`, and **`451 → 193` (`-57%`)** between `sroa` and `srcfwd2` (`dumpfn("srcfwd2")` at `:2331` actually dumps *before* `memcpyopt::run_srcfwd`!).
- Callees that are huge only because of un-SROA'd temps, dead panic branches, or redundant block args look 2–5× larger during `inline`/`inline2` than they actually are.

### D3. Compensating-error coupling between `limit=320`, `CALL_OP_W=20`, and `FOLD_USE`/`MEM_USE`
- `limit = 320` was tuned against inflated raw op counts + phantom panic calls.
- `CALL_OP_W = 20` is charged on **panic/cold calls** unless `nwarm == 0 && sn <= limit` (`WARMCALLW=3`, `inline.rs:3321-3341`):
  - `handle_emphasis`: `57` total vs `4` warm → **`+1,060` phantom cost**.
  - `scan_link_label_rest`: `28` total vs `8` warm → **`+400` phantom cost** (missed `t=1,380` by `96`!).
  - `escape_html_scalar`: `15` total vs `3` warm → **`+240` phantom cost**.
- `FOLD_USE = 25` / `MEM_USE = 20` (`inline.rs:237-241`) hand out large additive credits on raw parameter uses (uncapped outside combinators!) to compensate for not simulating specialization or SROA.
- **Consequence proven in `2026-12-20-inline-cost-calibration.md`**: removing scaffolding alone (`NOSCAFFOLD=1`: `+2.62%` `ctime-v3`, `syn +6.26%`, `serde-json +9.67%`) or waiving cold calls alone (`WARMCALLW=1`: `+1.65%` `ctime-v3`, `syn +4.72%`, `regex-automata +3.44%`) **acts like a flat threshold increase**, inflating code size globally without selectively rescuing the genuinely small high-ROI callees.

### D4. Single-pass scoring with narrow special-case escapes
- Most sites are decided solely by raw `ci.n + 20 * ci.ncalls` vs `t`.
- `inline_cost` (`spec_cost_mem_with`, `lean_cost`, `lean_cost_ref_with`) only triggers behind narrow gates (`spec`, `specmin`, `specleaf_here`, `specref_here`, `lean_k`, `leancost_w`).
- Borderline sites (`cost` in `(t, 4*t]`) — where raw scaffolding variance is largest and post-opt prediction error decides real wins vs bloat — never get evaluated by the refined estimator.

### D5. Binary/coarse execution frequency & growth-budget mismatch
- Without PGO, frequency is a binary `in_loop` bonus (`+limit * lb / 4`), with no distinction between nested loops vs single-level loops, and `doomed_blocks` caps cold sites to `limit / 5`.
- `grown` (`inline.rs:3842`) and `fanin` (`inline.rs:3822`) mix raw `sn` with boosted `t` (e.g., `t` includes `FOLD_USE`/`MEM_USE` credits), and `PLIRON_INLINE_WARMCALLS=3` still blocks loop bonuses for call-carriers above `loop_calls=2` whenever `nwarm_ops` (which includes all `br`/`alloca`/`lifetime` scaffolding!) exceeds the warm-body bound.

### D6. Call-graph / bottom-up invariants (documented 2026-12-20)
- Already fixed behind `DEFAULT_ON`: `PLIRON_INLINE_SINGLE_LIVE` (live caller counts), `PLIRON_INLINE_SWITCHSHAPE` (switch-arm `max` + sticky `comb_shape`), `PLIRON_INLINE_TRAMPOLINE`, `PLIRON_INLINE_LOOPCOMB`.
- Open invariant: any new refined-cost path must charge `grown`, `fanin`, and `single` checks with the **same** consistent unit it scores with (no mixing raw `ci.n` and refined `lean_n`).

---

## 3. Structural Reform Design Space (knobs, iso-size discipline, blast-radius control)

**Core experimental principle: evaluate at iso-size!**
Any change to the cost estimator must be paired with a re-anchored threshold so `ctime-v3` total `.text` (`SIZ`) stays **flat or smaller** (`ΔSIZ <= 0`). A change that only buys speed by inflating `syn` +5% is NOT a cost-model win; a change that matches or shrinks `SIZ` while cutting retired instructions and cycles **proves the estimator actually ranks better**.

### Hunk A — Refined Two-Pass Cost Model (design space `(b)` + `(c)` unified)
**Knob**: `PLIRON_INLINE_TWOPASS=<cap>` (default `0` = off; e.g. `=4` or `=1` with `PLIRON_INLINE_TWOPASS_T=<limit>`, `PLIRON_INLINE_TWOPASS_CALLW=<w>`, `PLIRON_INLINE_TWOPASS_SPEC=0|1`).
- **Pass 1 (cheap, linear — existing `callee_info`)**:
  - Fast-path ordering and legality/EH/recursion/SCC checks unchanged.
  - `raw_cost` still provides quick accept/reject bounds so compile time stays flat (`CMP` overhead target `< 2%`).
- **Pass 2 (refined, borderline only)**:
  - Runs only on **borderline** non-cold, non-`always`, non-`free` sites where the raw score would misclassify: specifically when we are evaluating under the clean post-opt model (`PLIRON_INLINE_TWOPASS_MODE=1`: **score directly in clean post-opt units** for every candidate whose `raw_n <= cap * clean_limit`, instead of falling back to raw!).
  - Uses `inline_cost::lean_cost` (memoized per callee!) — optionally with site-constant folding (`lean_cost_ref_with` / `specmem`) when `args` carry constants or allocas — which **simultaneously**:
    - (c) Discounts **all** zero-code scaffolding (`BrOp`, `AllocaOp`, `ConstantOp`, `UndefOp`, `PoisonOp`, `BitcastOp`, `AddrSpaceCastOp`, `FreezeOp`, `llvm.lifetime.*`, `llvm.dbg.*`, `llvm.assume`), unescaped slot loads/stores, and dead pure ops.
    - Charges `call_w` on **warm calls only** (`ci.nwarm`, eliminating the `+240..+1,060` phantom panic-call cost!).
    - Re-anchors the threshold (`twopass_t`, swept at e.g. `120`, `140`, `160`, `180`, `200`) to hold `ctime-v3` `SIZ` flat or lower!
    - Charges `grown` and `fanin` in the **same clean unit** (`lean_n`) so budget accounting is self-consistent!
  - Keeps a clean `PLIRON_INLINE_TWOPASS_WARMCALL=1|0` sub-knob to isolate warm-call weighting from scaffolding removal at iso-size!

### Hunk B — Post-Simplification `inline` Timing (design space `(a)`)
**Two variants to test independently behind default-off knobs**:
1. **`PLIRON_INLINE_PRECLEAN=1`** (lightweight pre-inline simplification before `inline` in `src/cgupool.rs`):
   - Note `PLIRON_INLINE_CLEAN=1` already exists (`cleanup::clean_all` at `src/cgupool.rs:1825`); check what `clean_all` does vs `phisimp` + `sroa`!
   - Also test **`PLIRON_INLINE_POSTSROA=1`**: run a **second targeted `inline-post` round** right after `sroa` + `constload` + `guardelim` + `constbr_ir` (with `touched`-only cleanup `sroa-fwd2` / `phisimp2` / `sroa2` / `constload2`, reusing the exact pattern `devirt-inline` already uses at `src/cgupool.rs:2174-2206`!).
   - Why `POSTSROA` first instead of moving `inline` entirely after `sroa`:
     - Zero risk to early `always-inline` / `inline` callers that need post-inline `sroa` and `constload`.
     - Callees that shrunk 46–86% during `sroa` + `constload` + `constbr_ir` (like `append_text` `479 → 193`!) are **freshly re-scored on their real post-simplification bodies** with zero cost-model guesswork!
     - Reuses `inline::run` + `sroa::run_in` + `phisimp::run_in` + `constload::run_in` unchanged (tiny, surgical diff in `src/cgupool.rs`!).
2. **Diagnostic check first**: measure the exact per-pass IR op shrinkage on `pulldown-cmark`'s 8 callees (`append_text`, `escape_html_scalar`, `scan_nextline`, `handle_emphasis`, `scan_paragraph_interrupt`, `scan_link_label_rest`, `append_code_text`, `Vec<u8>::reserve`) across `pre-inline → phisimp → srcfwd → sroa → constload → guardelim → constbr_ir → srcfwd2` so we know **which exact pass** gives the `451 → 193` (`-57%`) drop!

### Hunk C — Scaffolding Discount as Part of Structural Re-Anchor (design space `(c)`)
- **Never** evaluate `NOSCAFFOLD` at raw `limit=320` again (already proven to act like a flat threshold raise).
- Instead, evaluate `PLIRON_INLINE_NOSCAFFOLD=1` **paired with a re-anchored `PLIRON_INLINE=<lower>`** (`160`, `180`, `200`, `220`, `240`) so `ctime-v3` `SIZ` matches default (`4,383 KB`) — true iso-size ranking comparison!
- That directly isolates: *is removing `br+alloca+lifetime` + re-anchoring `limit` already a win over raw `n` at equal code size, or do we need full `lean_cost` (slot-mem + dead-pure + constant-folding) or `POSTSROA`?*

### Hunk D — Calibration Diagnostic (`PLIRON_INLINE_CALTRACE`)
- Lightweight observability knob (or python script over `PLIRON_REMARKS` + `PLIRON_DUMPFN` + `llvm-objdump`) that measures **Spearman rank correlation / MAE** between:
  - Raw `callee_info` score (`n + 20 * ncalls`)
  - Scaffolding-free `NOSCAFFOLD=1` score
  - Refined `lean_cost` score (`inline_cost.rs`)
  - Post-`sroa`/`constload`/`constbr_ir` op count
  - **Actual ARM64 machine instruction count** (ground truth!)
  across real functions in `pulldown-cmark`, `syn`, and `miniz-oxide`.
- Having ground-truth correlation immediately tells us **which predictor actually predicts machine cost** before we sweep a single threshold!

---

## 4. Safety, Blast Radius & Verification Plan

1. **All new knobs default-off** (`env_is` / `env_get`, never in `DEFAULT_ON` until gated).
2. **Per-hunk isolation**: measure Hunk D (correlation diagnostic) → Hunk C (iso-size `NOSCAFFOLD=1` + `PLIRON_INLINE` sweep) → Hunk A (`PLIRON_INLINE_TWOPASS` refined `lean_cost` scoring at iso-size) → Hunk B (`PLIRON_INLINE_POSTSROA=1` / pre-inline shrink pass), and only then test combinations.
3. **Evaluation suite for every candidate**:
   - `ctime-v3` 14-crate exact text bytes, `CMP`, `MEM`, `SIZ` (gate: `SIZ <= baseline` for any default-on candidate!).
   - `heldout` 8/8 (`ab.py --rounds 10`: wall, ins, cyc, exact `__text` bytes).
   - `appbench-ext` 5/5 (wall, ins, cyc, checksums).
   - `big-vps` x86-64 `appbench-w11` (8 workloads: exact `instructions:u`, `.text`, checksums) for any candidate considered for flip!
   - `bench/wasm --perturb=8` if wasm thresholds are touched.
4. **Unit tests**: every new helper/mode ships with a unit test in `pliron-ir-opt/src/inline.rs` verifying both off and on behavior.
5. **Flip rule**: flip ONLY clean, iso-size-positive (or smaller-AND-faster) winners, one commit per knob, with `harness/gate.py` green on both macOS ARM64 and Linux x86-64.
