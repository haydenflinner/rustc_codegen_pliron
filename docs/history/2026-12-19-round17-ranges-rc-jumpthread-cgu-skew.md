# 2026-12-19 (Round 17) — Byte-identical `ranges.rs` (`Rc` edge maps) + `jumpthread.rs` speedups, `regex-automata` `cgu.01` skew attribution

Zero changes to `vendor/regalloc2`, `vendor/cranelift-codegen`, or `pliron-clif-lower/`. Only `pliron-clif-opt/src/ranges.rs` and `pliron-clif-opt/src/jumpthread.rs` edited (`+51/-30` lines).

## 1. `vrp`/`vrp_late` (`ranges.rs`) — Eliminated per-hop `HashMap`/`Vec` deep clones

*Note on Round 16 baseline*: `gimli` `*pipeline*` was `421.1–461.6 ms` **total**, of which `vrp + vrp_late` was `125.6–132.7 ms` (`~30%` of `*pipeline*`, `48–51%` on `cgu.2/3`), not `421 + 125 = 546 ms`.

`samply` (`2 kHz`, symbolicated via `.syms.json`) on `gimli` under `vrp` (`220` samples) found `Ranges::at_d` (`18.2%` self / `80.9%` incl), `Ranges::fact` (`10.9%` self / `57.3%` incl), `Vec<(Value, bool, HashMap)>` (`5.5%` self), `RawTable<(u32, Value)>::clone` (`4.5%` self), and allocator overhead (`zone_free_definite_size` `5.0%`, `rtree_read_independent` `5.0%`, `_rjem_malloc` `2.7%`).

**Root cause**: `Ranges::edge_fact` and `Ranges::edge_facts_multi` are immutable after `Ranges::new()`, yet `at_d()`, `known_rel()`, and `diff_bounds()` deep-cloned the `FxHashMap<Value, Value>` (and `Vec<(Value, bool, FxHashMap<Value, Value>)>`) on **every idom hop** (up to `MAX_FACT_HOPS = 48` hops per query) just to release `&self` before calling `&mut self` helpers.

**Fix (`pliron-clif-opt/src/ranges.rs`)**: wrapped both `edge_fact` and `edge_facts_multi` in `std::rc::Rc<...>` (one `Rc` per `Ranges` struct — zero per-edge `Rc`s, zero deep clones).

## 2. `jumpthread.rs` — Byte-identical constant-factor speedups

`samply` on `regex-automata` under `jumpthread` (`1,161` samples, `6.3%` of compile; `s_jumpthread` `56.7%` incl, `round` `21.7%`, `NonNull::new_ext` `12.1%`, `dominated_conds` `7.9%`, `remove_dead_params_bl` `5.5%`) flagged `remove_dead_params_bl` (`4.0%` self), `known` (`3.6%` self), `dominated_conds` (`3.6%` self), `NonNull::new_ext` (`2.8%` self), and `HashMap<Block, ()>::insert` (`2.0%` self).

**Fixes (`pliron-clif-opt/src/jumpthread.rs`):**
1. `known()`: guard `env.get(&v)` with `if !env.is_empty()` to skip hashing on empty environments.
2. `dominated_conds()`: skip reversing `fs` into `fsv` and scanning `eqs` for blocks that contain no `Icmp` instructions (`norm_icmp` only matches `Opcode::Icmp`).
3. `remove_dead_params_bl()`: replace `protected: FxHashSet<Block>` with `SecondaryMap<Block, bool>`, plus early returns when `nparams == 0` or `live.iter().all(|&b| b)`.
4. `NonNull::new_ext()`: early return when `nn.params.is_empty()` and hoist/reuse `args: Vec<BlockArg>` outside the `(d, pred, bc)` loops.

## 3. Byte-identity + Steady-State Timing Results

**SHA256 byte-identity**: **8/8 `ctime-v2` outputs are `100%` byte-identical** vs pre-edit `566e39db` (`kernels 0ca0370cdd81b621`, `kernels-wasm 457140b5059861a3`, `regex-syntax a4a5e0248202b5a5`, `regex-wasm ab1903b4d373261a`, `syn 95f2c62a7be30de8`, `aho-corasick 71a229c3f840edf9`, `regex-automata 90e4b314b7e1646d`, `gimli a91fe99782e323ba`).

**Steady-state `PLIRON_TIMING=1` (median of 3 after vs Round 16/17 baseline):**

| crate | `*pipeline*` | `jumpthread` | `vrp` + `vrp_late` | `regalloc` share of `pipe+comp` |
|---|---:|---:|---:|---:|
| `regex-automata` | `8,671` → **`7,243 ms` (`-16.5%`)** | `741` → **`615 ms` (`-17.1%`)** | `472.7` → **`212.5 ms` (`-55.0%`)** | `847 / 8,549 ms` (`9.9%`) |
| `syn` | `8,607` → **`6,664 ms` (`-22.6%`)** | `884` → **`653 ms` (`-26.1%`)** | `269.6` → **`158.5 ms` (`-41.2%`)** | `809 / 8,005 ms` (`10.1%`) |
| `regex-syntax` | `3,095` → **`2,530 ms` (`-18.3%`)** | `308` → **`238 ms` (`-22.7%`)** | `88.7` → **`67.0 ms` (`-24.5%`)** | `276 / 2,954 ms` (`9.3%`) |
| `aho-corasick` | `1,878` → **`1,602 ms` (`-14.7%`)** | `182` → **`148 ms` (`-18.7%`)** | `99.6` → **`55.5 ms` (`-44.3%`)** | `165 / 1,871 ms` (`8.8%`) |
| `gimli` | `461.6` → **`335.2 ms` (`-27.4%`)** | `22.8` → **`15.9 ms` (`-30.3%`)** | `132.7` → **`56.6 ms` (`-57.3%`)** | `21 / 385 ms` (`5.5%`) |
| `kernels` | `400.1` → **`355.0 ms` (`-11.3%`)** | `41.5` → **`39.6 ms` (`-4.6%`)** | `18.9` → **`10.5 ms` (`-44.4%`)** | `17 / 400 ms` (`4.3%`) |

*(Baseline `*pipeline*`/`jumpthread` for the first 4 crates from R16 `PLIRON_TIMING=1`; `vrp`/`vrp_late` and `gimli`/`kernels` from the immediate pre-edit R17 run.)*

**`ctime-v2` (`--runs 3`, release dylib):**
- **`v2` geomean**: **`CMP 1.022` (was `1.039`, `97 → 98`)**, `MEM 1.194` (`syn 0.989x`), `SIZ 1.149`.
- **`v1` geomean**: **`CMP 0.965` (was `0.991`, `-3.5%` faster than LLVM)**, `MEM 1.173`, `SIZ 1.125`.
- `PLIRON_PROFILE=release python3 harness/gate.py`: **159/159 green in 762.8 s**.
- `regalloc` (`vendor/cranelift-codegen` / `vendor/regalloc2`, outside our lane) is only **4.3–10.1%** of backend `pipeline+compile` CPU time — **~90–96% of backend compile CPU time is inside our own CLIF passes**.

## 4. `regex-automata` `cgu.01` skew — Attributed (rustc-owned)

Raw IR submitted per CGU by rustc's mono-item partitioner:
- Top: `cgu.02` (`41,177` ops / `7,532` blks), `cgu.03` (`36,379` / `5,832`), **`cgu.01` (`35,499` / `6,253`)**, `cgu.15` (`29,487`), `cgu.08` (`26,591`), `cgu.13` (`24,947`).
- Bottom: `cgu.12` (`2,168` ops), `cgu.05` (`2,676`), `cgu.11` (`6,547`), `cgu.00` (`7,948`) — **`15–19×` imbalance** controlled by rustc.
- Even on the same raw op count, `cgu.01` takes **`1.91×` longer per op** than `cgu.03` (`1,704 ms` on `35.5k` ops vs `891 ms` on `36.4k`; `regalloc 168 vs 59 ms`) because rustc placed the largest dense state machines (`dfa::search::find_fwd::<dense::DFA<Vec<u32>>>` `7.58 ms` VCode lowering, `hybrid::dfa::Lazy::cache_next_state` `5.65 ms`, `meta::strategy::ReverseSuffix::search_slots` `1.26 ms`, `PikeVM::search_imp` `0.88 ms`, `PikeVM::which_overlapping_imp` `0.81 ms`) there. Intra-CGU `fn_pool` parallelism is already active, so the remaining `cgu.01` tail is rustc partitioning + single-function compilation time.
