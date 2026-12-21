# Chunked Partitioning Feasibility & Design (`2026-12-21`)

Status: **design only — no partitioning code written yet.** Follows
[`2026-12-20-x64-cgu16-live-heap.md`](2026-12-20-x64-cgu16-live-heap.md) §7
(which showed `cgu-1` `dsa` crates hold `1.96 GB` reserved in a single
`pliron::Context` while `cgu-16` collapsed the `DECAY-0` gap by `−50.6%` on
`literate-seal` and `−68.2%` on `literate-mls`) and
[`2026-12-20-free-after-lowering-feasibility.md`](2026-12-20-free-after-lowering-feasibility.md)
(which proved incremental free-after-lowering inside one `Context` saves `0 MB`
peak RSS, and verified `FnLower` has zero cross-function body reads).

## 1. Headline Verdict

**Go — chunked partitioning is strongly viable and has a `99.6%` ceiling on
`literate-eval-gen`.**

1. **Intra-function vs cross-function (`literate-eval-gen`, `cgu-0`):**
   - **Pre-inline**: `58,009` functions, `2,657,393` live ops (`arena=2,852,124`).
     Largest single function: **`10,554` ops (`0.40%`)**. Top 10: `2.17%`. Top
     100: `8.36%`. Single-caller private functions: **`44,957` (`81.37%` of
     all ops)**. Largest mutual-recursion SCC: `20` fns / `10,171` ops
     (`0.38%`).
   - **Post-inline**: `10,468` functions (`47,541` inlined away), `6,023,236`
     live ops (`2.27×` expansion). Largest single function: **`21,088` ops
     (`0.35%`)**. Top 100: `12.39%`. Largest SCC: `29,337` ops (`0.49%`).
   - **Final (at `publish`)**: `10,460` functions, `4,858,529` live ops
     (`arena=5,097,712`). Largest single function: **`19,437` ops (`0.40%`)**.
   - **Almost no intra-function bottleneck exists** (`99.6%` of live IR is
     cross-function). The largest single WCC contains **`98.35%`–`98.57%`**
     of all ops, so naive connected-component splitting cannot partition it —
     **you must cut call edges**.
2. **Must partition *before* `define` (Option B), NOT after (Option A):**
   - On `literate-eval-gen`, `pre-inline` *already* holds `2.85M` arena ops
     and **`2,801 MB`** reserved across `Context` pools (`ops=748MB`,
     `operands=598MB`, `use_links=374MB`, `results=299MB`, `op_links=187MB`,
     `blocks=174MB`, `bargs=149MB`, `op_kind=93MB`, `succs=74MB`, `attrs=74MB`).
   - Splitting after `define` still allocates the full `~2.8 GB` `Context`
     before chunking starts.
   - Partitioning `mono_items` in MIR **before** `CodegenCx::new` / `define`
     ensures no `Context` ever holds more than `~1/K` of pre-inline IR
     (`~166k` ops at `K=16`) — and shrinks the `post-inline` peak by `~10–14×`
     too.
3. **Secondary discovery — `post-inline` flat span pool spike (`3,774 MB` →
   `1,962 MB`):**
   - `PLIRON_IRCOMPACT` currently runs only once, at `publish`
     (`src/cgupool.rs:1349`).
   - At `post-inline` on `literate-eval-gen`, the flat span pools peak at
     **`2,167 MB`** (`operands=1,197MB` / `21.7M` entries, `results=598MB` /
     `10.0M`, `bargs=149MB` / `2.2M`, `attrs=149MB` / `16.9M`, `succs=74MB` /
     `4.0M`) — **69–89% orphaned/dead** before `ircompact` drops `7.9M`
     results, `17.7M` operands, `2.7M` succs, and `2.3M` bargs (`−1,812 MB`
     reserved!).
   - That explains why `eval-gen` `DECAY-0` RSS (`3,985 MB`) exceeds its
     `publish` `ctxmem` (`1,962 MB`). Running `compact_ir_pools()` right after
     `inline` (independent of chunked partitioning) is a small orthogonal
     lever worth measuring separately.

## 2. Measurement Provenance

Per `docs/test-harness.md` audit hygiene:

- **Host:** `big-vps` (`x86_64-unknown-linux-gnu`, 8 cores, 62 GiB RAM,
  read-only `/root/dsa-pliron-bench`, `nice -n 10`, `-j 4`, holding
  `/tmp/dsa-build.lock`, `CARGO_INCREMENTAL=0`,
  `CARGO_PROFILE_RELEASE_LTO=off`, `RUSTFLAGS="-C link-arg=-fuse-ld=bfd"`,
  `--deps stock` via `RUSTC_WORKSPACE_WRAPPER`).
- **Source revision:** `b2d8eb87` (`origin/main`) + temporary read-only
  diagnostic `PLIRON_IR_GRAPH` (`pliron-ir-opt/src/memgraph.rs`, called from
  `irstat::report` at `pre-inline`, `post-inline`, `final`). Reverted after
  measurement.
- **Backend dylib:** `/root/pliron-fft-x64/target/release/librustc_codegen_pliron.so`
  - Built: `2026-12-21 07:18:12 UTC` (`74,612,592` bytes)
  - SHA256: `6fda61a74f2aefe4a5b7aeff23cd1192f7e0578dfa070a09f148e1897d36bf8d`
  - `harness/backend_path.py` key: `e4cac3f9c6250e2e`
- **Note on unrelated pre-existing ICE on `origin/main` (`b2d8eb87`):**
  All three `dsa` crates completed IR-opt and wrote full `PLIRON_IR_GRAPH` and
  `PLIRON_MEM_MARK` outputs, then panicked during Cranelift codegen at
  `vendor/cranelift-codegen/src/remove_constant_phis.rs:299:17`
  (`assert_eq!(edge.args.len(), dst_formals.len())`: `seal` `2 != 3`, `mls`
  `4 != 5`, `eval-gen` `2 != 3`). Quick knob checks on `literate-seal`
  confirmed `PLIRON_BCHECK_COLDEXIT=0`, `PLIRON_BCHECK_SKIP_REVSUB=0`, and
  `PLIRON_TAILMERGE_STORE=0` all still hit the identical ICE. This is unrelated
  to `memgraph.rs` (read-only inside `irstat::report`) and did not occur at
  `ecf5c274`.

## 3. Empirical Breakdown: Five `dsa` Crates (`cgu-1`)

*(Includes `literate-typeset` and `literate-page`, compiled as workspace deps
of `literate-eval-gen`.)*

### 3.1 Scale, reserved `Context` pools, and intra-function concentration

`sum_mb` is the sum of floored MiB fields from `Context::mem_report()`
(`capacity * size_of::<T>()`), measured **before** `ircompact` at `pre-inline`
and `post-inline`, and **after** `ircompact` at `final` (via `ctxmem` mark).

| crate (`cgu-0`) | phase | live fns | live ops | arena ops | `sum_mb` | max fn (`%`) | top 10 (`%`) | top 100 (`%`) | `p50` / `p90` / `p99` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `literate-typeset` | pre-inline | 4,045 | 121,944 | 133,723 | 186 MB | — | — | — | — |
| `literate-typeset` | post-inline | 559 | 433,458 | 445,237 | 251 MB | — | — | — | — |
| `literate-typeset` | final | 559 | 317,754 | 334,931 | 127 MB | — | — | — | — |
| `literate-page` | pre-inline | 5,435 | 228,295 | 245,058 | 247 MB | 1,832 (0.80%) | 4.87% | 22.97% | 17 / 98 / 424 |
| `literate-page` | post-inline | 1,084 | 589,414 | 606,177 | 308 MB | — | — | — | — |
| `literate-page` | final | 1,083 | 444,906 | 467,947 | 171 MB | — | — | — | — |
| `literate-seal` | pre-inline | 8,170 | 372,486 | 401,958 | 376 MB | 2,905 (0.78%) | 5.30% | 22.77% | 13 / 106 / 501 |
| `literate-seal` | post-inline | 1,124 | 1,542,527 | 1,571,999 | 756 MB | 23,297 (1.51%) | 10.52% | 45.12% | 626 / 3,272 / 10,477 |
| `literate-seal` | final | 1,122 | 950,835 | 1,004,163 | 498 MB | — | — | — | — |
| `literate-mls` | pre-inline | 9,212 | 435,264 | 462,134 | 420 MB | 3,916 (0.90%) | 4.29% | 18.03% | 12 / 115 / 459 |
| `literate-mls` | post-inline | 1,471 | 1,132,308 | 1,159,178 | 632 MB | 8,410 (0.74%) | 6.29% | 34.68% | 310 / 2,025 / 5,225 |
| `literate-mls` | final | 1,471 | 903,812 | 936,423 | 335 MB | — | — | — | — |
| **`literate-eval-gen`** | **pre-inline** | **58,009** | **2,657,393** | **2,852,124** | **2,801 MB** | **10,554 (0.40%)** | **2.17%** | **8.36%** | **12 / 94 / 503** |
| **`literate-eval-gen`** | **post-inline** | **10,468** | **6,023,236** | **6,217,967** | **3,774 MB** | **21,088 (0.35%)** | **2.40%** | **12.39%** | **140 / 1,572 / 5,203** |
| **`literate-eval-gen`** | **final** | **10,460** | **4,858,529** | **5,097,712** | **1,962 MB** | **19,437 (0.40%)** | **2.45%** | **12.50%** | **95 / 1,247 / 4,205** |

### 3.2 `literate-eval-gen` pool-by-pool trajectory (`mem_report`)

| pool | `pre-inline` (cap / len) | `post-inline` (cap / len) | `final` post-`ircompact` (cap / len) | orphaned at `post-inline` vs `final` |
|---|---:|---:|---:|---:|
| `ops` | 748 MB / 2.85M | 748 MB / 6.22M | 748 MB / 5.10M | (SlotMap, not compacted) |
| `blocks` | 174 MB / 0.43M | 174 MB / 1.45M | 174 MB / 1.24M | (SlotMap, not compacted) |
| `use_links` | 374 MB / 4.38M | 374 MB / 10.05M | 374 MB / 10.14M | (arena, not compacted) |
| `op_links` | 187 MB / 2.85M | 187 MB / 6.22M | 187 MB / 6.31M | (arena, not compacted) |
| `op_kind` | 93 MB / 2.85M | 93 MB / 6.22M | 93 MB / 6.31M | (parallel vec) |
| `block_links` | 31 MB / 0.43M | 31 MB / 1.45M | 31 MB / 1.46M | (arena, not compacted) |
| **`operands`** | 598 MB / 3.95M | **1,197 MB / 21.70M** | **194 MB / 6.27M** | **−1,003 MB (71% dead)** |
| **`results`** | 299 MB / 2.03M | **598 MB / 9.98M** | **96 MB / 3.12M** | **−502 MB (69% dead)** |
| **`bargs`** | 149 MB / 0.12M | **149 MB / 2.21M** | **7 MB / 0.24M** | **−142 MB (89% dead)** |
| **`attrs`** | 74 MB / 3.50M | **149 MB / 16.91M** | **37 MB / 4.78M** | **−112 MB (72% dead)** |
| **`succs`** | 74 MB / 0.43M | **74 MB / 4.00M** | **21 MB / 1.36M** | **−53 MB (66% dead)** |
| **Total** | **2,801 MB** | **3,774 MB** | **1,962 MB** | **−1,812 MB** |

*(Note: `ircompact` mark reported `dropped-result/operand/succ/barg/region = [7918488, 17710019, 2704815, 2287181, 0]`.)*

### 3.3 Call-graph connectivity & linkage (pre-inline)

| crate | `fns` | `Local` / `Export` | `1-caller` (% ops) | `dir` edges / `sites` | `ext` sites / `indirect` | largest WCC (% ops) | largest SCC (% ops) | `addr_taken` fns (% ops) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `literate-page` | 5,435 | 5,091 / 344 | 4,042 (61.7%) | 9,548 / 13,022 | 4,526 / 20 | 5,217 (98.59%) | 127 (1.45%) | 200 (1.3%) |
| `literate-seal` | 8,170 | 8,167 / 1 | 6,067 (75.9%) | 15,419 / 21,972 | 5,522 / 35 | 7,911 (99.48%) | 11 (0.28%) | 303 (0.9%) |
| `literate-mls` | 9,212 | 9,209 / 1 | 6,942 (82.3%) | 18,219 / 23,133 | 5,654 / 35 | 8,819 (99.27%) | 66 (1.64%) | 408 (1.4%) |
| **`literate-eval-gen`** | **58,009** | **58,006 / 1** | **44,957 (81.4%)** | **109,599 / 153,062** | **44,993 / 1,517** | **53,074 (98.35%)** | **20 (0.38%)** | **4,783 (2.2%)** |

*(In all three `--lib --test` crates, `58,006 / 58,009` pre-inline functions
have `Local` linkage; only `main` is `Export`, and `0` are `Preemptible`.)*

### 3.4 Simulated `K`-chunk partitioning (`literate-eval-gen`, pre-inline)

Compares deterministic sorted-name round-robin (`round_robin`) against greedy
connected-affinity clustering with single-caller union-find (`affinity`, bin
cap `1.15 × avg`, mimicking `src/repart.rs`). `dup<=N` is the **upper-bound**
IR duplication if every cross-chunk callee with `<= N` ops were replicated into
every calling chunk.

| strategy | `K` | `max_chunk` (% total, `max/avg`) | `cross_edges` | `cross_sites` | `cross_s128` edges | `dup<=64` | `dup<=128` | `dup<=256` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `round_robin` | 4 | 25.44% (`1.02×`) | 75.5% | 74.5% | 75.6% | 24.45% | 42.84% | 54.24% |
| `affinity` | 4 | 25.00% (`1.00×`) | **37.6%** | **39.5%** | **38.5%** | **9.17%** | **14.08%** | **17.87%** |
| `round_robin` | 8 | 13.25% (`1.06×`) | 87.5% | 86.4% | 87.6% | 31.27% | 53.83% | 69.09% |
| `affinity` | 8 | 12.50% (`1.00×`) | **44.1%** | **46.2%** | **45.0%** | **12.14%** | **18.39%** | **23.22%** |
| `round_robin` | 16 | 6.68% (`1.07×`) | 93.2% | 92.3% | 93.3% | 36.11% | 61.13% | 78.79% |
| `affinity` | 16 | 6.27% (`1.00×`) | **47.5%** | **49.6%** | **48.5%** | **14.74%** | **22.36%** | **27.91%** |
| `round_robin` | 32 | 3.47% (`1.11×`) | 96.9% | 95.9% | 97.0% | 40.35% | 67.93% | 87.29% |
| `affinity` | 32 | 3.59% (`1.15×`) | **51.3%** | **53.5%** | **52.6%** | **17.23%** | **26.31%** | **32.51%** |

**Takeaway:** Affinity clustering cuts cross-chunk edges roughly in **half**
vs round-robin (`47.5%` vs `93.2%` at `K=16`) while keeping balance at `1.00×`
avg. Even under *unbounded* replication of every `<=128`-op cross-chunk callee,
total IR grows only `+22.4%` at `K=16` (amortized across 16 chunks, each chunk
still holds `< 8%` of the unsplit crate!). With bounded cut-edge copies (as in
`repart`), per-chunk `Context` size stays `~6.5–8%` of the monolithic crate —
**a `12–15×` reduction in per-`Context` peak IR.**

*(Note: post-inline `eval-gen` has only `2.76%` `dup<=128` at `K=16` because
the `47,541` tiny helpers already vanished into their callers.)*

### 3.5 `literate-eval-gen` `cgu-1` vs `cgu-16` empirical check

- **`cgu-1` (`default-alloc`, fresh run on `b2d8eb87` + `memgraph`,
  `PLIRON_IR_GRAPH`/`PLIRON_MEM_MARK`/`PLIRON_TRACE_FILE` unset):** peak
  `ru_maxrss` = **`4,482.8 MB`** (`329.8s`, hit the same
  `remove_constant_phis.rs:299` ICE during Cranelift after `lowerfree`),
  matching `ecf5c274`'s `4,476.8 MB` within `6 MB`.
- **`cgu-16` (`CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`):** **not completed**
  in this round. Setting `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` invalidated
  `literate-eval`'s heavy dependency graph (`cranelift-codegen`, `wasmtime`,
  `typst`), and the rebuild was canceled after 9m47s while still compiling
  `cranelift-codegen` under high host load (so `/tmp/dsa-build.lock` was
  released promptly for other lanes). The `cgu-16` validation on
  `literate-seal` (`1,076.9 → 759.6 MB`, gap `−50.6%`) and `literate-mls`
  (`862.3 → 784.9 MB`, gap `−68.2%`) stands as the empirical `cgu-16`
  baseline.

## 4. Design: Backend-Internal Chunked Partitioning (Option B)

### 4.1 Why Option B (MIR-level chunking inside `compile_codegen_unit`)

| option | splits before `define`? | avoids `2.8 GB` `pre-inline` `Context`? | reuses `repart.rs`? | needs rustc changes? |
|---|---|---|---|---|
| **A. Split `Context` after `define` (`finish_pre`)** | No | **No** (`pre-inline` already reserves `2,801 MB`) | No (needs IR graph clone/move across `Context`s) | No |
| **B. Partition `mono_items` before `CodegenCx::new` inside `compile_codegen_unit`** | **Yes** | **Yes** (each chunk holds `~1/K` pre-inline IR from birth) | **Yes** (`repart` affinity + `apply_ownership` + `add_copy_closure`) | No (merges `K` objs via `lto::partial_link_cmd` `-r`) |

Option B is strictly better on both peak RSS and engineering reuse:
1. `rustc_codegen_ssa::traits::ExtraBackendMethods::compile_codegen_unit`
   receives a single `CodegenUnit` and must return one
   `ModuleCodegen<PlironModule>`.
2. When a CGU is large enough to trigger chunking (e.g.,
   `cgu.items().len() >= PLIRON_CHUNK_MIN_ITEMS`, proposed default when
   enabled: `4,096` mono items — `literate-page` has ~5.4k, `seal` ~8.2k,
   `mls` ~9.2k, `eval-gen` ~58k; tiny crates/tests stay untouched!), split its
   `mono_items` deterministically into `K` sub-chunks (`K` derived from item
   count, capped at `PLIRON_CHUNK_MAX`, e.g., `K = clamp(ceil(n / 2048), 2, 16)`).
3. Reuse `src/repart.rs`'s existing MIR-level partitioning machinery —
   factored to accept `items: &[(MonoItem, MonoItemData)]` and `K: usize`
   instead of requiring `tcx.collect_and_partition_mono_items(()).codegen_units.len() > 1`
   (`src/repart.rs:60`):
   - `affinity` clustering (prioritizing single-caller private helpers —
     `81.4%` of `eval-gen`'s pre-inline ops!).
   - `add_copy_closure` (materializing missing non-linkable callees or
     falling back cleanly to unchunked on uncopyable static/global-asm deps).
   - `apply_ownership` (electing a single hidden-external home per shared
     internal/inlined implementation; marking non-owner copies in
     `home_copies`).
   - Deterministic `sym(tcx, item)` sort within every chunk.
4. For each chunk `i` in `0..K` (**with bounded in-flight `Context`s** —
   crucial! `cgu-16` with `PLIRON_CGU_INFLIGHT=8` still holds 8 live `Context`s
   at once; for chunked `cgu-1`, running **sequentially** or under
   `PLIRON_CHUNK_INFLIGHT` (default `1` or `2`!) minimizes peak RSS to `~1/K`
   while still letting each chunk's Cranelift phase-B/C drain in parallel on
   `lower::fn_pool`!):
   - Create `CodegenCx::new(tcx, &format!("{cgu_name}.chunk{i}"), Some(chunk_items.len()))`.
   - `predefine` + `define` only `chunk_items` (plus chunk-scoped `xcgu_home`
     / `xcgu_extra` metadata).
   - Run `finish_pre` → `iropt_head` (publishing into a **chunk-local
     `GlobalFacts`** under deterministic ordinal `i` — wait: see §4.3!).
   - Run `ircompact` (and, if validated separately, post-inline `ircompact`).
   - Run `iropt_tail` (adopting facts from ordinals `< i`, or two-phase all-`K`
     barrier — see §4.3!).
   - Run `finish_b` (drops the chunk's `Context` right after phase A via
     `PLIRON_LOWERFREE`, emits chunk object bytes `obj_i: Vec<u8>`).
   - **Drop `CodegenCx` and `obj_i`? Write `obj_i` to a temp file** so not even
     the `K` object buffers accumulate in RAM (on `eval-gen`, `.text` is
     `80.7 MB`, so `K` temp files keep object memory negligible).
5. Combine the `K` chunk object files into the single `PlironModule.obj` using
   `lto::partial_link_cmd(sess)` (`ld -r` / `cc -r -nostdlib` / Mach-O
   `-r -keep_private_externs`, already implemented in `src/lto.rs:504-553`).
   - **Follow-up optimization:** on Linux/macOS, `obj_i` files that were
     internalized for chunking only (`Local` promoted to `Hidden`) stay
     `Hidden` in the merged `.o`, so they cannot collide with or leak to other
     crates. (On Linux ELF, verify whether `partial_link_cmd` keeps `Hidden`
     visibility cleanly — `repart` already relies on `Hidden` across separate
     `.o` files in `cgu-16` builds.)
   - **Optional future step:** for `cgu-1` crates where `rustc` skips
     `run_thin_lto`, emit directly from `CompiledModule` instead of `-r` —
     only needed if `ld -r` proves slow or changes section alignment.

### 4.2 What Chunked Partitioning Is **Allowed** to Change

| dimension | allowed change | mitigation / bound |
|---|---|---|
| Cross-chunk inlining | Lost for edges that cross chunk boundaries | Affinity clustering keeps `52.5%` of edges (`81.4%` single-caller ops!) together at `K=16`; bounded `repart` cut-edge copies cover tiny hot helpers. Measure runtime & `.text` delta on `dsa` (`literate-seal`/`mls`/`eval-gen`) and `syn cgu-1` before flipping on. |
| Cross-chunk `sroa` / `constload` / `callgvn` / `guardelim` | Visibility restricted to the chunk (plus `xfacts` summaries for imported callees) | Same contract as `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` (`cgu-16`). |
| Cross-chunk `retarg` | Not currently carried in `CguFacts` (`pliron-ir-opt/src/state.rs:1182-1202`) | Acceptable (same as `cgu-16`); can be added to `CguFacts` independently if profiling warrants. |
| Code size (`.text`) | Slight growth from cut-edge copies + lost cross-chunk dead-code folding; slight shrinkage from reduced runaway inlining | Compare directly against `cgu-16` (and `cgu-1`) on `seal`/`mls`/`eval-gen`. |
| Compile time & parallelism | `ld -r` adds one relocatable link per chunked CGU; sequential chunks (`PLIRON_CHUNK_INFLIGHT=1`) trade cross-chunk IR-opt overlap for peak RSS | Each chunk's Cranelift lowering (`fn_pool`) still uses all cores, and smaller `Context`s improve cache locality and reduce `SlotMap`/pool reallocation churn. Measure wall + CPU on `syn cgu-1` and `dsa`. |
| Object-level layout / `.o` internals | Internal chunk order and `Local → Hidden` promotion of cross-chunk referenced symbols | Final binary semantics unchanged; symbol table stays clean (no leaked globals). |

### 4.3 What Chunked Partitioning **Must** Preserve

1. **All cross-chunk IPO summaries (`CguFacts`, `pliron-ir-opt/src/state.rs:1182-1202`):**
   - `nocapture`, `capsum` (and two-phase `GlobalFacts::capsolved` under
     `PLIRON_NOCAPSUM`), `writefx` (dirty-mask union, `u64::MAX` poison),
     `nowrite` (`strict`/`relaxed`), `nnret`, `willreturn`, `nounwind`.
   - **Important detail:** `CguFacts` keys by `CopyKey = (sym, printed_fn_type)`
     and merges conservatively across every emitted copy (a non-ODR or
     summary-less copy poisons the symbol).
   - **Two-phase barrier trade-off for `K` chunks:**
     - *Prefix mode (memory-minimal):* chunk `i` runs `iropt_head` →
       `facts_publish(ord_i)` → `facts_adopt(ord_i)` → `iropt_tail` →
       `finish_b` → **drop `Context` immediately**! Peak live `Context`s =
       `1` (at `PLIRON_CHUNK_INFLIGHT=1`), identical to serial `cgu-16`
       semantics.
     - *All-chunks barrier (`PLIRON_XFACTS_ALL` / `PLIRON_NOCAPSUM`):* if we
       kept all `K` `Context`s alive waiting for chunk `K-1` to publish, we
       would **lose the entire peak RSS win!** Therefore chunked mode must
       either use prefix `facts_adopt(ord_i)` (dropping each `Context` before
       starting chunk `i+1`), or — if all-chunks facts are ever needed —
       run a lightweight `xfacts`-only pass or serialize post-`iropt_head`
       IR to temp files (not recommended for v1).
   - **Multiple-CGU crates:** when a crate already has `M > 1` CGUs and one of
     them is oversized, chunk ordinals must nest deterministically into
     `GlobalFacts` (e.g., `(cgu_ord, chunk_idx)` or reserved stride, never
     colliding with sibling CGUs or thread scheduling). For `cgu-1` crates
     (the primary target), `chunk_idx = 0..K` in deterministic sorted order.
2. **Deterministic, byte-identical output:**
   - Chunk count `K` depends only on deterministic mono-item count and config,
     never on thread count or timing.
   - Chunk assignment, `home` election, and `sym(tcx, item)` ordering within
     every chunk are fully deterministic (identical to `repart`).
   - `xfacts` ordinals follow `chunk_idx = 0..K` regardless of worker
     completion order.
   - `ld -r` input order is strictly `chunk0.o, chunk1.o, ..., chunk{K-1}.o`.
   - `PLIRON_OPT_BISECT` remains deterministic (disable chunking or serialize
     it when bisecting).
3. **Symbol visibility, linkage, and ownership:**
   - Reuse `xcgu::crate_owns_symbol(tcx, inst)` (`src/xcgu.rs:537`): never
     move or promote upstream concrete/generic symbols that another crate may
     also define.
   - Every shared `inlined`/`Internal` item referenced from multiple chunks
     gets exactly **one** elected `Hidden` external owner (`homes`); non-owner
     copies stay `Internal` and may revert to `Import` after inlining
     (`home_copies`). Zero duplicate-symbol errors, zero undefined symbols.
   - `Global` / `Static` / `thread_local` / `used` / `naked` /
     `rustc_std_internal_symbol` / `allocator` / custom `link_section` /
     non-Rust-ABI items stay pinned together in chunk `0` (matching
     `repart::movable_root` and `copyable_required`).
   - `maybe_create_entry_wrapper` runs once (in chunk `0`).
4. **Constants, globals, `extern_bytes`, EH, and debuginfo:**
   - Static/const allocations used by multiple chunks materialize cleanly per
     chunk (wait: verify `static_addr_of` / `const_allocs` linkage for
     unnamed read-only constants — `Internal` per chunk duplicates only small
     constant pools, identical to `cgu-16`; mutable `static`s stay single-home
     in chunk `0` and are `Import`ed by other chunks!).
   - EH (`.eh_frame` / LSDA / COFF `.pdata`/`.xdata`): `ld -r` already merges
     these in `lto.rs`; verify on Linux ELF + macOS Mach-O.
   - `-g` debuginfo (`src/debuginfo.rs:21` `cu_info`): either disable chunking
     under `-g` in v1, or give each chunk its own CU name (`{cgu_name}.chunk{i}`)
     matching how `cgu-16` produces 16 CUs.
5. **Explicit opt-out conditions (matching `src/repart.rs:50-61`):**
   - Disabled by default (`PLIRON_CHUNK=1` opt-in first; `PLIRON_CHUNK=0` off
     switch kept permanently).
   - Off when: `-O0`, incremental builds (`sess.opts.incremental.is_some()`),
     `wasm` (`is_like_wasm` — waffle inliner wants whole module), `PLIRON_HOT`,
     `PLIRON_DEVIRT`, `bitcode_needed` / `fat_lto` (LTO expects one pre-iropt
     IR module per CGU; revisit later if needed), `PLIRON_OPT_FNS`, or
     `DebugInfo != None` (v1 safety).
   - On `add_copy_closure` returning `false` (uncopyable static/global-asm
     dependency), fall back cleanly to unchunked single-`Context` codegen.

## 5. Phased Plan (Recommended Order)

1. **Unrelated prerequisite (route to correctness owner):** resolve the
   `vendor/cranelift-codegen/src/remove_constant_phis.rs:299` ICE hit on
   `literate-seal`/`mls`/`eval-gen` at `b2d8eb87` (so `dsa` links and tests
   pass again).
2. **Phase 0 — Independent quick win (measure before deciding):** test
   running `Context::compact_ir_pools()` immediately after `inline` (default-off
   `PLIRON_IRCOMPACT_POSTINLINE=1`). On `literate-eval-gen`, span pools peak
   at `2,167 MB` at `post-inline` (69–89% orphaned) before `publish` drops
   them to `355 MB`. Measure `DECAY-0` RSS + CPU delta.
3. **Phase 1 — Factor `repart` planner for arbitrary item lists & `K`:**
   extract a pure `plan_for_items(tcx, slot_names, items, home_opts)` from
   `src/repart.rs` with zero behavioral change for existing `cgu > 1` builds
   (verify byte-identical output on `syn cgu-16`).
4. **Phase 2 — Land `PLIRON_CHUNK` default-off (`PLIRON_CHUNK=1`):**
   implement chunked `compile_codegen_unit` for single-CGU non-incremental
   non-LTO native release builds (`K = clamp(ceil(n / 2048), 2, 16)`,
   `PLIRON_CHUNK_INFLIGHT=1`, prefix `xfacts`, temp chunk `.o` files merged
   via `lto::partial_link_cmd`).
   - Add an end-to-end test in `tests/` (single-CGU crate forced through
     `PLIRON_CHUNK=1`, checking cross-chunk calls, `Hidden` ownership,
     determinism, static mut single-home, entry wrapper, and unwind/panic).
   - Measure `literate-seal`, `literate-mls`, `literate-eval-gen`, and
     `syn cgu-1`: `DECAY-0` + default-alloc RSS, `.text`, wall/CPU, unit tests
     (`seal` 81/81, `mls` 5/5, `eval-gen`), and `cgu-16` parity.
5. **Phase 3 — Tune & evaluate flip:** compare `PLIRON_CHUNK` `K` and
   `max_copy_size` trade-offs against `cgu-16` and LLVM; flip default-on in a
   separate commit only after `gate.py`, corpus, and `dsa` suites are clean.
