# 2026-12-26: Inliner Cost-Model Precision Audit (`pulldown-cmark`, `arrow`, `tokio`)

## Executive Summary

Across three independent crates with documented call-boundary or inliner-adjacent gaps — `pulldown-cmark` (`FirstPass` helpers, `+1.89M` at `1.0383x`), `arrow` (`BinaryPredicate::evaluate_array -> BooleanArray::from_unary`), and `tokio` (diffuse `poll` control flow) — exact `PLIRON_REMARKS` extraction and per-callee exact-callgrind counterfactuals (`PLIRON_INLINE_PROBE`, `FREEFRAME`, `WARMCALLS`, `TWOPASS_NOSAVE`, `FREEFRAME_FIRSTLOOP`, `cgu=1`) split the question cleanly into **two real cost-model precision bugs** and **three permanent register-pressure / structural boundaries**:

1. **Two Pass 1 vs Pass 2 cost-model precision fixes landed default-on**:
   - `PLIRON_INLINE_TWOPASS_WARMLEAF` (`pliron-ir-opt/src/inline.rs`): Pass 1's `warm_leaf` loop-bonus eligibility ran on raw uncleaned `ci.nwarm_ops` and raw `sn`, stripping warm-call-sparse loop helpers whose raw MIR alloca/lifetime/br scaffolding inflated their raw size (`scan_containers` `581 -> 295` lean, `scan_code_fence` `991 -> 182` lean) of their loop bonus (`t = 170` instead of `510`). Re-evaluating `warm_leaf` inside `twopass=2` using the already-computed clean `lc.n` (zero extra IR walks) restores the loop bonus while keeping non-loop `fanin` and `freeframe` guards completely untouched.
   - `PLIRON_INLINE_TWOPASS_ZW_WARMOPS` (`pliron-ir-opt/src/inline.rs`): `twopass_zero_warm` gated its cold/panic `CALL_OP_W` waiver on raw `ci.n <= limit (320)` instead of `ci.nwarm_ops <= limit`, allowing dead `noreturn` panic blocks to disqualify zero-warm-call leaves (`FirstPass::pop`: `n=344`, `nwarm_ops=312`, `16` cold panic calls).
2. **Paired 18/18 x86-64 exact-callgrind sweep (`f8d3aaf5` base vs `TWOPASS_WARMLEAF=1 + TWOPASS_ZW_WARMOPS=1`, 18/18 checksums/stdouts exact)**:
   - **Heldout-8**: **`-2,324,656` exact Ir**, geomean **`0.9982x -> 0.9929x`**, `.text +25.3 KB`, **0 regressions > `+0.08%`**.
     - `pulldown-cmark`: `51,118,045 -> 49,687,490` (**`-1,430,555`**, **`-2.80%`**, `1.0383x -> 1.0093x`, closing **76%** of its `+1.89M` remainder).
     - `rust-protobuf`: `68,884,708 -> 67,980,756` (**`-903,952`**, **`-1.31%`**, `0.9877x -> 0.9747x`, **`.text -84 B`**).
   - **Popular-10**: `-112` net Ir, **0 regressions across all 10 crates** (`.text +0 B` on 7/10 crates; `syn` `SIZ` flat at `0.71x -> 0.71x`).
3. **Permanent documented boundaries (closing the inliner question)**:
   - **`arrow` `evaluate_array -> from_unary`**: blocked by `free_big_frame_blocked` (`size + n = 3279 > freeframe = 1600`). Loosening `FREEFRAME` globally regresses `pulldown-cmark` (`+182k`) and `syn` (`+0.5%`), and even a loop-free-caller-only relaxation (`FREEFRAME_FIRSTLOOP`) regresses `regex` (`+624k`, `+1.39%`) while delivering `+0` on `arrow` even after all 9 `from_unary` symbols are inlined away (`from_unary_syms = 0`).
   - **`pulldown-cmark` remaining `+456k` (`1.0093x`)**: remaining non-inlined `FirstPass` bodies (`parse_fenced_code_block` `n=2494`, `parse_paragraph` `n=2779`, `parse_block` `n=5685`, `parse_line::{closure#0}` `n=5623`, `handle_inline_pass1` `n=5669`) are giant single-caller frames where inlining loses the register-pressure war (`FREEFRAME=999999` `+182k`), and forcing `Tree::append_text` (18 sites) regresses by **`+546,247`** (`+1.07%`).
   - **`tokio` diffuse `poll` control flow**: not inliner-refusal-bound (`wl_zw` `-21` insns, `FREEFRAME_FIRSTLOOP` `+14` insns; prior `LEAN`/`LEAN_WARM`/`LEAN_TP=3` moved `-4` insns).

---

## 1. Exact `PLIRON_REMARKS` Audit & Counterfactuals

### 1.1 `pulldown-cmark` (`base = 51,118,079`, `1.0383x` vs LLVM `49,230,360`)

Exact `PLIRON_REMARKS` refusals on the hot `FirstPass` call sites:

| Call site (caller -> callee) | Exact remark / raw vs lean | Precision diagnosis |
|---|---|---|
| `parse_line::{closure#0}` -> `scan_containers` | `n=581`, `warm=2/495`, `lc.n=295`, `calls=2` in loop (`t=170` instead of `510`) | **Precision bug 1 (`TWOPASS_WARMLEAF`)**: Pass 1 rejected `warm_leaf` on raw `nwarm_ops` / raw `sn` before Pass 2 collapsed MIR scaffolding `581 -> 295` |
| `parse_line::{closure#0}` -> `scan_code_fence` | `n=991`, `lc.n=182` in loop (`t=170` instead of `510`) | **Precision bug 1 (`TWOPASS_WARMLEAF`)**: raw MIR scaffolding inflated `182` lean ops to `991` raw ops, disqualifying Pass 1 `warm_leaf` |
| `FirstPass` loop callers -> `FirstPass::pop` | `n=344`, `warm=0/312`, `16` cold panic calls (`cost=520` vs `200`, `t=170` -> `510`) | **Precision bug 1 + 2 (`TWOPASS_WARMLEAF` + `TWOPASS_ZW_WARMOPS`)**: raw `ci.n=344 > limit=320` disabled `twopass_zero_warm` despite `nwarm_ops=312 <= 320` and `nwarm=0`, adding `+320` cold-panic `CALL_OP_W` penalty |
| `parse_line::{closure#0}` -> `Tree::append_text` | 18 sites, non-loop `fanin` cap | **Accurate refusal**: forcing it regresses **`+546,247`** (`51,664,326`) via frame bloat across 15 sites in `parse_line::{closure#0}` |
| `parse_block` / `parse_line` -> `parse_fenced_code_block` (`n=2494`), `parse_paragraph` (`n=2779`), `parse_block` (`n=5685`), `parse_line::{closure#0}` (`n=5623`), `handle_inline_pass1` (`n=5669`) | `free_big_frame_blocked` / `growth` | **Accurate refusal**: forcing `FREEFRAME=999999` regresses **`+181,604`** (`51,299,683`) via x86-64 register-pressure spills |

Exact-callgrind counterfactuals on `pulldown-cmark` (x86-64, checksums exact):

| Variant | Exact Ir | Delta vs base | Ratio vs LLVM | Notes |
|---|---:|---:|---:|---|
| `base` (`f8d3aaf5`) | 51,118,079 | — | 1.0383x | `.text = 673,792 B` |
| `probe scan_containers` | 49,884,497 | **-1,233,582** | 1.0133x | Pure loop-boundary win |
| `probe scan_code_fence` | 50,648,090 | **-469,989** | 1.0288x | `.text -120 B` |
| `probe FirstPass::pop` | 50,727,283 | **-390,796** | 1.0304x | Zero-warm leaf rescued |
| `probe Tree::append_text` | 51,664,326 | **+546,247** | 1.0494x | **Regresses** (fanin guard right) |
| `probe {pop, scan_code_fence, scan_containers}` | 49,412,663 | **-1,705,416** | 1.0037x | Oracle upper bound for the 3 sites |
| `PLIRON_INLINE_FREEFRAME=999999` | 51,299,683 | **+181,604** | 1.0420x | **Regresses** (giant single-caller frame pressure) |
| `cgu=1` | 51,948,536 | **+830,457** | 1.0552x | **Regresses** |
| `PLIRON_INLINE_TWOPASS_WARMLEAF=1` alone | 50,078,326 | **-1,039,719** | 1.0172x | Captures `scan_containers` + `scan_code_fence` |
| **`TWOPASS_WARMLEAF=1 + TWOPASS_ZW_WARMOPS=1`** | **49,687,490** | **-1,430,555** | **1.0093x** | Captures all 3 sites (84% of oracle) with zero global collateral |

### 1.2 `arrow` (`BinaryPredicate::evaluate_array -> BooleanArray::from_unary`)

- Exact `PLIRON_REMARKS` refusal:
  `reject (score) n=1733 calls=35 warm=17/1509 cost=2433 t=320 size=1546`, blocked from `free = true` by `free_big_frame_blocked` (`size + n = 3279 > freeframe = 1600`).
- **Counterfactuals tested**:
  1. `PLIRON_INLINE_FREEFRAME=999999`: regresses `pulldown-cmark` (`+182k`) and `syn` (`+0.5%`, see `2026-12-14-wave4-specref.md`), and on clean paired `popular-arrow` (`2x - 1x`) moved `-21` exact Ir (`0.00%`).
  2. Targeted `PLIRON_INLINE_FREEFRAME_FIRSTLOOP=1` (allowing single-caller `free` over `freeframe` only when the caller itself has no loops and the call site is outside loops — matching `evaluate_array -> from_unary` exactly): successfully inlined all 9 `from_unary` instances (`from_unary_syms: 9 -> 0`), yet delivered **`+0` exact Ir** on `popular-arrow` while regressing **`regex` by `+624,265` (`+1.39%`)** (large single-caller state-machine helpers merged into outer wrappers). Prototype reverted.
- **Verdict**: `evaluate_array -> from_unary` is **not** a cost-model precision bug; `from_unary`'s `+1.83M` gap vs LLVM is its internal `try_call_indirect` EH / 6-GPR loop body (already documented in `2026-12-26-arrow-x64-wave2.md`), not the single outer call into `evaluate_array`. `free_big_frame_blocked` is doing real register-pressure protection and must stay.

### 1.3 `tokio` (`popular-tokio`, diffuse `poll` control flow)

- Exact `PLIRON_REMARKS` on `popular-tokio` show only cold `drop_glue`s and giant state-machine frames (`poll_notified` `n=3389`, `LocalSet::tick` `n=2106`), consistent with `2026-12-26-tokio-x64-wave3.md` (`+364k` dynamic calls total; `LEAN`/`LEAN_WARM`/`LEAN_TP=3` moved `-4` insns).
- Confirmed under both `wl_zw` (`268,205,048 -> 268,205,027`, **`-21` Ir**, `.text +1,226 B`) and `FREEFRAME_FIRSTLOOP` (`+14` Ir).
- **Verdict**: `tokio`'s remaining gap is diffuse coroutine `Poll`/`Option` control flow, not inliner precision refusals.

---

## 2. Implementation & Unit Test

Both fixes live in `pliron-ir-opt/src/inline.rs` (Commit 1 opt-in, Commit 2 flipped default-on in `pliron-cfg/src/lib.rs::DEFAULT_ON` with `=0` off switches):

1. **`PLIRON_INLINE_TWOPASS_WARMLEAF`**: track `loop_bonus_given` in Pass 1; inside `twopass_mode == 2`, if `!loop_bonus_given && model && warm_fanin && ci.nwarm <= loop_calls && lc.n <= warm_ops_bound(twopass_t, lb) && fanin > 0 && lc.n * callers <= t * fanin && loops.contains(&b)`, add `limit * lb / 4` (capped at `limit * MAX_T`) to `t_for_tp` before `twopass_threshold(...)`. Zero extra IR walks (reuses `lc.n` already computed by `twopass=2`) and keeps `eff_t` conservative for post-twopass `fanin`.
2. **`PLIRON_INLINE_TWOPASS_ZW_WARMOPS`**: in `twopass_zero_warm`, compare `ci.nwarm_ops <= limit` instead of `ci.n <= limit` when `ci.nwarm == 0`.
3. **Bidirectional unit test** (`pliron-ir-opt/src/inline.rs::twopass_warmleaf_and_zw_warmops_rescue_scaffolded_loop_leaf`): constructs a multi-caller loop leaf bloated by MIR alloca/store/load scaffolding + 18 dead `noreturn` panic calls (`ci.n > 320`, `ci.nwarm == 0`, `ci.nwarm_ops <= 320`) and verifies `(false, false) == 1` call remaining, `(true, false) == 1` call remaining, `(true, true) == 0` calls remaining.

---

## 3. Full Paired 18/18 x86-64 Verification (`f8d3aaf5` base vs `wl_zw`)

All 18 builds compiled cleanly on `big-vps` (`x86_64-unknown-linux-gnu`), timed under exact Valgrind Callgrind (`2x - 1x` for Popular-10, full deterministic run for Heldout-8), with **18/18 checksums/stdouts bit-exact**.

### 3.1 Heldout-8 x86-64 (Board LLVM baseline from `2026-12-26-heldout-x64.md`)

| Program | Board LLVM | `base` (`f8d3aaf5`) | `wl_zw` | Delta | % | Ratio vs LLVM | `.text` delta | Checksum |
|---|---:|---:|---:|---:|---:|---:|---:|:---:|
| `regex` | 48,799,666 | 44,539,839 | 44,542,276 | +2,437 | +0.005% | 0.9128x | +10,504 B | OK |
| `rust-json` | 53,519,737 | 51,174,504 | 51,161,349 | -13,155 | -0.03% | 0.9559x | +120 B | OK |
| `rust-compression` | 40,261,203 | 38,874,771 | 38,875,230 | +459 | +0.00% | 0.9656x | +964 B | OK |
| `rust-protobuf` | 69,745,709 | 68,884,708 | **67,980,756** | **-903,952** | **-1.31%** | **0.9747x** | **-84 B** | OK |
| `blake3-scalar` | 42,882,043 | 43,144,307 | 43,144,335 | +28 | +0.00% | 1.0061x | +0 B | OK |
| `pulldown-cmark` | 49,230,360 | 51,118,045 | **49,687,490** | **-1,430,555** | **-2.80%** | **1.0093x** | +10,204 B | OK |
| `blind-sig` | 30,879,482 | 31,940,564 | 31,966,258 | +25,694 | +0.08% | 1.0352x | +1,116 B | OK |
| `rust-html-rewriter` | 54,487,892 | 58,911,143 | 58,905,531 | -5,612 | -0.01% | 1.0811x | +2,492 B | OK |
| **Total / Geomean** | **389,806,092** | **388,587,881** | **386,263,225** | **-2,324,656** | **-0.60%** | **0.9929x** (was 0.9982x) | **+25,316 B** | **8/8 OK** |

Unweighted sum ratio vs LLVM drops from `0.9969x` to **`0.9909x`** (**`-3.54M` instructions below LLVM** across the 8 held-out programs).

### 3.2 Popular-10 x86-64 (`2x - 1x` exact Callgrind, `POPULAR_THREADS=1`)

| Crate | `base` (`f8d3aaf5`) | `wl_zw` | Delta | % | `.text` delta | Checksum |
|---|---:|---:|---:|---:|---:|:---:|
| `blake3` | 30,113,227 | 30,114,425 | +1,198 | +0.00% | +0 B | OK |
| `httparse` | 126,420,032 | 126,420,032 | +0 | +0.00% | +0 B | OK |
| `sha2` | 90,713,633 | 90,713,633 | +0 | +0.00% | +0 B | OK |
| `rayon` | 65,730,936 | 65,730,935 | -1 | -0.00% | +0 B | OK |
| `zstd` | 342,342,936 | 342,342,936 | +0 | +0.00% | +0 B | OK |
| `csv` | 497,768,091 | 497,768,091 | +0 | +0.00% | +0 B | OK |
| `image` | 395,833,130 | 395,833,130 | +0 | +0.00% | +0 B | OK |
| `ripgrep` | 609,400,301 | 609,399,013 | -1,288 | -0.00% | +9,764 B | OK |
| `arrow` | 207,823,632 | 207,823,632 | +0 | +0.00% | +97,412 B | OK |
| `tokio` | 268,205,048 | 268,205,027 | -21 | -0.00% | +1,226 B | OK |
| **Net** | — | — | **-112** | **0.00%** | — | **10/10 OK** |

### 3.3 Compile-Time & Code-Size Sanity (`ctime-v3`, macOS aarch64 debug dylib)

- `syn`: SIZ **`0.71x -> 0.71x`** (0.00% code-size change)
- `regex-syntax`: SIZ `1.16x -> 1.18x`

---

## 4. Documented Closure of the Inliner Question

Combined with `2026-12-26-html-rewriter-x64-inliner.md` (which ruled out global `TWOPASS_WARMCALL`, `TWOPASS_NONORET`, `TWOPASS_FANIN`, and `FREEFRAME` expansion), this audit closes the x86-64 inliner precision question:

- **Fixed**: Pass 1 vs Pass 2 raw-vs-lean / warm-ops precision mismatches on loop-body helpers (`TWOPASS_WARMLEAF`, `TWOPASS_ZW_WARMOPS`), recovering `-2.32M` on Heldout-8 (`pulldown-cmark` `1.0093x`, `rust-protobuf` `0.9747x`, Heldout-8 geomean **`0.9929x`**) with zero regressions across all 10 Popular crates.
- **Confirmed closed boundaries**:
  - `free_big_frame_blocked` (`FREEFRAME=1600`): protects x86-64's 6 callee-saved GPRs across `pulldown-cmark` (`+182k`), `regex` (`+624k`), and `syn` (`+0.5%`); does not help `arrow`'s `from_unary` (`+0` when bypassed).
  - Non-loop `fanin` cap: protects `pulldown-cmark`'s `Tree::append_text` (`+546k` when forced) and `html-rewriter` (`+546k`).
  - `tokio` `poll` gap: diffuse coroutine control flow, not inliner rejections.
