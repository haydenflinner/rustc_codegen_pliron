# `jumpthread` Follow-ups & `loadfwd` / `scopedfwd` Compile-Cost Audit (2026-12-21)

Task: `task_bb6f32d84b02` (`haydenflinner/cold-pass-cpu`, base `767cef43`).

## Summary

Continuing in report order from `docs/history/2026-12-21-jumpthread-compile-cost-audit.md` under strict byte-identical output discipline:

1. **`reads_param_cone` (`jumpthread.rs:5224`) — two non-byte-identical bugs documented (not changed):**
   - **DAG-revisit bailout (`jumpthread.rs:5246`):** `if wi >= sc.marks.len() || sc.marks[wi] == e` returns `Cone::Overflow` on *any* revisit, including benign DAG diamonds (e.g. `add(a, a)`), not just cycles.
   - **Missing param-index filter (`jumpthread.rs:5255-5270`):** on `ValueDef::Param(b, _)`, `reads_param_cone` ignores the param index `pidx` and pushes *every* edge arg of every incoming edge to `b` (`bc.args(...)`), rather than just `bc.args().nth(pidx)`. On wide merge blocks this multiplies cone walks by `num_params(b)` and falsely marks unrelated sibling params as read. Both fixes shrink cones and change codegen, so neither belongs in a byte-identical compile-cost round; both are strong candidates for a separate default-off opt-in commit with corpus/runtime evaluation.
2. **Remaining `PLIRON_TIMING=1` pass leaderboard across the 6 `ctime-v3` crates at `767cef43`:**
   - `jumpthread`: `7.9%–13.8%` (#1)
   - `loadfwd` (+ `loadfwd2`): `3.5%–6.0%` (`syn` `431ms = 6.0%` + `loadfwd2` `176ms = 2.5%` = `8.5%`!)
   - `ifconv2`: `2.9%–5.7%` (`num-bigint` `119ms = 5.7%`)
   - `scopedfwd`: `3.5%–4.6%` (`kernels` `4.6%`, `serde-json` `4.2%`, `serde-derive` `3.9%`, `regex-automata` `3.5%`) — calls `loadfwd::run_deref` (twice when `scoped_probe` returns `> 0`)
   - `mergechain`: `2.8%–4.0%`
3. **`samply` profile of `syn` (`10,652` samples, `PLIRON_STEPCACHE=0`) pinpointed concrete, 100% byte-identical waste across `loadfwd`, `scopedfwd`, `clifpeep`, `uses`, and `jumpthread`:**
   - `loadfwd::run_deref` -> `pre` (75), `transfer` (53, of which `kill_inner` = **22** = 42%), `isolated_escapes_x` (30, of which `root_min` = 14, `inst_values` = 6), `proots::bounds` (19), `clifpeep::canon_nonneg_iv_compares` (11).
   - `jumpthread::round_reuse` (63) -> `NonNull::new_ext` (31, `edge_aux_deps` = 33 -> `is_deps_at` = 16) + `Users::build` (15).
   - `jumpthread::fnn_keep` (42) -> `NonNull::new_ext` (18) + `fold_null_tests_cd` (12).
   - `uses::worklist_dce` (6 in `run_rnn_cd`, called from ~10 passes).
   - Global leaf #7: `<DataFlowGraph>::inst_values` (`109` samples = `1.0%` of entire `syn` compile).

## Byte-Identical Waste Cuts Implemented

1. **`loadfwd::kill_inner` (`pliron-clif-opt/src/loadfwd.rs`):** early-return on `av.is_empty()`; hoist `r_is_shel = iso.contains(&r) || ncc.contains(&r)` and `hi = o.saturating_add(n)`; fast-path `r_is_shel` (only same-root overlapping entries can die, zero `own_roots`/`sp.apart`/`invs`/`invreg` lookups); in the general path check `r == r2` and `(Root::S(_), Root::S(_))` before `own_roots`, `sp.apart`, `invs`, `invreg`, or `iso`/`ncc`.
2. **`loadfwd::isolated_escapes_x` (`pliron-clif-opt/src/loadfwd.rs`):** skip `Opcode::Icmp` before iterating operands / calling `norm_root` (`Icmp` is unconditionally benign); iterate `func.dfg.inst_args(i)` directly for `Load`/`Store` instead of `inst_values`.
3. **`loadfwd::run_deref` + `pre` (`pliron-clif-opt/src/loadfwd.rs`):** replace `FxHashSet<Block>` with `SecondaryMap<Block, bool>` for `rpo_of`, `reach`, and worklist `inq`; keep `pre`'s `out` map as `Avail` (resetting values to `Value::reserved_value()` once before insert, comparing by keys only) instead of converting `FxHashSet<Loc> -> Avail -> FxHashSet<Loc>` per block transfer; short-circuit empty `m` in `pre`'s `input`.
4. **`clifpeep::canon_nonneg_iv_compares` (`pliron-clif-opt/src/clifpeep.rs`):** remove `.collect::<Vec<_>>()` over all blocks and per-block insts (collect rare `(Inst, IntCC)` edits instead), called 3× per function via `loadfwd`/`loadfwd2`/`scopedfwd`.
5. **`uses::worklist_dce` (`pliron-clif-opt/src/uses.rs`):** reuse one `vals: Vec<Value>` across killed instructions instead of `.collect::<Vec<_>>()` per kill.
6. **`NonNull::is_deps_at` & `round_reuse` (`pliron-clif-opt/src/jumpthread.rs`):** allocate `work`/`seen` lazily on the first `Select` split so leaf/chain queries stay heap-free; skip `Users::build` when `b` has no block params and no instruction results.

## Verification

Dylibs (release profile, macOS arm64):
- `HEAD` (`767cef43`): `sha256 91ef386fb7775d4e49975da22da732d37ae3d3cec7a2f3dbb194dce947f5b8ff`
- `NEW` (`767cef43` + cuts): `sha256 6926a372b3f824c2e45fbc77f9fd00e943b542b79690caec98c89cc652f5309e`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 94 / 94 | 0 |
| `serde-json` | 227 / 227 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

### 5-Pair Interleaved Timing (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`, load avg 13.26)

| crate | `loadfwd+2` H→N (`med%`) | `scopedfwd` H→N (`med%`) | `jumpthread` H→N (`med%`) | `*pipeline*` `med%` |
|---|---:|---:|---:|---:|
| `kernels` | 23.3 → 22.4 ms (-3.7%) | 11.7 → 11.3 ms (-3.7%) | 43.6 → 43.7 ms (+0.2%) | +0.39% |
| `serde-json` | 48.0 → 45.4 ms (-5.4%) | 21.5 → 20.5 ms (-4.4%) | 64.4 → 62.1 ms (-3.6%) | -0.87% |
| `num-bigint` | 125.7 → 116.9 ms (-7.0%) | 45.6 → 46.8 ms (+2.8%) | 195.7 → 194.9 ms (-0.4%) | -1.29% |
| `syn` | 539.2 → 490.8 ms (-9.0%) | 111.7 → 103.7 ms (-7.2%) | 544.7 → 545.9 ms (+0.2%) | -1.11% |
| `regex-automata` | 495.9 → 464.7 ms (-6.3%) | 251.4 → 234.8 ms (-6.6%) | 579.5 → 557.1 ms (-3.9%) | -1.47% |
| `serde-derive` | 489.3 → 475.2 ms (-2.9%) | 215.4 → 194.6 ms (-9.7%) | 477.7 → 454.1 ms (-4.9%) | -0.98% |

**6/6 crates improved on `loadfwd+2` (`-2.9%` to `-9.0%`), 5/6 on `scopedfwd` (`-3.7%` to `-9.7%`), and 5/6 on total `*pipeline*` (`-0.87%` to `-1.47%`).**

### `PLIRON_TRACE=pliron::loadfwd=info` Sub-phase Check (single run)

- `lf-apply`: `syn` `73.9 → 72.4ms` (-1.9%), `regex-automata` `116.1 → 69.2ms` (-40.4%), `serde-derive` `76.9 → 65.6ms` (-14.7%).
- `lf-fxpt`: `syn` `140.9 → 138.8ms` (-1.5%), `serde-derive` `244.8 → 166.0ms` (-32.2%), `regex-automata` `230.5 → 240.4ms` (+4.3%).
- `lf-pre`: flat (`+0.4%` / `+7.8%` / `+3.1%`), showing `loadfwd::pre` is dominated by `edge_pre`/`carry`/`preserves` rather than worklist map conversions.

### Unit Tests & Gate

- `cargo test -p pliron-clif-opt --lib -- loadfwd jumpthread ifconv uses`: 28/28 passed.
- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 325.7s** (incl. `unit`, `unit:waffle`, `wasm_smoke`, `fuzzreg`, `rafuzz`).
- x64 (`big-vps`): deferred to coordinator.

## Next Opportunities

1. **`reads_param_cone` opt-in fix (codegen-changing, needs default-off knob + corpus/runtime evaluation):** filter `bc.args()` to `.nth(pidx)` (`jumpthread.rs:5264`) and distinguish DAG revisits from cycles (`jumpthread.rs:5246`).
2. **`loadfwd::pre` `carry`/`preserves`:** single-element `Avail` creation per block check; reusable scratch `Avail` or lightweight predicate check could cut the remaining `lf-pre` share (`197–303ms` traced on big crates).
3. **`DataFlowGraph::inst_values` (`vendor/cranelift-codegen/src/ir/dfg.rs:1133`):** `1.0%` of total `syn` compile (#7 global leaf); hot callers can avoid calling `branch_destination`/`exception_table` on non-branching instructions.
4. **`ifconv2` (`2.9%–5.7%` of pipeline):** `cparm` + `ifconv::run` — next pass above ~5% not yet individually profiled.
