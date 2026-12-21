# R10 decision-invariant audit (2026-12-21)

Systematic audit of merge, CSE, dedup, cache-invalidation, and IPO summary keys across the pipeline against the R10 invariant: **does the key/input capture everything that changes the outcome?**

Motivated by four bugs in 24h (`edgemerge` missing `remat_def`, inliner stale snapshots, target-asymmetric knob defaults, cost-scratch phase leakage).

## Summary

| # | Surface | Site | Finding | Divergence constructible? | Action |
|---|---|---|---|---|---|
| 1 | `EMITCSE` | `vendor/cranelift-codegen/src/machinst/vcode.rs:5979` | Only checks `dead_slots.contains(&s.index())`, misses `remat_def` when a remat vreg shares spill slot `s` with a plain vreg | **YES** (false kill of remat OR poisoned mirror kills plain reload) | Fixed unconditionally via `emitcse_is_remat_reload` |
| 2 | `stepcache` | `pliron-clif-opt/src/stepcache.rs:889` | `vfacts.nw` hashed as `(v.index(), nw.bits)`, omits `nw.op` and `nw.args[0..2]` | **YES** (`VFacts::nw_of` checks `op` and `args`) | Fixed unconditionally via shared `hash_mutable_facts` |
| 3 | `stepcache` | `pliron-clif-opt/src/stepcache.rs:895` | `vfacts.gep_nuw` hashed as `(v.index(), const_off, scaled_off.map(\|(_, s)\| s))`, omits `g.args[0..2]` and `scaled_off.0` | **YES** (`gep_nuw_iadd_args` checks `args[1]` and `idx`) | Fixed unconditionally via shared `hash_mutable_facts` |
| 4 | `stepcache` | `pliron-clif-opt/src/stepcache.rs:930` | `p.flags` omitted from `fn_inputs` (stale comment claimed only `Gate::ok` reads it); 10 step sites read `p.flags` directly | **YES** (`keep_dbg_slots`, `loopvec`, `Loadfwd`, `Dse`, `slot_dse`, `indvars`) | Fixed unconditionally (`flags_key(p.flags)` in `fn_inputs`) |
| 5 | `stepcache` | `pliron-clif-opt/src/stepcache.rs:1525` | `step_state_hash` (`PLIRON_STEPENTRIES=1`) omits `nonnull`, `frozen`, `noalias`, `scoped_na`, `deref`, `operand_frozen`, `vfacts` | **YES** (`pipeline.rs:3384-3392` and `carry_one` mutate these in place) | Fixed unconditionally via shared `hash_mutable_facts` |
| 6 | `ir-opt` IPO | `pliron-ir-opt/src/nowrite.rs:288` | `unr` omits `!tail` guard (contradicts `nowrite.rs:262` and `willreturn.rs:124`) | **YES** (`tail` call to writer followed by `unreachable` misclassified as `nowrite=false`) | Fixed unconditionally (`!tail && ...`) |
| 7 | `ir-opt` IPO | `pliron-ir-opt/src/callgvn.rs:100` | `writes_impl` treats `invoke` of `nowrite=false` callee as non-writing (contradicts `nowrite.rs:112`) | **YES** (`invoke` writes on panic, pad catches, `callgvn` dedups stale value) | Fixed unconditionally (`st.nowrite.get(c) != Some(&true)` on invokes) |
| 8 | `ir-opt` IPO | `pliron-ir-opt/src/nocapture.rs:124,228` | `solve_mask_fixpoint` / `Capture` silently drop `arg` with `k >= MAX_PARAMS` when `k < n` | Hardening (scanner caps `nparams` at `MAX_PARAMS`, so unreachable today; violates local contract) | Fixed unconditionally (mark `m` captured / `keeps(c, k)`) |
| 9 | `pipeline` | `pliron-clif-opt/src/pipeline.rs:1637` | `flags_key` packs bits `0..=14`, omits `FnFlags::keep_dbg_slots` (bit 15) | **YES** (once `flags_key` is in `stepcache`, `-g -O0` vs `-O0` collide) | Fixed unconditionally (`\| (f.keep_dbg_slots as u64) << 15`) |
| 10 | `pliron-cfg` / `sroa` | `pliron-ir-opt/src/sroa.rs:1154` | `7ac19ecb` added `&& !env_is("PLIRON_SROA_SRETNOSYNC", "1")` to `PLIRON_SROA_NO_PINCOPY_GAP`, thinking `SRETNOSYNC` was opt-in; `SRETNOSYNC` is in `DEFAULT_ON` (`pliron-cfg/src/lib.rs:1661`), silently neutralizing `NO_PINCOPY_GAP` in all default builds (`fft_f64` reverted `1.060x -> 1.126x`) | **YES** (two `DEFAULT_ON` knobs silently cancelled each other; caught only by re-measuring `fft_f64`) | Fixed in `5a7cb6e7` (exempt only whole-alloca `sret` pins under `SRETNOSYNC=1`) |
| 11 | `clifpeep` / `Ranges` | `pliron-clif-opt/src/clifpeep.rs:11965` | `clifpeep` mutates `func` in place (`icmpred`, etc.) while holding a live `Ranges`, violating `Ranges`' rebuild-after-mutation contract; surfaced as stale `FactVars` filter (1 `serde-json` + 24 `serde-derive` diffs in `a75e9eed` before fix) | **YES** (R10 genus in compile-cost clothing: mutation without invalidation) | Fixed in `a75e9eed` via `Ranges::invalidate_fact_vars()` when `n != prev_n` |

## Detailed audit per surface

### 1. VCode edge keys (`vendor/cranelift-codegen/src/machinst/vcode.rs`)

- **`edge_merge_key` (`vcode.rs:7016-7080`):**
  - Key is `(items, succs[0], self.block_order.is_indirect_branch_target(block))`.
  - Excludes `self.entry`, `loop_head[bi]`, `sw_block`, `noret_dead[bi]`, non-`Branch` terminators, and terminators with non-empty `inst_allocs`.
  - `Edit::Move { from, to }` carries `remat: Option<usize>` (defining `InstIndex` when `from.is_stack() && to.as_reg().is_some()` and `rematerialize` succeeds). A plain reload (`None`) and a remat reload (`Some(di)`) cannot merge; two remats with different defs cannot merge.
  - `dead_slots` is function-wide, so `Reg -> Stack(dead_slot)` is suppressed identically in both blocks.
  - `pliron_edge_inst_key` (`isa/x64/inst/mod.rs:2312`, `isa/aarch64/inst/mod.rs:1509`):
    - x64: `LoadExtName` keys `(name, offset, dist, allocs)`; `GprZeros` / `XmmZeros` key `allocs`; `movl_oi` / `movabsq_oi` key `(width, imm, allocs)`. All non-metadata fields captured.
    - aarch64: `LoadExtNameGot` keys `(name, allocs)`; `LoadExtNameNear` keys `(name, offset, allocs)`; `MovWide` keys `(op, imm.bits, imm.shift, size, allocs)`; `MovK` keys `(imm.bits, imm.shift, size, allocs)`; `AluRRR(Orr)` keys `(size, rn==xzr, rm==xzr, allocs)` (with `rn == zero_reg()`); `Nop0`/`Nop4` key `A64Nop`. Complete.
  - `zero_flags` (`vcode.rs:6815`): `flags_dead_after` scans only inside the edge block up to the terminator, so two merged jump-terminated edge blocks with identical pre-terminator items see the same flag liveness. Complete.
  - **Verdict:** Complete.

### 2. `EMITCSE` (`vendor/cranelift-codegen/src/machinst/vcode.rs:3531, 5937-6045`)

- **BUG #1 (fixed unconditionally):** `vcode.rs:5979` checked only `dead_slots.contains(&s.index())` for `Edit::Move { from: Stack(s), to: Reg(r) }`. `dead_slots` is per-slot (`written.difference(&read)`), not per-edit: when a rematerializable vreg `v1` shares spill slot `s` with a non-remat vreg `v2`, `s` stays out of `dead_slots`.
  - *Divergence A:* `v2` reloads `s -> r` (`mirror[r] = s`), then `v1` reloads `s -> r` (`rematerialize(r)`): `EMITCSE` drops `v1`'s remat, leaving `v2` in `r`.
  - *Divergence B:* `v1` reloads `s -> r` (`rematerialize(r)` does not read `s`), `EMITCSE` sets `mirror[r] = s`, then `v2` reloads `s -> r`: `EMITCSE` drops `v2`'s plain reload, leaving `v1` in `r`.
  - *Fix:* `emitcse_is_remat_reload` checks `remat_def` via bounds-checked pointer offset into `regalloc.edits` (matching `RELOADFOLD` at `vcode.rs:5705`). When `dead_slots.contains(&s.index()) || is_remat`, `EMITCSE` calls `mirror.remove(&r)` without suppressing or recording.
- **Other `EMITCSE` checks (complete):**
  - `Reg(r) -> Stack(s)`: checks `dead_slots.contains(&s.index())`; emission uses the exact same `dead_slots` check (`vcode.rs:6796`), so non-dead stores always write `r` to `s`.
  - `Reg(r1) -> Reg(r2)`: copies `mirror[r1]` to `mirror[r2]` or removes `r2`; self-copy `r1 == r2` is a no-op.
  - `Stack -> Stack`: kills all mirrors of `to`.
  - `twoaddr_suppressed[k]` skipped; `RELOADFOLD` removes folded edits from `items` before `EMITCSE` runs.
  - Cross-block inheritance requires sole CFG pred already emitted, empty `canon_dups`, `!poison_entry` (covers all `EDGEHOIST` retargets and `TAILDUP` successors), `!= sw_block`, `!is_indirect_branch_target`.
  - `Inst` writes use `preg_ops[ix].1` (both regs and `Any` spill slots) plus `self.clobbers[ix]`.
  - `dead_slots` probe (`PReg::new(0, RegClass::Int)`): `x64::rematerialize` returns `None` for non-GPR via `WritableGpr::from_writable_reg`, and `aarch64::rematerialize` ignores `dst.class()` on `VecDupImm`/`VecDupFPImm`/`FpuMoveFPImm`. Consistent.

### 3. `clifpeep::cse_key` (`pliron-clif-opt/src/clifpeep.rs:12385-12475`)

Enumerated every Cranelift 0.138 opcode matching `Unary` (50), `UnaryImm` (1), `Binary` (56), `BinaryImm8` (4), and `Ternary` (13) from generated `opcodes.rs`:
- Multi-result / 0-result opcodes in those formats: `isplit` (`Unary`, 2 results), `set_pinned_reg` (`Unary`, 0 results), `stack_switch` (`Ternary`, 0 results), `{u,s}{add,sub,mul}_overflow` (`Binary`, 2 results), `{u,s}{add,sub}_overflow_{cin,bin}` (`Ternary`, 2 results). All three callers (`lcse:13124`, `dgvn:13342`, `rekey:13427`) guard `func.dfg.inst_results(i).len() == 1`.
- Side-effect opcode: `Opcode::BlackBox` (`Unary`, 1 result) is explicitly excluded (`clifpeep.rs:12425`).
- `cse_comm` (`clifpeep.rs:12398`): `Iadd, Imul, Band, Bor, Bxor, Umin, Umax, Smin, Smax, Fadd, Fmul`. `Fmin`/`Fmax` are deliberately excluded (signed zero / NaN ordering); `Fadd`/`Fmul` are value-commutative (Cranelift permits NaN payload nondeterminism).
- `IntCompare` / `FloatCompare`: call `cc.swap_args()` when `a > b`. Exact for IEEE-754 and integer comparisons.
- `SymbolValue`: keyed by `GlobalValue` (uniquely identifies base + offset + symbol).
- Trapping single-result ops (`Udiv`, `Sdiv`, `Urem`, `Srem`, `FcvtToUint`, `FcvtToSint`): all three callers require dominance (`dt.dominates(c, u)` / block order in `lcse` / DFS stack in `dgvn`), so if `u` executes then `c` already executed with identical operands.
- `lcse` calls `untrack` before in-place arg mutation; `dgvn` pops `undo` entries on dominator-subtree exit; `rekey` re-verifies `cse_key(func, c).as_ref() == Some(&k)` and dominance.
- **Verdict:** Complete (under callers' `inst_results.len() == 1` invariant).

### 4. `stepcache` (`pliron-clif-opt/src/stepcache.rs`) and `pipeline::flags_key` (`pliron-clif-opt/src/pipeline.rs`)

- **BUG #2 (fixed unconditionally):** `fn_inputs` (`stepcache.rs:889`) hashed `vfacts.nw` as `(v.index(), nw.bits)`, omitting `nw.op` and `nw.args[0..2]`, which `VFacts::nw_of` inspects.
- **BUG #3 (fixed unconditionally):** `fn_inputs` (`stepcache.rs:895`) hashed `vfacts.gep_nuw` as `(v.index(), g.const_off, g.scaled_off.map(|(_, s)| s))`, omitting `g.args[0..2]` and `g.scaled_off.0` (`Value`), which `VFacts::gep_nuw_iadd_args` inspects.
- **BUG #4 + #9 (fixed unconditionally):** `fn_inputs` (`stepcache.rs:930`) excluded `p.flags` under a stale comment saying only `Gate::ok` reads it; ten step sites read `p.flags` directly (`pipeline.rs:2698,2713,2863,2871,3103,3361,3449,3691,4839,5613`), including `keep_dbg_slots` which `flags_key` (`pipeline.rs:1637`) also omitted (bits `0..=14` only). `flags_key` now packs bit 15 (`keep_dbg_slots`) and `fn_inputs` hashes `flags_key(p.flags)`.
- **BUG #5 (fixed unconditionally):** `step_state_hash` (`stepcache.rs:1525`, `PLIRON_STEPENTRIES=1`) omitted `nonnull`, `frozen`, `noalias`, `scoped_na`, `deref`, `operand_frozen`, and `vfacts.{range, nw, gep_nuw}`, even though `pipeline.rs:3384-3392` and `carry_one` mutate them in place. Factored out `hash_mutable_facts` shared by both `fn_inputs` and `step_state_hash`.
- **Other `stepcache` fields verified complete:** `PLIRON_BUILD_ID`, `config().pipeline`, `stencil_hash` (postcard full derive), `base_srcloc`, `uen_key` (canonical symbol for ns0, content bytes for ns!=0 with `const_tables`, namespace for opaque ns!=0 whose remap is strictly positional), `derived`, `scoped`, `invariant`, `nowrite`, `call_frozen`, `block_region`, reachable `region_parent` (canonical `region_reps`), `lifetimes`, `nocap`, `nounwind`, `wclean`, `region_nn`, `edge_kills`, `prof`, canonical `fname`, `tcfg`, `target`, `(simd, cmp64, has_eh, dump, verify_full, unopt)`, `dbg_slots`, `isa` flags and endianness.
- Regression: `pliron_clif_opt::stepcache::tests::r10_stepcache_keys_cover_vfacts_flags_and_mutable_tables`.

### 5. IPO summaries (`pliron-ir-opt/src/`)

- **`nowrite.rs` — BUG #6 (fixed unconditionally):** `can_ret` (`nowrite.rs:262`) treats a `tail` call as returning normally, but `unr` (`nowrite.rs:288`) did not guard with `!tail` (unlike `willreturn.rs:124`). A `tail` call to a writer/unknown callee followed by `unreachable` was misclassified as `nowrite=false`. `WriteFxFast` otherwise matches `WriteFx` rule-for-rule.
- **`callgvn.rs` — BUG #7 (fixed unconditionally):** `writes_impl` (`callgvn.rs:100`) returned `!st.nowrite.contains_key(c)` for all `CallOp`s, including `invoke`s. A relaxed `nowrite=false` callee may write before unwinding into the caller's own landing pad (`nowrite.rs:112` already requires `strict` for invokes). Fixed to require `st.nowrite.get(c) != Some(&true)` when `st.invokes.contains(op)`. Regression: `callgvn::tests::r10_invoke_of_relaxed_nowrite_writes`.
- **`nocapture.rs` — BUG #8 (hardening, fixed unconditionally):** `solve_mask_fixpoint` (`nocapture.rs:124`) silently skipped `arg` with `k >= MAX_PARAMS` when `k < n`, and `Capture::keeps` (`nocapture.rs:226`) lacked the matching rule (production scanner caps `nparams` at `MAX_PARAMS`, so unreachable today, now matches the documented contract unconditionally). Regression: `nocapture::tests::r10_solve_mask_fixpoint_captures_arg_past_max_params`.
- **`nounwind.rs`:** Covers plain calls, indirect calls, `THROWS` (`llvm.wasm.*`, `_CxxThrowException`, `_Unwind_*`), and `pliron.eh.rethrow`. Complete.
- **`willreturn.rs`:** Covers CFG cycles, call-graph back edges, volatile, atomics, fences, inline asm, `trap` intrinsics, indirect/unknown calls (with `!tail` guard on `unr`), and transitive `diverge`. Complete.
- **`nnret.rs`:** Tracks `MayNull` as least fixpoint; covers `const_nonnull`, `AllocaOp`, `BitcastOp`, `FreezeOp`, `INBOUNDS` `GetElementPtrOp`, `SelectOp`, direct calls, block params (landing pads forced nullable), and module-level constants. Preemptible/foreign excluded by `bodied`. Complete.
- **`retarg.rs`:** Monotone least fixpoint over `param`/`select`/`call`/`nrets`/`upto`; valueless `ret` breaks `upto` via hole in index; consumer checks type match and keeps call side effects. Complete.
- **Pass ordering & invalidation (`src/cgupool.rs:2093-2335`):** `nocap2` and `nowrite2` re-run whenever `grew || !st.escape_copies.is_empty()`; `nounwind2` re-runs on `grew || PLIRON_NOUNWIND2=1`; `nnret`/`retarg`/`willreturn` run after `devirt-inline`; `nocap3` re-runs after `xfacts-adopt` when adopted nocap sets are non-empty. Complete.

### 6. Default-on knob silent interaction (`pliron-cfg/src/lib.rs` / `pliron-ir-opt/src/sroa.rs`)

- **BUG #10 (fixed in `5a7cb6e7`):** A new form of R10 — knob asymmetry / silent cross-knob cancellation between two `DEFAULT_ON` entries. `b3ac68b1` enabled `PLIRON_SROA_NO_PINCOPY_GAP`, which broke `test.sh --only=sretnosync` because `Flow` has a pinned copy gap covered by an `sret` pin. `7ac19ecb` suppressed `NO_PINCOPY_GAP` with `&& !crate::env_is("PLIRON_SROA_SRETNOSYNC", "1")`, assuming `SRETNOSYNC` was opt-in, when it is actually in `DEFAULT_ON` (`pliron-cfg/src/lib.rs:1661`). Because `pliron-cfg` resolves `DEFAULT_ON` into `"1"` for `env_is`, `NO_PINCOPY_GAP` became dead code in every default build, and no existing check noticed: `sretnosync` passed, `gate.py` passed, and `offswitch.py` only tests `=0` for crashes/verify errors, not whether a `DEFAULT_ON` knob has any observable effect.
- **Proposed cheap detection mechanism (not built yet):**
  1. **Liveness / observable-effect check (best fit for `DEFAULT_ON`):** for each knob `K` in `DEFAULT_ON` (and `DEFAULT_VALUES`), run a tiny differential compile (e.g., `target/corpus/smoke` or a small fixed crate set like `num-bigint`/`kernels`) with `K=0` against default and assert either output bytes or a `PLIRON_STATS` / counter / recorded `config()` decision changes — or at minimum, flag any `DEFAULT_ON` knob whose `K=0` toggle produces **identical bytes across the whole smoke+std probe**. A dead knob like `NO_PINCOPY_GAP` under `7ac19ecb` would immediately show zero diff everywhere.
  2. **Static guard lint (nearly free, CI-friendly):** scan for `!env_is("PLIRON_X", "1")` / `env_is("PLIRON_X", "0")` gating *another* `DEFAULT_ON` knob `PLIRON_Y` (where `PLIRON_X` is also in `DEFAULT_ON`), forcing an explicit comment or per-site semantic predicate instead of a global knob negation.
  3. **Targeted regression test:** pair every `DEFAULT_ON` knob with a minimal unit test running with default config (not just `PLIRON_K=1`), so a sibling `DEFAULT_ON` knob disabling it fails `cargo test` immediately.
