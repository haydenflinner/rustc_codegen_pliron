# `ptr_base` Memoization and Definitive Cascade `ctime-v3` Summary (2026-12-21)

Task: `task_37c4cbf07d55` (`haydenflinner/cold-pass-cpu`, base `34e58fe6`).

## 1. `ptr_base` Memoization (`pliron-ir-opt/src/inline.rs`)

Strictly byte-identical, zero entity renumbering:
- Added `PtrBaseMemo { pure, top }` valid within `frozen_args`'s read-only `if any_frozen` loop (after `st.region_frozen` writes finish; `st.frozen_loads` is never read by `ptr_base`/`store_src`/`arg_src`/`extract_leaf`).
- `pure: FxHashMap<Value, PtrBaseRes>` caches chains that never entered `LoadOp` (`store_src`) — completely independent of `mem`, so sound for both top-level and recursive callers.
- `top: FxHashMap<Value, PtrBaseRes>` is queried and populated **only** when `mem.is_empty()` on entry (recursive calls always enter with non-empty `mem` after `mem.insert(op)`), keeping cycle cuts exact.
- Reused a single `pb_mem: FxHashSet<Ptr<Operation>>` (cleared per top-level call) and hoisted `load_tid` outside the block loop; threaded `memo: Option<&mut PtrBaseMemo>` through `store_src` and `store_src_in`.

### Verification

Dylibs (release profile, macOS arm64, both cleanly rebuilt from `34e58fe6`):
- `HEAD` (`34e58fe6`): `sha256 89fab1d0ba85b63d1b117a4b505b3827ef5cef4102404bd8224f8e50f87cf62a`
- `NEW` (`34e58fe6` + memo): `sha256 7bc3ba636bccec53df87b848f32afbf12d10422fff11c9032ce631926644afd8`

- **Instruction identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped):** **0 diffs across 6,668 symbols** on all 6 crates (`kernels` 95, `serde-json` 228, `num-bigint` 204, `syn` 2,091, `regex-automata` 1,529, `serde-derive` 2,521).
- **5-pair interleaved A/B (`/usr/bin/time -p`, `PLIRON_STEPCACHE=0`, `loadavg 26.43 → 18.56`):**
  - `syn`: `wall min 2240 → 2140 ms` (**-4.46%**), `cpu min 11940 → 11840 ms` (**-0.84%**), `cpu med 12090 → 12010 ms` (**-0.66%**).
  - `regex-automata`: `wall min 2720 → 2660 ms` (**-2.21%**), `wall med 2910 → 2820 ms` (**-3.09%**), `cpu min +0.15%`, `cpu med -0.07%`.
  - `serde-derive`: `wall min 1970 → 1960 ms` (**-0.51%**), `wall med 2450 → 2160 ms` (**-11.84%**), `cpu min 12000 → 11910 ms` (**-0.75%**), `cpu med 12360 → 12270 ms` (**-0.73%**).
- **Gate (`harness/gate.py --skip debuginfo`):** **passed — 159/159 jobs in 254.1s**.

## 2. Definitive Cascade `ctime-v3` Measurement vs `a3e55df0` (Noon Report Table)

Run: `PLIRON_STEPCACHE=0 python3 harness/ctime.py --v3 --runs 5 --dylib target/release/librustc_codegen_pliron.dylib` (`7bc3ba63...`).
Host: macOS ARM64 (14 cores), `loadavg`: `{ 7.97 15.05 16.72 }` (pre) → `{ 8.56 13.20 15.75 }` (post).

| Crate | `a3e55df0` `CMP` | HEAD `CMP` (`med/5`) | `L / P` s (`med`) | `L / P` s (`min`) | `L / P` spr% | HEAD `min` ratio | `MEM` | `SIZ` | `P / L` bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `1.41x` | **`1.25x`** | `0.288 / 0.359` | `0.280 / 0.343` | `19.4 / 5.9` | `1.226x` | `1.225x` | `1.200x` | `35,360 / 29,468` |
| `kernels-wasm` | `0.80x` | **`0.72x`** | `0.420 / 0.303` | `0.393 / 0.290` | `55.5 / 18.4` | `0.736x` | `1.190x` | `1.097x` | `30,156 / 27,483` |
| `regex-syntax` | `1.06x` | **`1.04x`** | `1.029 / 1.069` | `0.949 / 0.877` | `17.3 / 27.6` | **`0.924x`** | `1.231x` | `1.147x` | `250,046 / 218,052` |
| `regex-wasm` | `0.87x` | **`0.76x`** | `1.947 / 1.478` | `1.730 / 1.428` | `15.7 / 11.8` | `0.825x` | `1.108x` | `1.154x` | `239,507 / 207,567` |
| `syn` | `1.14x` | **`0.95x`** | `2.235 / 2.135` | `1.957 / 2.051` | `36.5 / 10.3` | `1.048x` | **`0.864x`** | **`0.690x`** | `699,528 / 1,013,504` |
| `aho-corasick` | `1.16x` | **`1.04x`** | `0.553 / 0.574` | `0.549 / 0.569` | `1.3 / 4.3` | `1.038x` | `1.235x` | `1.292x` | `156,040 / 120,824` |
| `regex-automata` | `1.60x` | **`1.42x`** | `1.686 / 2.394` | `1.631 / 2.348` | `7.0 / 11.0` | `1.439x` | `1.133x` | `1.315x` | `662,474 / 503,816` |
| `gimli` | `1.06x` | **`0.97x`** | `0.879 / 0.852` | `0.853 / 0.835` | `4.7 / 4.1` | **`0.979x`** | `1.099x` | **`0.855x`** | `51,608 / 60,348` |
| `serde-derive` | `1.17x` | **`1.14x`** | `2.011 / 2.294` | `1.775 / 2.094` | `16.1 / 14.2` | `1.180x` | **`0.974x`** | **`0.969x`** | `1,807,792 / 1,865,008` |
| `serde-json` | `1.11x` | **`1.10x`** | `0.439 / 0.483` | `0.430 / 0.439` | `4.7 / 11.7` | `1.022x` | `1.106x` | `1.378x` | `82,764 / 60,048` |
| `miniz-oxide` | `1.09x` | **`0.99x`** | `0.453 / 0.450` | `0.441 / 0.425` | `7.8 / 6.4` | **`0.964x`** | `1.213x` | `1.193x` | `45,036 / 37,756` |
| `num-bigint` | `1.25x` | **`1.14x`** | `0.718 / 0.821` | `0.665 / 0.762` | `13.4 / 11.6` | `1.145x` | `1.351x` | `1.394x` | `169,236 / 121,428` |
| `unicode-norm` | `1.04x` | **`0.98x`** | `0.194 / 0.191` | `0.191 / 0.183` | `5.0 / 5.2` | **`0.956x`** | `1.000x` | `1.185x` | `4,564 / 3,852` |
| `futures-util` | `0.98x` | `1.01x` | `0.532 / 0.539` | `0.505 / 0.506` | `6.9 / 28.0` | `1.003x` | **`0.988x`** | `1.284x` | `4,740 / 3,692` |

### Summary Geomeans (`a3e55df0` → HEAD)

| Metric | `a3e55df0` | HEAD (`med/5`) | HEAD (`min`) | Δ vs `a3e55df0` |
|---|---:|---:|---:|---:|
| **`v1` `CMP` (5 inputs)** | `1.033x` | **`0.925x`** | `0.937x` | **`-10.45%`** |
| **`v2` `CMP` (8 inputs)** | `1.110x` | **`0.996x`** | `1.007x` | **`-10.27%`** |
| **`v3` `CMP` (14 inputs)** | `1.108x` | **`1.023x`** | **`1.021x`** | **`-7.68%`** (`-7.81%` min) |
| **`v3` `MEM` (14 inputs)** | `1.118x` | **`1.115x`** | — | `-0.27%` |
| **`v3` `SIZ` (14 inputs)** | `1.136x` | **`1.135x`** | — | `-0.09%` |
| **Total code bytes (14 inputs)** | `4,254,001 B` | **`4,238,851 B`** | — | **`-15,150 B`** (`0.9920x` LLVM `4,272,846 B`) |

`v3_med` (`1.0229x`) and `v3_min` (`1.0214x`) agree to **0.15%**, and **13/14** individual crates improved on `CMP` vs `a3e55df0` (`regex-automata` `1.60x → 1.42x`, `kernels` `1.41x → 1.25x`, `syn` `1.14x → 0.95x`, `num-bigint` `1.25x → 1.14x`, `aho-corasick` `1.16x → 1.04x`, `gimli` `1.06x → 0.97x`, `miniz-oxide` `1.09x → 0.99x`, `regex-wasm` `0.87x → 0.76x`, `kernels-wasm` `0.80x → 0.72x`).

### Full Byte-Identical Compile-Cost Cascade (All Landed on `main`, 0 Diffs Each)

1. `767cef43` — `jumpthread` waste cuts
2. `78df165e` — `loadfwd`, `clifpeep`, `uses`, `jumpthread` follow-ups
3. `8fc4540a` — `ifconv2`/`cparm`/`proots`, `DataFlowGraph::inst_values`, `loadfwd::pre` scratch reuse
4. `a176ee20` — `mergechain`, `edgespec`, `rebind_exports`
5. `7406d2eb` — `lto_ir::op_info_by_name` `OnceLock` cache (`-10.6%` `syn` CPU) + Ascent `Proots` removal
6. `e1dcbc52` — zero-`RefCell` `Operation::dispatch` + `dst_reader_scan` + `callee_tags`
7. `4bdb44f3` — `linked_list::{extend_vec, collect_vec}`, `regalloc2` `Flow`/`postopt`, `Uses::build`
8. `a101c377` — remaining 35 `.collect_vec(ctx)` sweep + `inline` single-`op_type_id` / buffer reuse
9. `34e58fe6` — `clone_blocks_into` (`-30%`), `compact_ir_pools` (`-41%`), `ptr_base` inline `SmallVec`
10. This commit — `ptr_base` sound `pure`/`top` memoization

*(x64 `big-vps`: not blocked on; still running sister `wasm-opt` workload, ready for `appbench-w11` CMP re-measurement once idle.)*
