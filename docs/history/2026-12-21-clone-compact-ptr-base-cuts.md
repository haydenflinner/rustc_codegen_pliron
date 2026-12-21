# `clone_blocks_into`, `compact_ir_pools`, and `ptr_base` Byte-Identical Cuts (2026-12-21)

Task: `task_864888793d7b` (`haydenflinner/cold-pass-cpu`, base `a101c377`).

## 1. Classification & Cuts Implemented

**All three cuts are strictly byte-identical with zero entity renumbering** (every block, block argument, op shell, op result, operand, and nested region is created and populated in the exact same order as before).

1. **`vendor/pliron/src/irbuild/cloning.rs` + `vendor/pliron/src/operation.rs` (`clone_blocks_into`, `3.6%` of `syn`)** — logged in `vendor/pliron/PLIRON_PATCH.md`:
   - `clone_region_into`: switch `.iter(ctx).collect()` to `.collect_vec(ctx)`.
   - `clone_blocks_into`:
     - Reuse `arg_types`, `result_types`, `successors`, `operands`, and `block_ops` (via `extend_vec`) across the entire clone call.
     - Store `(src_op, new_op)` flat in one `Vec` instead of `Vec<Vec<Ptr<Operation>>>`, skipping per-block `Vec` allocations and phase-3 `mapper.lookup_op(src_op)`.
     - Copy each op's raw `op_attr_pool` span directly via `pool.extend_from_within(src_attrs.range())` (skipping completely when `src_attrs.len == 0`) — same `Context`, so interned key ids and `AttrInstId` handles are identical; eliminates `AttributeDict` clone and `intern_attr_key` hash probes per cloned op.
     - Make `Operation::{set_operands, rewrite_operands}` accept `impl AsRef<[Value]>` (backwards-compatible with `Vec<Value>`) with an empty-to-empty no-op fast path, avoiding a per-op `Vec<Value>` allocation in `fill_operation_buf`.
     - Skip the `num_regions` loop when `num_regions == 0`.
2. **`vendor/pliron/src/context.rs` (`compact_ir_pools`, `0.8%` of `syn`, always-on post-inline since `fae889dc`)** — logged in `vendor/pliron/PLIRON_PATCH.md`:
   - Scan `self.operations` **once** instead of 5 times, pushing only non-empty spans (`len != 0`) and immediately resetting empty spans (`len == 0`) to `off = 0`. Same filter for `basic_blocks`.
   - Switch `sort_by_key` to `sort_unstable_by_key` (non-overlapping spans have unique `off` values, so order is identical).
   - Drop the separate `span_keys: Vec<(u32, u32)>` allocation — check overlap and already-packed order in one pass over `owners`.
   - Early-return `0` without rebuilding the pool when `in_order && end as usize == before`.
3. **`pliron-ir-opt/src/inline.rs` (`ptr_base`, `1.5%` of `syn`)**:
   - Hoist the 6 `TypeId`s (`GetElementPtrOp`, `BitcastOp`, `FreezeOp`, `AddrSpaceCastOp`, `ExtractValueOp`, `LoadOp`) for one `Operation::op_type_id(op, ctx)` call per hop, and use `ExtractValueOp::from_operation(op)` directly.
   - Replace the unconditional per-call `FxHashSet::default()` cycle tracker with an inline `SmallVec<[Value; 8]>` spilling to `FxHashSet` only past 8 hops.

## 2. Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `a101c377`):
- `HEAD` (`a101c377`): `sha256 1715afc310824a57ed0277e91746d3a100d04e92e0b29395b33c903858d4758f`
- `NEW` (`a101c377` + cuts): `sha256 d526a7c153aadf8608e26b412dde7a98294107d3fec8438c11229fe575568927`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 95 / 95 | 0 |
| `serde-json` | 228 / 228 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

**Total: 0 diffs across 6,668 symbols (zero entity renumbering).**

### 5-Pair Interleaved Wall + CPU A/B (`/usr/bin/time -p`, `PLIRON_STEPCACHE=0`, `loadavg 7.23 → 9.99`)

| crate | `wall min` H → N (Δ%) | `wall med` H → N (Δ%) | `cpu min` H → N (Δ%) | `cpu med` H → N (Δ%) |
|---|---:|---:|---:|---:|
| `kernels` | `330 → 310 ms` (**-6.06%**) | `330 → 320 ms` (**-3.03%**) | `810 → 770 ms` (**-4.94%**) | `810 → 780 ms` (**-3.70%**) |
| `serde-json` | `440 → 430 ms` (**-2.27%**) | `440 → 440 ms` (0.00%) | `1550 → 1530 ms` (**-1.29%**) | `1560 → 1540 ms` (**-1.28%**) |
| `num-bigint` | `790 → 760 ms` (**-3.80%**) | `850 → 850 ms` (0.00%) | `3680 → 3560 ms` (**-3.26%**) | `3780 → 3750 ms` (**-0.79%**) |
| `syn` | `2120 → 2050 ms` (**-3.30%**) | `2210 → 2160 ms` (**-2.26%**) | `12010 → 11770 ms` (**-2.00%**) | `12080 → 11840 ms` (**-1.99%**) |
| `regex-automata` | `2450 → 2360 ms` (**-3.67%**) | `2470 → 2410 ms` (**-2.43%**) | `12740 → 12490 ms` (**-1.96%**) | `12860 → 12600 ms` (**-2.02%**) |
| `serde-derive` | `1930 → 1890 ms` (**-2.07%**) | `2000 → 2000 ms` (0.00%) | `11810 → 11670 ms` (**-1.19%**) | `11830 → 11730 ms` (**-0.85%**) |

**Clean sweep: 6/6 wins on `wall min` (`-2.07%` to `-6.06%`), 6/6 wins on `cpu min` (`-1.19%` to `-4.94%`), 6/6 wins on `cpu med` (`-0.79%` to `-3.70%`).**

### Post-Cut `syn` `samply` Profile (8,843 samples)

- `clone_blocks_into`: **`292 (3.6%)` → `205 (2.3%)`** (**-30%** samples; `-1.3%` of all `syn` CPU).
- `compact_ir_pools`: **`66 (0.8%)` → `~39 (0.4%)`** (**-41%** samples; dropped out of top 18 self-time).
- `ptr_base`: `124 (1.5%)` → `112 (1.3%)` (still called repeatedly from `store_src_in` without a per-`store_src` memo — good follow-up target).

### Gate

- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 290.2s**.
