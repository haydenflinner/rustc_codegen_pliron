# `syn` `proots` Profile, `lto_ir::op_info_by_name` Fix, and Cumulative `ctime-v3` vs `a3e55df0` (2026-12-21)

Task: `task_a2efd57ec677` (`haydenflinner/cold-pass-cpu`, base `a176ee20`).

## 1. `syn`-Specific `samply` Profile (`a176ee20`, 11,508 samples)

1. **`lto_ir::op_info_by_name` (`src/lto_ir.rs:614`) was 10.6% of ALL `syn` CPU:**
   - `finish_pre` (`1,521` / `13.2%`) → `lto_ir::encode_module_stream` (`1,520` / `13.2%`) → `encode_body` (`1,396` / `12.1%`) → **`op_info_by_name` (`1,220` / `10.6%`)** → `<OpId as SpecToString>::spec_to_string` (`580` / `5.0%`) + `<OpId as Display>::fmt` (`440` / `3.8%`) + malloc/free (`~100`).
   - Root cause: `op_info_by_name` looped over ~69 op types calling `<$op as Op>::get_opid_static().to_string()` on **every single encoded IR operation**.
2. **`proots` on `syn` (`webmerge_ctx` ~1% of total CPU):**
   - Under `webmerge_ctx`: `web_nf_facts` (16), `key_of::go` (16), `canon_map_facts` (12), `resolve_all_aliases` (12), `vhn::go` (11), `facts_cfg` (7), `paramize` (4).
   - Under `proots` directly, the **#1 cost** was the 2-rule `ascent::ascent!` `Proots` runtime (`RawVecInner::reserve` 17, `HashMap<(Value, Value), ()>` 9, `RawTable::reserve_rehash` 8, `Proots::run` 6, `FromIterator` 6, `HashMap<(), Vec<...>>` 6, `HashMap<(Value,), Vec<...>>` 4, `diffs_rows` 2 = **~58+ samples**), followed by `ControlFlowGraph::with_function` (9), `key_of::go` (7), `paramize_node` (3), `facts_cfg` (2), `aff_facts` (2), `affine_nf` (2), `vhn::go` (1).

## 2. Byte-Identical Waste Cuts Implemented

1. **`src/lto_ir.rs` (`op_info_by_name`):**
   - Cache the ~69-op `String → ConcreteOpInfo` lookup table in a `static TABLE: std::sync::OnceLock<FxHashMap<String, ConcreteOpInfo>>` initialized once per process.
2. **`pliron-clif-opt/src/proots.rs`:**
   - Replace `ascent::ascent! { struct Proots; ... }` + `diffs_rows` with direct linear Rust in `alias_of` (`O(E)`) and `canon_map_facts` (`O(E + |alias|)` tri-state walk matching the least fixpoint, emitting no row on cycles). Affects `canon_map_facts` plus every `alias_of` caller (`celim`, `ivmerge`, `loadfwd`, `loopvec`, `loopversion`, `pipeline`, `zipiv`).
   - Guard `hmap.get(&khash_m(k, hmemo))` behind `!hmap.is_empty()` in `paramize_node`.
   - In `key_of`'s `InstructionData::Load` arm, replace `args(&[arg]).to_vec()` + `Rc::from(a)` with `Rc::new([ak, Key::K(...)])` (1 allocation instead of 2).

## 3. Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `a176ee20`):
- `HEAD` (`a176ee20`): `sha256 82630fbb7d6885f86766b4d53d7e241d766bd1c223e55471fe7c6b7a281a2df3`
- `NEW` (`a176ee20` + cuts): `sha256 1077ab482f01c7b60b7db271a2f89ff69380033422add581198612dd9558c0ca`

### Post-Change `syn` `samply` Profile

- `op_info_by_name`: **1,220 samples (10.6%) → 0 samples**.
- `encode_body`: **1,396 samples (12.1%) → ~130 samples**.
- Ascent `Proots` runtime (`Proots::run`, `HashMap<(), Vec<...>>`, `HashMap<(Value,), Vec<...>>`, `diffs_rows`): **0 samples** (`alias_of` = 5 samples, `canon_map_facts` = 7 samples).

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

### Interleaved Timing (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`, 5 pairs)

First pass (`loadavg 25.11` at start):

| crate | `ifconv2` `min` (`med`) | `sameargs` `min` (`med`) | `sameargs2` `min` (`med`) | `*pipeline*` `min` (`med`) | `wall` `min` (`med`) |
|---|---:|---:|---:|---:|---:|
| `kernels` | +2.80% (-17.35%) | -7.54% (-36.12%) | +0.06% (-6.71%) | +1.13% (+0.61%) | **-12.26%** (+9.15%) |
| `serde-json` | -14.47% (+0.42%) | -11.64% (+25.46%) | +0.21% (-3.96%) | -15.48% (+8.96%) | +1.07% (+5.27%) |
| `num-bigint` | +23.16% (+40.16%) | +24.87% (+24.84%) | +7.94% (+23.56%) | +20.84% (+12.18%) | +6.40% (+7.69%) |
| `syn` | **-5.29%** (-15.65%) | **-23.47%** (-12.18%) | **-15.75%** (-16.74%) | **-12.05%** (-16.08%) | **-20.01%** (-18.11%) |
| `regex-automata` | **-15.46%** (-25.57%) | **-10.93%** (-24.18%) | **-6.73%** (-30.65%) | **-4.15%** (-14.55%) | **-3.79%** (-7.18%) |
| `serde-derive` | +4.50% (-0.56%) | +1.97% (+6.19%) | **-6.96%** (-10.17%) | -1.31% (-1.46%) | -0.56% (-4.34%) |

Re-check on `num-bigint` and `syn` (`loadavg 22.51 → 18.11`):
- `syn`: `ifconv2` **-4.20% / -3.80%**, `sameargs` **-4.67% / +4.26%**, `sameargs2` **-3.71% / -6.11%**, `*pipeline*` **-1.39% / +0.03%**, `wall` **-8.54% / -6.68%** (`2338.2 → 2138.6 ms` min).
- `num-bigint`: `wall` **-11.82% / -8.69%** (`993.6 → 876.2 ms` min); per-step `*pipeline*` stayed noisy under load 22.5 (`+17.4%` min, `+11.9%` med).

### Unit Tests & Gate

- `cargo test -p pliron-clif-opt --lib -- proots`: 5/5 passed.
- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 243.7s**.

## 4. Cumulative `ctime-v3` Comparison: HEAD vs `a3e55df0` Quiet Baseline

Run: `PLIRON_STEPCACHE=0 python3 harness/ctime.py --v3 --runs 3 --dylib target/release/librustc_codegen_pliron.dylib` (`1077ab48...`).
`loadavg`: `{ 6.01 13.53 16.26 }` (pre) → `{ 14.20 14.24 16.25 }` (post).

| Crate | `a3e55df0` `CMP` | HEAD `CMP` (`med`) | HEAD `L / P` s | `L / P` spr% | HEAD `min` ratio | `MEM` | `SIZ` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `1.41x` | **`1.33x`** | `0.281 / 0.372` | `4.8 / 8.1` | `1.310x` | `1.23x` | `1.200x` |
| `kernels-wasm` | `0.80x` | **`0.72x`** | `0.441 / 0.319` | `28.4 / 6.4` | `0.778x` | `1.19x` | `1.097x` |
| `regex-syntax` | `1.06x` | **`0.96x`** | `1.005 / 0.962` | `5.1 / 23.5` | `0.939x` | `1.19x` | `1.149x` |
| `regex-wasm` | `0.87x` | `0.87x` | `1.824 / 1.590` | `7.0 / 5.7` | `0.855x` | `1.12x` | `1.155x` |
| `syn` | `1.14x` | **`1.07x`** | `2.208 / 2.359` | `4.9 / 6.3` | `1.069x` | `0.88x` | **`0.699x`** |
| `aho-corasick` | `1.16x` | **`1.05x`** | `0.612 / 0.645` | `13.9 / 9.7` | `1.035x` | `1.30x` | `1.290x` |
| `regex-automata` | `1.60x` | **`1.55x`** | `1.924 / 2.974` | `29.0 / 9.8` | `1.645x` | `1.16x` | `1.315x` |
| `gimli` | `1.06x` | **`0.93x`** | `0.950 / 0.884` | `19.5 / 4.1` | `1.068x` | `1.08x` | **`0.855x`** |
| `serde-derive` | `1.17x` | `1.46x`* (`1.20x` recheck) | `1.765 / 2.579` | `7.8 / 26.9` | `1.239x` | `0.98x` | **`0.971x`** |
| `serde-json` | `1.11x` | `1.13x` | `0.456 / 0.516` | `28.5 / 8.0` | `1.180x` | `1.15x` | `1.389x` |
| `miniz-oxide` | `1.09x` | **`0.99x`** | `0.472 / 0.466` | `9.3 / 38.3` | `1.030x` | `1.23x` | `1.193x` |
| `num-bigint` | `1.25x` | `1.27x` | `0.677 / 0.857` | `10.9 / 2.4` | `1.262x` | `1.39x` | `1.390x` |
| `unicode-norm` | `1.04x` | **`0.95x`** | `0.205 / 0.196` | `4.5 / 11.9` | `0.951x` | `1.00x` | `1.185x` |
| `futures-util` | `0.98x` | `1.02x` | `0.597 / 0.610` | `31.2 / 15.9` | `0.972x` | `0.98x` | `1.284x` |

*\*`serde-derive` caught the `loadavg 14.20` spike (`P spr% = 26.9%`, `[2.182, 2.876, 2.579]`). Standalone re-check (`--only serde-derive --runs 3`): `1.693s / 2.037s = 1.203x` (`P spr% = 4.6%`, `MEM 0.989x`, `SIZ 0.971x`).*

### Cumulative Geomeans (`a3e55df0` → HEAD)

| Subset | `a3e55df0` `CMP` | HEAD `CMP` (`med`) | Δ vs `a3e55df0` | HEAD `min` geomean |
|---|---:|---:|---:|---:|
| **`v1` (5 inputs)** | `1.033x` | **`0.969x`** | **`-6.21%`** | — |
| **`v2` (8 inputs)** | `1.110x` | **`1.033x`** | **`-6.94%`** | — |
| **`v3` (14 inputs, raw)** | `1.108x` | **`1.071x`** | **`-3.34%`** | `1.076x` |
| **`v3` (14 inputs, `serde-derive=1.203x`)** | `1.108x` | **`1.056x`** | **`-4.67%`** | `1.074x` |

- `MEM` geomean: `1.118x → 1.125x` (noise-level).
- `SIZ` geomean: `1.1360x → 1.1369x`; total code bytes across all 14 inputs: `4,254,001 → 4,250,913 B` (**`-3,088 B`**, `0.9949x` of LLVM total `4,272,846 B`).
- **Caveat for noon report:** `loadavg` rose from `6.01 → 14.20` during this `ctime-v3` run, inflating round spreads (`10–38%` on several crates) compared to `a3e55df0`'s quieter run (`<4.3%` on 13/14 crates). The `min`-based geomean (`1.074x–1.076x`) still confirms a clear cumulative drop from `1.108x` (~`-3.1%` to `-4.7%` relative), and `v1` is now faster than stock LLVM (`0.969x`).
- x64 (`big-vps`): deferred to coordinator (host saturated).
