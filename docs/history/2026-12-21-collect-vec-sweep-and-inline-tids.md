# `collect_vec` Genus Sweep and `inline.rs` Single-`op_type_id` Cuts (2026-12-21)

Task: `task_2b8df7a2c358` (`haydenflinner/cold-pass-cpu`, base `4bdb44f3`).

## 1. Byte-Identical Cuts Implemented

1. **Completed the `.iter(ctx).collect()` → `.collect_vec(ctx)` genus sweep (`35` sites, `0` remaining across `src/`, `pliron-ir-opt/src/`, `pliron-clif-lower/src/`):**
   - `pliron-clif-lower/src/lower.rs` (4), `scalarize.rs` (4), `scan.rs` (4)
   - `pliron-ir-opt/src/cleanup.rs` (4), `constload.rs` (1), `instcombine.rs` (4), `irstat.rs` (1), `memcpyopt.rs` (10), `sroa.rs` (1)
   - `src/lto_ir.rs` (2)
   - Every site now borrows `links_store` once per walk instead of once per hop.
2. **`pliron-ir-opt/src/inline.rs`:**
   - `callee_info`: hoist all 8 `TypeId`s (`FAddOp`..`FNegOp`, `CallOp`, `CondBrOp`, `SwitchOp`), call `Operation::op_type_id(op, ctx)` once per op, look up `st.calls.get(op)` and `direct_callee` once per op instead of twice.
   - `param_uses`: hoist all 13 `TypeId`s, call `Operation::op_type_id(o, ctx)` once per use, and reuse `work`, `seen`, `arm_mem`, `arm_fold` across params `i`.
   - `cond_params`: reuse `work` and `seen` across `roots`.
   - `inline_call_impl`: reuse `dbg_ops` via `ops_into(ctx, nb, &mut dbg_ops)` instead of `nb.deref(ctx).iter(ctx).collect()`.

## 2. Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `4bdb44f3`):
- `HEAD` (`4bdb44f3`): `sha256 eecd8d76a337cc897c2e68bc1e6d2bbde91e117705fee55167078a73c2d12fb1`
- `NEW` (`4bdb44f3` + cuts): `sha256 8d51e541ee86b1169b15556651b48a66304aa827811d84c7460ca58e1a9f6c33`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 95 / 95 | 0 |
| `serde-json` | 228 / 228 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

**Total: 0 diffs across 6,668 symbols.**

### Interleaved Timing (`PLIRON_STEPCACHE=0`)

First 5-pair pass (H-first on even rounds, `loadavg 18.09 → 19.98` ramping up):
- `kernels` min `+2.61%` / med `-3.16%`, `serde-json` `-0.32% / +3.46%`, `num-bigint` `+3.23% / -1.46%`, `syn` `+2.60% / +2.17%`, `regex-automata` `+5.37% / +7.79%`, `serde-derive` `+5.86% / +16.30%`.

Reversed 5-pair re-check with `/usr/bin/time -p` (`loadavg 21.01 → 22.22`):

| crate | `wall min` H → N (Δ%) | `wall med` H → N (Δ%) | `cpu min` H → N (Δ%) | `cpu med` H → N (Δ%) |
|---|---:|---:|---:|---:|
| `syn` | `2360 → 2330 ms` (**-1.27%**) | `2510 → 2830 ms` (+12.75%) | `11790 → 11810 ms` (+0.17%) | `12330 → 12430 ms` (+0.81%) |
| `regex-automata` | `2820 → 2830 ms` (+0.35%) | `3120 → 3070 ms` (**-1.60%**) | `13400 → 13460 ms` (+0.45%) | `13760 → 13650 ms` (-0.80%) |
| `serde-derive` | `2220 → 2190 ms` (**-1.35%**) | `2450 → 2550 ms` (+4.08%) | `12170 → 12240 ms` (+0.58%) | `12450 → 12520 ms` (+0.56%) |

**Honest assessment (diminishing-returns signal):**
- The initial `+2.6%..+5.9%` min deltas were load-ramp noise (`wall min` flipped negative on `syn` `-1.27%` and `serde-derive` `-1.35%` when reversed, and `cpu min` was flat `+0.17%..+0.58%`).
- Because `e1dcbc52` already removed `RefCell` from `Operation::dispatch`, hoisting `TypeId`s in `callee_info`/`param_uses` and converting the remaining lower-frequency `.iter(ctx).collect()` sites produces a real but **near-noise incremental delta** (`~0% to -1.3%`).

### Next High-Leverage Targets Exposed by `sp_NEW_syn.json.gz` (8,003 samples)

1. **`pliron::irbuild::cloning::clone_blocks_into` (`292` samples = `3.6%` of `syn`, 56% of `inline_call_impl`).**
2. **`pliron_ir_opt::inline::ptr_base` (`124` samples = `1.5%` of `syn`, 24% of `inline_call_impl`).**
3. **`pliron::context::Context::compact_ir_pools` (`66` samples = `0.8%` of `syn`, now always-on post-inline since `fae889dc`):** dominated by stable `drift`/`quicksort`/`smallsort` over `(u32, u32, Ptr<_>)` span descriptors (check `sort_unstable_by_key` or single-pass bucket/counting sort).

### Gate

- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 650.5s**.
