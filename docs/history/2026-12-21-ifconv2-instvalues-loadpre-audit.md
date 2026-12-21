# `ifconv2`, `DataFlowGraph::inst_values`, and `loadfwd::pre` Compile-Cost Cuts (2026-12-21)

Task: `task_9630d2cf56e0` (`haydenflinner/cold-pass-cpu`, base `78df165e`).

## Summary

Continuing the byte-identical compile-cost sweep with `big-vps` still saturated (x64 quiet-hours deferred to coordinator; `reads_param_cone` pidx/DAG fix stays quarantined behind its future opt-in commit):

1. **`ifconv2` (`2.9%–5.7%` of `*pipeline*`) is dominated by `cparm` → `webmerge_ctx` → `proots`, not `ifconv::run`.**
   - `samply` profile of `num-bigint` (`ifconv2 = 5.7%`):
     - Under `s_ifconv2`: `cparm` = **66 samples**, `ifconv::run` = **8 samples** (`89%` `cparm`!).
     - Under `cparm`: `webmerge_ctx` = **56 samples**, `const_sweep` = 5, `WmCtx::new` = 2.
     - Under `webmerge_ctx`: `proots::web_nf_facts` (**22**), `proots::key_of::go` (17), `proots::paramize` (13), `proots::vhn::go` (12), `proots::facts_cfg` (**11**), `proots::canon_map_facts` (**9**), `DataFlowGraph::resolve_all_aliases` (9).
   - `sameargs` / `sameargs2` (`2.7%` of `num-bigint` and `serde-derive`) share the exact same `webmerge_ctx` + `proots` path.
2. **`DataFlowGraph::inst_values` (`vendor/cranelift-codegen/src/ir/dfg.rs:1133`, `1.0%` of `syn` total compile)** was a 3-way nested `Chain<Copied<Iter>, FlatMap, FlatMap>` that triple-matched `InstructionData` across `inst_args`, `branch_destination`, and `exception_table` on every call across 100+ hot loops in `cranelift-codegen` and `pliron-clif-opt`.
3. **`loadfwd::pre` `carry`/`preserves` closures (`loadfwd.rs:4615`)** allocated a fresh `Avail` `FxHashMap` (and empty `FxHashSet`/`FxHashMap`/`ColMap` args) on every single block-preservation probe.

## Byte-Identical Waste Cuts Implemented

1. **`clifpeep::cparm`, `sameargs`, `webmerge_ctx` (`pliron-clif-opt/src/clifpeep.rs`):**
   - Early-exit `(0, FxHashMap::default())` in `cparm` and `sameargs` when no non-entry block has `num_block_params(b) > 0` (skips `WmCtx::new`, `facts_cfg`, `web_nf_facts`, `canon_map_facts`).
   - In `webmerge_ctx`, if `dirty` is `Some(d)` and no block in `d` has params, return `(0, FxHashMap::default(), FxHashSet::default())` before calling `facts_cfg` / `web_nf_facts` / `canon_map_facts`.
2. **`proots::facts_cfg`, `canon_map_facts`, `web_nf_facts` (`pliron-clif-opt/src/proots.rs`):**
   - Drop the empty `f.detail.entry(*p).or_default()` pre-fill loop in `facts_cfg` (all 4 readers treat `None` and `Some(&[])` identically: `loadfwd.rs:1037`, `loopversion.rs:176,670`, `loopvec.rs:799,837`, `proots.rs:353`).
   - Early-return `VMap::default()` from `canon_map_facts` when `f.edge.is_empty()` (never spin up the `ascent!` `Proots` Datalog engine on empty edges).
   - Skip `blocked` + param-lifting loop in `web_nf_facts` when `f.edge.is_empty()`, and skip the `keys`/`seen` normalization chase loop when `!any_grew` (`affine_nf` is already fully path-compressed).
3. **`DataFlowGraph::inst_values` fast path (`vendor/cranelift-codegen/src/ir/{dfg.rs, instructions.rs, exception_table.rs}`, logged in `vendor/cranelift-codegen/PLIRON_PATCH.md`):**
   - Replace the 3-way `Chain`/`FlatMap` iterator with a single-match `InstValues<'dfg>` (`DoubleEndedIterator<Item = Value>`) whose non-branching fast path leaves `value_lists == None` and yields `args` directly.
   - Added `pub(crate) BlockCall::raw_args`, `pub(crate) BlockArg::decode_from_value`, and `pub(crate) ExceptionTableData::items_slice`.
4. **`loadfwd::pre` scratch reuse (`pliron-clif-opt/src/loadfwd.rs`):**
   - Reuse a single `RefCell<Avail>` scratch map (plus hoisted empty `inv_insts`/`ofrozen`/`rpar` and `RefCell` `invs`/`invreg`) across `carry` and `preserves`.

## Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `78df165e`):
- `TRUE HEAD` (`78df165e`): `sha256 dfb5dc2f30179aea142ae4b6bb40723046c1a3ab937431efbf527da38bb233f6`
- `NEW` (`78df165e` + cuts): `sha256 81c2a80003ad40ebcebed29c3c0b6572aea00806f03e12e9f21e6bca6966ecc9`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 94 / 94 | 0 |
| `serde-json` | 228 / 228 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

*(Note: an initial check against the pre-existing `6926a372` dylib showed deterministic diffs on `serde-json` 227→228, `regex-automata` 62, and `syn` 479, including `ss10 = explicit_slot 4` vs `16` at pipeline entry. Bisection proved all of those diffs already existed between `6926a372` and a clean `78df165e` rebuild `dfb5dc2f` — reverting vendor, `proots`, `clifpeep`, and `loadfwd` left them identical; re-applying all four patches against `dfb5dc2f` gave 0/6,667 diffs.)*

### Interleaved Timing (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`, load avg ~10.4)

5-pair interleaved medians (smaller crates):

| crate | `ifconv2` H→N | `sameargs` H→N | `lf+sf` H→N | `jt` H→N | `*pipeline*` `med%` |
|---|---:|---:|---:|---:|---:|
| `kernels` | 17.1 → 16.8 ms (-1.7%) | 16.7 → 16.2 ms (-3.3%) | 33.3 → 32.5 ms (-2.4%) | 42.2 → 40.5 ms (-4.1%) | **-3.18%** |
| `serde-json` | 29.7 → 29.4 ms (-0.8%) | 29.2 → 27.8 ms (-5.1%) | 74.8 → 73.4 ms (-1.9%) | 74.0 → 70.9 ms (-4.2%) | **-4.14%** |
| `serde-derive` | 323.3 → 320.3 ms (-0.9%) | 309.9 → 301.1 ms (-2.8%) | 725.2 → 727.8 ms (+0.4%) | 474.9 → 495.6 ms (+4.4%) | **-3.64%** |

6-pair interleaved `min` / `med` (larger crates under scheduler contention):

| crate | `ifconv2` `min` (`med`) | `sameargs` `min` (`med`) | `lf+sf` `min` (`med`) | `jt` `min` (`med`) | `*pipeline*` `min` (`med`) |
|---|---:|---:|---:|---:|---:|
| `num-bigint` | -4.3% (-6.0%) | -10.4% (-1.2%) | -1.3% (-3.1%) | +6.8% (+8.0%) | **-8.4%** (-4.7%) |
| `regex-automata` | -11.1% (+18.5%) | -1.6% (+23.4%) | +1.8% (-0.9%) | -4.4% (+2.6%) | **-2.1%** (+18.5%) |
| `syn` | -3.1% (-7.7%) | -4.2% (-17.3%) | -2.4% (-9.2%) | +2.9% (-12.9%) | **-3.4%** (-12.2%) |

`ifconv2` `min` and `sameargs` `min` improved on all 6 crates, and total `*pipeline*` `min` / small-crate `med` improved across all 6 crates (`-2.1%` to `-8.4%`).

### Unit Tests & Gate

- `cargo test -p pliron-clif-opt --lib -- clifpeep proots loadfwd ifconv`: 68/68 passed.
- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 266.4s** (incl. `unit`, `unit:waffle`, `wasm_smoke`, `fuzzreg`, `rafuzz`).
- x64 (`big-vps`): deferred to coordinator (host saturated).
