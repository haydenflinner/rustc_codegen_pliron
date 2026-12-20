# 2026-12-20: Structural Pass-CPU Decomposition & `licm` ×3 Audit (`a591bc62`)

Follow-up to [`2026-12-20-cold-pass-cpu-and-lpt.md`](2026-12-20-cold-pass-cpu-and-lpt.md) (pushed to `origin/main` at `a591bc62`).

## 1. `samply` Structural Self-Time Decomposition (`regex-automata` cold serial, `fast` dylib)

`PLIRON_CGUPAR=0 PLIRON_PAR=0 PLIRON_STEPCACHE=0`; `run_steps` = `8,591` samples (`47.5%` of compile).

| Bucket | `run_steps` | `jumpthread` (`1,370`) | `licm` (`725`) | `egraph` (`598`) | `loadfwd` (`1,549`) | `ifconv` (`417`) | `mergechain` (`279`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `pass logic/other` | `33.7%` | `34.5%` | `36.1%` | `45.8%` | `28.4%` | `28.8%` | `28.0%` |
| **`hashmap/hashset`** | **`19.1%`** | `14.2%` | **`19.6%`** | `9.0%` | **`35.0%`** | `19.2%` | `14.7%` |
| `CFG/domtree/loops` * | `16.8%` | `20.7%` | `16.4%` | `15.9%` | `12.6%` | `16.1%` | `29.4%` |
| `cranelift DFG/IR access` | `14.4%` | `17.3%` | `17.4%` | `12.7%` | `9.3%` | `10.6%` | `15.4%` |
| `alloc/memmove/drop` | `13.9%` | `13.4%` | `7.9%` | `12.5%` | `11.6%` | `16.1%` | `12.5%` |
| `proots/alias/facts` | `1.8%` | — | `2.6%` | — | `3.1%` | `9.4%` | — |
| `verifier (fast only)` | `0.2%` | — | — | `4.0%` | — | — | — |

\* *Classifier note:* substring `"flowgraph"` also matched `DataFlowGraph::resolve_aliases`, which is **`5.3%` of `jumpthread`** (`73` samples) and **`5.7%` of `licm`** (`41` samples). Subtracting `resolve_aliases`, genuine `CFG/domtree/loops` is still **`~11–15%` of `run_steps`** (and `~20%+` of `mergechain`).

Top leaf symbols:
- **`jumpthread`**: `DataFlowGraph::resolve_aliases` (`5.3%`), `PrimaryMap<Value>::index` (`4.2%`), `PrimaryMap<Inst>::index` (`3.4%`), `dfg.inst_values` (`2.8%`), `branch_destination` (`2.7%`), `EntityList::as_slice` (`2.6%`), `run_rnn` (`2.6%`).
- **`licm`**: `DataFlowGraph::resolve_aliases` (`5.7%`), `PrimaryMap<Value>::index` (`5.0%`), `branch_destination` (`4.0%`), `HashMap<Value, ()>::contains_key` (`3.6%`), `loadfwd::root_min` (`3.4%`), `PrimaryMap<Inst>::index` (`2.8%`), `value_def` (`2.8%`), `proots::facts_cfg` (`2.5%`).
- **`egraph`**: `PrimaryMap<StackSlot>::index` (`4.8%`), `inst_values` chain iter (`3.2%`), `dfg.inst_values` (`3.0%`), `Verifier::run` (`2.8%`, `fast` only), `EntityList::as_slice` (`2.3%`), `alias_analysis::classify` (`2.2%`), `ControlFlowGraph::build` (`1.8%`).

## 2. `licm` ×3 Audit (`licm`, `licm2`, `licm3`)

Default pipeline has 3 `s_licm` runs (`pipeline.rs:6091, 6162, 6231`): indices `26`, `38`, `47`. Toggling each off individually via `PLIRON_PIPELINE` (serial, `fast` dylib, comparing extracted `.rcgu.o` members against the full explicit control list):

| Dropped | `regex-automata` default CPU | CGUs changed | `.text` delta | `syn` default CPU | CGUs changed | `.text` delta |
|---|---:|---:|---:|---:|---:|---:|
| `licm` | `270.7 ms` | `10 / 16` | `-1,308 B` | `260.2 ms` | `6 / 16` | `-96 B` |
| `licm2` | `193.9 ms` | `13 / 16` | `-160 B` | `153.5 ms` | `5 / 16` | `+176 B` |
| **`licm3`** | **`210.4 ms`** | `8 / 16` | `-384 B` | **`200.7 ms`** | **`2 / 16`** | **`+16 B`** |

*(Caveat: `PLIRON_PIPELINE` with the naive parsed `DEFAULT` list also enabled `Gate::OptIn` steps, so `ctrl != default` — the diff counts and `.text` deltas above are measured against `ctrl`, while the per-step ms columns are from the clean default run.)*

Takeaway:
- `licm` and `licm2` clearly earn their keep (`10–13/16` CGUs on `regex-automata`, `5–6/16` on `syn`).
- **`licm3`** (`30%` of total `licm`×3 cost: `210 ms` / `201 ms`) only exists to hoist clones created by `punroll` (`pipeline.rs:6227`), yet runs on *every* function with `shape::LOOPS` — touching only **`2/16` CGUs (`+16 B`)** on `syn`. Gating `licm3` to functions `punroll` actually modified (or `PLIRON_LICM3=0` eval) is an immediate ~`200 ms` (`~2.5%` of `*pipeline*`) target with virtually zero codegen loss.

## 3. Highest-Leverage Structural Targets (Next Round)

1. **`loadfwd` `hashmap/hashset` (`35.0%` = `542` samples; `19.1%` of `run_steps`)**:
   - `na: &FxHashSet<Value>` is probed across every recursive helper (`keval`, `psrc`, `root_min`, `norm_root`, `root_pair`, `concrete`, `addr_arms`) and accounts for `3.6%` of `licm` alone (`HashMap<Value, ()>::contains_key`). Most functions have 0–4 `noalias` params — replacing `&FxHashSet<Value>` with a small linear slice/tiny-set (with `!is_empty()` guard) eliminates hashing completely.
2. **Gate `licm3` on `punroll` firing** (tracks a single `bool` on `Analysis`/`Pipe`, zero false skips, saves ~`200 ms` CPU on crates where `punroll` barely fires like `syn`).
3. **Eliminate redundant `ControlFlowGraph::with_function` / `DominatorTree::with_function` builds** in `jumpthread.rs` (`1767, 1800, 1855, 1946, 2066, 3797, 4023, 4642, 4662, 5767`), `loadfwd.rs` (`3124, 3835, 3920, 4039`), and `ifconv.rs:855` by threading `an.cfg_dt(func)` through.
4. **Alias compaction / `resolve_aliases` (`5.3%` of `jumpthread`, `5.7%` of `licm`)**: check whether passes are calling `resolve_aliases` redundantly immediately after `pipeline.rs:2285` already compacts aliases.

## 4. Implementation & Measurement Results (Cuts 1–3, `haydenflinner/cold-pass-cpu`)

Baseline: `a591bc62`, cold serial (`PLIRON_CGUPAR=0 PLIRON_PAR=0 PLIRON_STEPCACHE=0`), `fast` dylib, macOS M-series.

### Cut (1): `licm3` idle gate (`f9c9d930` + O(1) cleanup)
- **Invariant check:** Gating `licm3` solely on `punroll` firing is **NOT byte-identical** (`10/16` `regex-automata` CGUs and `2/16` `syn` CGUs differ because `looprot`/`brifsel`/`ivalign`/`constbr2`/`switchmap`/`bytescan` expose non-`punroll` hoists).
- **Shipped shape:** Skip `licm3` iff `licm2` returned `0` with no `(num_insts, num_values, num_blocks)` change and no intervening mutating step fired (`PLIRON_LICM3_GATE=0` disables). Clearing `an.licm2_idle` on the first intervening mutation and at `s_licm3`, and dropping the O(blocks) `layout.blocks().count()` walk, eliminated the initial `+0.23%`/`+0.30%` retired-instruction regression from `f9c9d930`.
- **Result:** `licm3` **`-24.5 ms` (`-11.6%`)** on `regex-automata` and **`-22.9 ms` (`-23.9%`)** on `syn`; **`0/16` byte diffs** on both.

### Cut (2): `loadfwd` `na: &FxHashSet<Value>` replacement — **REVERTED (not the culprit)**
- Deeper `samply` attribution inside `loadfwd::run_deref` (`719` total samples, `282` / `39.2%` hash leaf):
  - `HashMap<Value, (), FxBuildHasher>::contains_key` (`na`) is only **`19/719` (`2.6%`)** (plus part of `13/719` `hash_one::<&Value>`).
  - The actual majority of `loadfwd`'s hash cost is **`Avail = FxHashMap<Loc, Value>`** (`(Root, i64, Type) -> Value`: `transfer`, `kill`, `kill_stops`, `meet`, `RawIterRange`, ~`15%+` of `loadfwd::run_deref`), **`isolated_escapes_x::rmemo`** (`2.9%`), and **`NrMemo`**.
- An internal `NaBuf`/`NaRef` (`[Value; 8]` inline linear scan with `FxHashSet` fallback, `0/16` byte diffs) was flat/slightly worse on exact retired instructions (`252,278,901,613 -> 252,344,660,877`, `+0.03%`). Reverted cleanly.

### Cut (3): CFG/domtree caching across `jumpthread`/`mergechain`/`jtround`/`ifconv2`/`edgespec`/`niche`/`loadfwd`
- Threaded `Analysis::take_cd` / `restore_cd` (with `Cd::rebuilt` skipping redundant `edge_fp` scans when untouched, and `spare_cfg`/`spare_dt` reuse when stale) into `s_mergechain` (also dropping the redundant unconditional `cd.stale()` before `rebind_exports` and adding `thread_join_tests_cd`), `s_jtround` (`fold_nulls_late_cd` + `Cd` loop reuse), `s_jumpthread` (`run_rnn_cd` + `fold_null_tests_cd`), `s_ifconv2` (invalidating `an` when `cparm` fires), `s_edgespec`, `split_niche_tests` (`an.cfg` on iter 0 + `an.invalidate` on change), and `loadfwd::run_deref` (reusing `cfg2` storage after `pre`).
- **Pre-existing latent bug caught & fixed:** An edge-for-edge `restore_cd` assertion (gated to `cfg!(test) || PLIRON_VERIFY=full`) caught `edgespec::sweep_blocks` removing unreachable blocks *after* `cd.get(func)` without marking `cd.stale()`, leaving deleted predecessors in `cd` (`block77` in `block78`'s pred list in `regex-automata`). Fixed with `if !dead.is_empty() { ... cd.stale(); }`.
- **Adversarial tests added (`jumpthread::tests`):** `thread_join_tests_cd_invalidates_on_fold`, `fold_nulls_late_cd_invalidates_on_branch_fold`, `split_niche_tests_invalidates_analysis_on_split`, `analysis_restore_cd_parks_stale_and_clears_la`, and `edgespec_sweep_blocks_marks_cd_stale`.

### Combined Cold-Serial Headline (`a591bc62` → Cut 1+3, `PLIRON_TIMING=1`, `/usr/bin/time -l`)

| Metric | `regex-automata` | `syn` |
|---|---:|---:|
| `.rcgu.o` byte diffs | **`0 / 16`** | **`0 / 16`** |
| `*pipeline*` | `8,281.0 → 8,149.5 ms` (**`-131.5 ms`, `-1.6%`**) | `7,271.3 → 7,210.9 ms` (**`-60.3 ms`, `-0.8%`**) |
| `licm3` | `211.7 → 187.2 ms` (**`-24.5 ms`, `-11.6%`**) | `96.0 → 73.1 ms` (**`-22.9 ms`, `-23.9%`**) |
| `jumpthread` | `760.9 → 745.0 ms` (**`-15.9 ms`, `-2.1%`**) | `691.4 → 681.7 ms` (**`-9.7 ms`, `-1.4%`**) |
| `mergechain` | `269.7 → 258.6 ms` (**`-11.1 ms`, `-4.1%`**) | `256.5 → 245.9 ms` (**`-10.6 ms`, `-4.1%`**) |
| `jtround` | `77.0 → 71.2 ms` (**`-5.7 ms`, `-7.5%`**) | `80.3 → 74.0 ms` (**`-6.2 ms`, `-7.8%`**) |
| `ifconv2` | `339.7 → 334.8 ms` (**`-4.9 ms`, `-1.4%`**) | `304.9 → 302.1 ms` (**`-2.8 ms`, `-0.9%`**) |
| `edgespec` | `216.3 → 214.5 ms` (`-1.8 ms`, `-0.8%`) | `222.0 → 221.8 ms` (`-0.3 ms`, `-0.1%`) |
| `loadfwd` | `378.7 → 375.5 ms` (`-3.2 ms`, `-0.8%`) | `392.8 → 392.5 ms` (`-0.3 ms`, `-0.1%`) |
| Total `ins` (whole rustc) | `+0.01%` | `-0.05%` (`-126.4M`) |
| Total `cyc` (whole rustc) | `-0.18%` (`-114.3M`) | `+0.13%` |

*(Remaining CFG/DT rebuild sites outside this cut's scope — the bulk of the 588 `samply` CFG/DT/LA samples — are `proots::alias_map` via `loadfwd::param_src` (17 CFG), `clifpeep::WmCtx::new` (8 CFG + 18 DT), `taildup::run_opts` (15 CFG + 12 DT), `clifpeep::nonnegative_ivs` (12 CFG + 10 DT), `edgefwd::run` (12 DT), `stubhoist::run` (4 CFG + 11 DT), `slotmerge::entry_kills` (7 CFG + 7 DT), and `verify_if` / `egraph`.)*

> [!IMPORTANT]
> **Headline correctness catch (`edgespec::sweep_blocks`):** The edge-for-edge `restore_cd` check added in `f309cff7` caught a pre-existing stale-`Cd` bug in `pliron-clif-opt/src/edgespec.rs`: `sweep_blocks` called `cd.get(func)` (marking `cd` fresh) and then removed unreachable blocks without calling `cd.stale()`, leaving deleted predecessors (e.g. `block77` in `block78`'s pred list in `regex-automata`) inside `cd`. Fixing `if !dead.is_empty() { ... cd.stale(); }` eliminates that latent hazard across all `edgespec` callers.

## 5. Honest Reassessment & Pivot

Why did the initial `16.8%` `CFG/domtree/loops` bucket only yield **`-0.8%` to `-1.6%` of `*pipeline*`** (`-60 ms` / `-132 ms`)? First, the initial classifier substring `"flowgraph"` accidentally captured `DataFlowGraph::resolve_aliases` (`~5.3–5.7%` of `jumpthread`/`licm`). Second, of the `588` genuine `samply` CFG/DT/LA samples across all of compile, only `~130` lived in `jumpthread::Cd::get`, `fold_null_tests`, `ifconv`, and `split_niche_tests` — and `Cd` already reused backing CSR/domtree allocations via `compute()` in place, while many `Cd::get` rebuilds follow *genuine* edge mutations where recomputation is unavoidable. The remaining `~450` samples are fragmented across a dozen unrelated passes (`proots::alias_map`, `WmCtx::new`, `taildup`, `nonnegative_ivs`, `edgefwd`, `stubhoist`, `slotmerge::entry_kills`, `verify_if`, `egraph`). Cold-CMP constant-factor trimming is now at diminishing returns against a ~2× cold gap; pivoting to the PGO endgame (`pliron+PGO` vs `LLVM+PGO` on heldout).

Deferred cold-CMP follow-ups for a future round:
- Platform-dependent default CGU cap on x64 (where high caps had only `+7–47 MiB` RSS delta vs `+127–194 MB` on macOS).
- Cold stepcache write serialization cost (`~+1.5 s` CPU on cold compiles).
- The `licm3` `+16 B` / `+176 B` code-size regressions noted when `licm3` does fire.

