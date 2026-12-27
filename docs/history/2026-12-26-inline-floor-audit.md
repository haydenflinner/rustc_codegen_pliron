# 2026-12-26: `inline::run` Structural Cost-Model Audit & Linear-Floor Cuts

Follow-up to the cold-compile profile in [`2026-12-26-compile-time-board.md`](2026-12-26-compile-time-board.md)
(where `inline::run` appeared as the largest IR-opt frame on `regex-automata` `sc0`).

## 1. Verdict on the Structural Hypothesis

**Pliron does NOT clone callee bodies for cost evaluation.**

- (b) **Cloning during costing**: `pliron-ir-opt/src/inline_cost.rs` (`cost_of_ref_cap`,
  `clean_cost_ref_with`, `spec_cost_ref_with`, `lean_cost_le_with`) already works like
  LLVM's `CallAnalyzer` — it walks the callee IR in-place with `Known` + `SlotMem`
  without cloning a single block or op. `clone_blocks_into_pairs` only runs inside
  `inline_call_impl` when the inline decision is **yes**.
- (a) **Bottom-up cost summaries**: `inline.rs` already memoizes per-callee summaries
  (`infos`, `lean_memo`, `lean_over`, `twopass_memo`, `refsetups`, `tagcache`) and
  carries them from `inline` → `inline2` (`PLIRON_INLINE_CARRY=1`).
- (c) **Unique scoring pass**: `PLIRON_INLINE_QSTATS=1` on `regex-automata` `sc0`
  shows cross-query duplication is small — **all 296 duplicate `cost` walks in `PHASE full`
  came from one cache-key mismatch** (`twopass_spec_cache` vs `twopass_memo`, fixed below).

## 2. `PLIRON_INLINE_QSTATS=1` Before vs After (`regex-automata`, `sc0`, release)

| phase | kind | before calls / ops (repeats, %) | after calls / ops (repeats, %) |
|---|---|---:|---:|
| `always` | `info` | 6,296 / 275,754 (0, 0.0%) | 6,285 / 275,722 (0, 0.0%) |
| `always` | `tags` | 298 / 37,588 (0, 0.0%) | 298 / 37,588 (0, 0.0%) |
| `full` | `info` | 6,702 / 1,218,104 (0, 0.0%) | 6,702 / 1,227,544 (0, 0.0%) |
| `full` | `tags` | 5,534 / 671,749 (3, 0.0%) | 5,537 / 676,590 (3, 0.0%) |
| `full` | `setup` | 2,768 / 711,103 (0, 0.0%) | 2,768 / 720,315 (0, 0.0%) |
| `full` | **`cost`** | **3,466 / 836,713 (296 / 44,776, 5.4%)** | **3,170 / 801,390 (0 / 0, 0.0%)** |
| `sites` | `cost` | 24 / 5,998 (0, 0.0%) | 24 / 6,256 (0, 0.0%) |
| `touched` | `tags` | 61 / 16,974 (51 / 13,082, 77.1%) | 63 / 17,489 (51 / 13,082, 74.8%) |
| `touched` | `cost` | 23 / 42,380 (2 / 1,437, 3.4%) | 22 / 43,296 (0 / 0, 0.0%) |

*Note: "before" ran the `8538b491` release dylib; "after" ran `e1ce655e` (which includes
`06d688ca` `TWOPASS_WARMLEAF` / `ZW_WARMOPS` defaults, explaining the slightly higher raw
ops in `full`). Every `cost` repeat in `full` and `touched` dropped to exact **0**.*

## 3. `samply` Breakdown of `inline::run` (`regex-automata`, `sc0`, release)

*(With `PLIRON_INLINE_TWOPASS_WARMLEAF=0 PLIRON_INLINE_TWOPASS_ZW_WARMOPS=0` for the
"after" profile to match `8538b491`.)*

- **Before**: `2,254 / 34,975` samples (**6.4%** of total CPU)
  - `inline_call_impl`: 694 (30.8% — `clone_blocks_into_pairs` 214, `ptr_base_memo` 66, `move_blocks_into` 25)
  - `callee_tags`: 257 (11.4% — `tag_value` 88, `Vec::grow_one` 18)
  - `clean_cost_ref_with`: 205 (9.1% — `slot_base` 45, `eval` 28, `free_op` 12, `erasable` 11, `live_edges` 11)
  - `callee_info`: 178 (7.9% — `param_uses` 75, `cond_params` 17)
  - `loop_blocks`: 96 (4.3%), `doomed_blocks`: 80 (3.5%), `Adj::build`: 73 (3.2%), `CalleeMemo::get`: 62 (2.8%), `ref_setup`: 62 (2.8%), `purge_dead`: 41 (1.8%), `lean_cost_le`: 40 (1.8%), `ref_consts_in`: 36 (1.6%), `spec_cost_ref_with`: 27 (1.2%)
- **After**: `2,340 / 43,265` samples (**5.4%** of total CPU)
  - `inline_call_impl`: 756 (32.3%)
  - `clean_cost_ref_with`: 224 (9.6%)
  - `callee_tags`: 206 (**8.8%**, down from 11.4%)
  - `callee_info`: 195 (8.3%)
  - `loop_blocks`: 113 (4.8%), `ref_setup`: 96 (4.1% — absorbed `lean_cost_le`'s internal setups), `doomed_blocks`: 82 (3.5%), `CalleeMemo::get`: 74 (3.2%), `Adj::build`: 62 (2.7%), `ref_consts_in`: 42 (1.8%), `purge_dead`: 32 (1.4%), `cost_of_ref_cap`: 20 (0.9%), `spec_cost_ref_with`: 12 (0.5%)
  - `lean_cost_le` direct frame: **0** (reuses `refsetups`)

## 4. Output-Neutral Cuts Landed

1. **`pliron-ir-opt/src/inline.rs` (`twopass_spec_cache` vs `twopass_memo`)**: gate
   `twopass_spec_cache` on `ConstVal::Bits(_) | ConstVal::Zero` (matching what
   `cost_of_ref_cap` actually reads from `actuals`) instead of `const_arg || st.allocas.contains`.
   Calls passing allocas or `ConstVal::Sym` now hit `twopass_memo` directly (0 `Vec`
   alloc, 0 duplicate walk). Eliminated **all 296/296** `full` and **2/2** `touched`
   `cost` repeats.
2. **`pliron-ir-opt/src/inline_cost.rs` + `inline.rs` (`lean_cost_le_with`)**: reuse
   `refsetups` for both `lean_cost_le` call sites instead of calling `ref_setup` from scratch.
3. **`pliron-ir-opt/src/inline.rs` (`param_uses_in`)**: pass `entry` and `has_switch`
   from `callee_info`'s existing block scan, early-returning on `nparams == 0` and skipping
   `blocks(ctx, f)` + `switch_arm_owners` on every switch-free callee.
4. **`pliron-ir-opt/src/inline_cost.rs` + `inline.rs`**: hoist `PLIRON_INLINE_NOOPCALL`
   and `PLIRON_INLINE_SWITCHSHAPE` out of inner per-op/per-callee loops; use `SmallVec`
   + `BrOp` fast path in `live_edges`, remove per-terminator `taken: FxHashSet` +
   `succs: Vec` in `slotflow`, pre-size `live`/`done` in `cost_of_ref_cap`, pre-reserve
   `CalleeTags` vecs in `callee_tags`.
5. **`pliron-ir-opt/src/inline.rs` (`always_only`)**: skip eager `add_info!` for uncalled,
   unmodified `always_inline` functions in `PHASE always` (lazy `infos` and `st.comb_shape`
   remain identical).

## 5. Verification & Remaining Linear Floor

- **Byte-identity**: `16/16` CGU `.o` members inside `libregex_automata.rlib` match the
  `8538b491` baseline byte-for-byte (with `PLIRON_INLINE_TWOPASS_WARMLEAF=0 PLIRON_INLINE_TWOPASS_ZW_WARMOPS=0`).
- **Unit tests**: `cargo test -p pliron-ir-opt --lib` → `236 passed; 0 failed`.
- **Retired instructions (`regex-automata`, `sc0`)**:
  - Matching `8538b491` defaults: `132.834G → 131.987G` (**`-0.847G`, `-0.64%`**;
    cycles `50.627G → 48.681G`, wall `21.71s → 14.11s`).
  - Current `e1ce655e` defaults (includes `06d688ca` runtime-rescuing `WARMLEAF`/`ZW_WARMOPS`):
    14-input `ctime-v3` `sc0`:
    `kernels 8.054G`, `kernels-wasm 5.064G`, `regex-syntax 53.576G`, `regex-wasm 30.333G`,
    `syn 131.958G`, `aho-corasick 30.729G`, `regex-automata 134.598G`, `gimli 17.367G`,
    `serde-derive 92.026G`, `serde-json 16.127G`, `miniz-oxide 11.261G`, `num-bigint 32.408G`,
    `unicode-norm 3.407G`, `futures-util 8.021G`.
    *(Note: `06d688ca` accounts for the `+~2.0G` on `regex-syntax` and `+~2.6G` on
    `regex-automata` from extra rescued loop-leaf inlines for `-2.32M` heldout-8 runtime Ir.)*
- **Honest floor conclusion**: with `0.0%` repeated `info`/`tags`/`setup`/`cost` queries
  in `PHASE full` and zero cloning during costing, `inline::run` (~5.4% of total CPU) is
  now at its linear floor — dominated by `inline_call_impl` (32.3%, actual body splicing of
  accepted sites), in-place cost analysis (16.5%), `callee_tags` (8.8%), `callee_info`
  (8.3%), and caller CFG/call-graph maintenance (15.6%). The cold-compile lane's remaining
  big gains are in the CLIF pipeline (~48% of `regex-automata` samples), not `inline::run`.
