# Zero-`RefCell` `Operation::dispatch`, `dst_reader_scan`, and `callee_tags` Cuts (2026-12-21)

Task: `task_0cf548b4a78e` (`haydenflinner/cold-pass-cpu`, base `7406d2eb`).

## 1. Post-`7406d2eb` `samply` Profiles (`syn`, `regex-automata`, `serde-derive`)

Fresh `samply` profiles at `7406d2eb` (`1077ab48...`, `PLIRON_STEPCACHE=0`):

| Function | `syn` (11,458) | `regex-automata` (11,842) | `serde-derive` (11,820) |
|---|---:|---:|---:|
| **`<Operation>::dispatch` (self)** | **311 (2.7%)** — #1 CPU | **287 (2.4%)** — #1 CPU | **270 (2.3%)** — #1 CPU |
| `ColMap::get` (self) | 87 (0.8%) | 61 (0.5%) | 84 (0.7%) |
| `inline::callee_tags` (self) | 69 (0.6%) | 53 (0.4%) | 70 (0.6%) |
| `inline::run` (incl.) | 1,565 (13.7%) | 995 (8.4%) | 1,341 (11.3%) |
| `memcpyopt::run` (incl.) | 316 (2.8%) | 317 (2.7%) | 250 (2.1%) |
| `nocapture::run_with` (incl.) | 248 (2.2%) | 297 (2.5%) | 359 (3.0%) |
| `nowrite::run` (incl.) | 76 (0.7%) | 78 (0.7%) | 130 (1.1%) |

- Root cause of `Operation::dispatch`: three separate `RefCell::borrow()` calls (`op_kind_tags`, `op_kind_ids`, `op_kind_table`) with borrow-counter writes and drop guards on every `is_op` / `get_op` / `op_type_id` / `get_op_dyn` call. Yet every mutator (`reserve_ir`, `alloc_with_kind`, `dealloc`) already takes `&mut Context`.
- Root cause of `memcpyopt::dst_reader_scan` (`126` samples = `1.1%` of `syn`): allocated fresh `ops` and `bytes` `Vec`s per block visit and cloned `access.ranges` on every reader hit.
- Root cause of `inline::callee_tags`: called `Operation::is_op::<CallOp>` and `Operation::is_op::<ReturnOp>` separately per op instead of hoisting both `TypeId`s and reading `Operation::op_type_id` once.

*(Also checked `ascent!` / `get_opid_static` across the workspace: `nocapture` and `nowrite` already have `PLIRON_NOCAP_FAST` and `PLIRON_NOWRITE_FAST` in `DEFAULT_ON`; `pliron-clif-lower/src/{lower,scalarize}.rs` compare `OpId` directly with no `to_string()` allocation; `src/lto_ir.rs::op_info_by_name` was the only string-keyed op-table loop and was fixed in `7406d2eb`.)*

## 2. Byte-Identical Waste Cuts Implemented

1. **`vendor/pliron/src/{context.rs, operation.rs}`** (logged in `vendor/pliron/PLIRON_PATCH.md`):
   - Remove `RefCell` from `op_kind_tags`, `op_kind_ids`, `op_kind_table`, and `op_kind_map`; change `intern_op_kind(&mut self, ...)`.
   - Zero `unsafe`, zero extra memory (still 10 B/slot parallel `Vec<u64>` + `Vec<u16>`). The Rust borrow checker proves zero `&self` mutation paths exist.
   - `Operation::dispatch` is now three plain slice loads with no borrow counters or drop guards.
2. **`pliron-ir-opt/src/memcpyopt.rs` (`dst_reader_scan`):**
   - Reuse `ops` and `bytes` buffers across loop iterations; pass `&access.ranges` directly without cloning.
3. **`pliron-ir-opt/src/inline.rs` (`callee_tags`):**
   - Hoist `call_tid` and `ret_tid` out of the loop and call `Operation::op_type_id(op, ctx)` once per op.

## 3. Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `7406d2eb`):
- `HEAD` (`7406d2eb`): `sha256 1077ab482f01c7b60b7db271a2f89ff69380033422add581198612dd9558c0ca`
- `NEW` (`7406d2eb` + cuts): `sha256 f21fd63aebafb2366785a82a75d60f1bc89588b98703aae1e8364c5b28a0740d`

### Post-Change `samply` Profiles

- `<Operation>::dispatch` disappeared from the top 20 self-time frames on **all three crates** (`syn`: 311 → outside top 20; `regex-automata`: 287 → outside top 20; `serde-derive`: 270 → outside top 20).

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

### 5-Pair Interleaved Wall-Time A/B (`PLIRON_STEPCACHE=0`, `loadavg 17.80 → 19.11`)

| crate | `min` H → N (Δ%) | `med` H → N (Δ%) |
|---|---:|---:|
| `kernels` | `348.6 → 345.0 ms` (**-1.04%**) | `360.1 → 348.1 ms` (**-3.31%**) |
| `serde-json` | `484.6 → 452.9 ms` (**-6.54%**) | `491.9 → 463.2 ms` (**-5.84%**) |
| `num-bigint` | `806.8 → 776.1 ms` (**-3.81%**) | `839.4 → 817.5 ms` (**-2.61%**) |
| `syn` | `2254.6 → 2216.9 ms` (**-1.67%**) | `2313.0 → 2310.9 ms` (**-0.09%**) |
| `regex-automata` | `2749.0 → 2501.7 ms` (**-8.99%**) | `2918.0 → 2628.4 ms` (**-9.92%**) |
| `serde-derive` | `2136.2 → 2208.5 ms` (+3.38%) | `2504.6 → 2373.7 ms` (**-5.22%**) |

**6/6 crates improved on median wall time (`-0.09%` to `-9.92%`), and 5/6 improved on min wall time (`-1.04%` to `-8.99%`).**

### Gate

- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 304.9s**.
- x64 (`big-vps`): deferred to coordinator (host saturated).

### Top Remaining Targets for Next Round

1. **`pliron::linked_list::NodeLinks` (`op_links` / `block_links`)** — `extend_desugared::<Iter<Operation>>` is `0.7%–0.8%` self across all 3 crates (`86 / 86 / 70` samples); check if iteration/borrow overhead can be trimmed cleanly.
2. **`regalloc2` on `serde-derive` and `regex-automata`** — `BTreeMap<LiveRangeKey, LiveRangeIndex>::range` (`1.4%`) + `ion::postopt::run_inner` (`2.0%`) on `serde-derive`; `regionsplit::Flow::{bfs, max_flow}` (`1.2%`) on `regex-automata`.
3. **`pliron_ir_opt::inline::{inline_call_impl, callee_info}`** (`4.7% + 1.9%` `syn`, `3.8% + 1.5%` `serde-derive`) and **`nocapture::run_with`** (`sroa::slot_loads_at` `0.6%–0.7%` across all 3 crates).
4. **`pliron_clif_opt::{uses::Uses::new, ranges::Ranges::{at_d, fact}}`** (`0.7%` + `0.9%` self on `regex-automata`).
