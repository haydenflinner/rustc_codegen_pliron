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
