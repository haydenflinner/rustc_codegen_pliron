# 2026-12-19 — Corpus breadth: `ctime-v3`, `appbench-ext`, `crates.py` tier-2 refresh, and `COR` aging

No compiler passes were changed. All edits are measurement/harness infrastructure:
`harness/ctime.py`, `harness/parity.py`, `harness/crates.py`, `bench/appbench-ext/`,
and docs. Measurements used the release dylib at `86364df5` (read-only from the
`mem-siz` worktree) on `aarch64-apple-darwin`, `nightly-2026-10-22`.

## 1. Compile-corpus breadth (`ctime-v3`, `harness/ctime.py`)

`ctime-v2` (8 inputs) skewed toward parsers/regex/ASTs. `ctime-v3` keeps all
8 `v2` inputs (so `--v2` stays the fast sweep and `--v1` reproduces the original 5)
and adds 6 cached-offline inputs covering missing compile shapes. All rounds are
now **interleaved** by default (order flips LLVM/pliron every round) and emit
per-input min/spread noise stats plus `subset_geomeans` (`v1`, `v2`, `v3`).
Added `--v2`, `--v3`, `--dylib PATH`, `--llvm-only`, and `--no-interleave`.

### Shape & cost/benefit table (new inputs, 5 interleaved rounds, load 10–18)

| input | shape missing from `v2` | artifact | LLVM ms (spr%) | pliron ms (spr%) | CMP | MEM | SIZ | LLVM / pliron `.text` |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `serde-derive` (`1.0.228`) | proc-macro dylib, `quote!` AST codegen | `proc-macro` | 2664 (27.3%) | 3195 (25.4%) | **1.20x** | **1.22x** | 0.99x | 1,837,936 / 1,819,824 B |
| `serde-json` (`1.0.157`) | serialization e2e, visitor/ser/de, float fmt/parse | `rlib` | 754 (14.9%) | 872 (18.6%) | **1.16x** | 1.14x | **1.47x** | 60,480 / 88,880 B |
| `miniz-oxide` (`0.9.1`) | compression deflate/inflate loops, Huffman tables | `rlib` | 583 (11.8%) | 729 (23.6%) | **1.25x** | **1.25x** | **1.55x** | 37,884 / 58,788 B |
| `num-bigint` (`0.5.1`) | wide-integer mul/div/mod/pow, carry chains | `rlib` | 1094 (11.6%) | 1288 (16.8%) | **1.18x** | **1.39x** | **1.59x** | 123,872 / 196,764 B |
| `unicode-norm` (`0.1.26`) | large static unicode tables, binary search | `rlib` | 275 (18.1%) | 275 (12.8%) | 1.00x | 0.99x | 1.20x | 3,852 / 4,640 B |
| `futures-util` (`0.3.34`) | async `Pin`/`Poll` combinators, generic state enums | `rlib` | 1057 (17.2%) | 1021 (47.6%) | 0.97x | 1.00x | 1.22x | 3,692 / 4,492 B |

Note on `.text` weight: `serde-derive` (1.84 MB, larger than `syn`), `num-bigint`
(124 KB), `serde-json` (60 KB), and `miniz-oxide` (38 KB) carry substantial non-generic
machine code. `unicode-norm` (3.9 KB) and `futures-util` (3.7 KB) are mostly static
tables / generic combinators monomorphized in callers — they measure frontend,
table-emission, and async trait-resolution cost rather than heavy backend codegen.

Total sweep cost (`--runs 5`, interleaved): 206 s (~3.4 min; ~2.0 min at default `--runs 3`;
`--v2` stays ~60 s).

### Full `ctime-v3` baseline (`86364df5`, med/5 interleaved, `target/parity/ctime-v3.json`)

| input | LLVM ms | pliron ms | CMP | MEM | SIZ |
|---|---:|---:|---:|---:|---:|
| `kernels` | 344 | 376 | 1.09x | 1.17x | 1.27x |
| `kernels-wasm` | 439 | 349 | 0.80x | 1.19x | 1.20x |
| `regex-syntax` | 1217 | 1204 | 0.99x | 1.28x | 1.21x |
| `regex-wasm` | 2181 | 1793 | 0.82x | 1.18x | 1.16x |
| `syn` | 2812 | 3038 | 1.08x | 1.01x | 0.78x |
| `aho-corasick` | 905 | 889 | 0.98x | 1.31x | 1.26x |
| `regex-automata` | 2744 | 3713 | 1.35x | 1.35x | 1.38x |
| `gimli` | 1317 | 1348 | 1.02x | 1.04x | 0.87x |
| `serde-derive` | 2664 | 3195 | 1.20x | 1.22x | 0.99x |
| `serde-json` | 754 | 872 | 1.16x | 1.14x | 1.47x |
| `miniz-oxide` | 583 | 729 | 1.25x | 1.25x | 1.55x |
| `num-bigint` | 1094 | 1288 | 1.18x | 1.39x | 1.59x |
| `unicode-norm` | 275 | 275 | 1.00x | 0.99x | 1.20x |
| `futures-util` | 1057 | 1021 | 0.97x | 1.00x | 1.22x |
| **`v1` subset (5)** | | | **0.947x** | **1.161x** | **1.107x** |
| **`v2` subset (8)** | | | **1.005x** | **1.185x** | **1.122x** |
| **`v3` full (14)** | | | **1.053x** (96) | **1.173x** (89) | **1.203x** (87) |

Moving `v2` → `v3` drops `CMP` `1.005 -> 1.053x` (100 → 96) and `SIZ` `1.122 -> 1.203x`
(92 → 87), making **`SIZ` the worst axis** ahead of `MEM` (89). The `v1`/`v2` subsets
match the `86364df5` scoreboard (`v1` 0.950/1.166/1.107, `v2` 1.012/1.187/1.122).

## 2. Runtime-corpus breadth (`bench/appbench-ext/`)

The 8 sightglass held-out apps are missing floating-point-heavy, allocation/graph-churn,
LZ4 compression-ratio, and portable SIMD-shaped ARX workloads (`hex-simd` in sightglass
uses raw AVX2/SSE4.1 intrinsics and does not cover aarch64). Added `bench/appbench-ext/`
(offline-pinned, checksummed, interleaved runner supporting `/usr/bin/time -l` on macOS
and `perf stat` on Linux/`big-vps`).

Build cost: **4.8 s LLVM / 10.5 s pliron**; runtime (5 interleaved rounds): **~17 s total**.
Exact instruction ratios repeated to `0.001x` across back-to-back runs (`86364df5`,
`aarch64-apple-darwin`, `target/parity/appbench-ext.json`):

| workload | shape | LLVM ms | pliron ms | wall | ins | cyc | checksum |
|---|---|---:|---:|---:|---:|---:|---|
| `lz4_roundtrip` | compression ratio-sensitive (`lz4_flex 0.14.2`) | 24.84 | 26.96 | 1.085x | **1.229x** | 1.078x | OK (`6099200`) |
| `fft_f64` | floating-point heavy (`rustfft 6.4.1`) | 27.12 | 49.97 | **1.842x** | **1.743x** | **1.791x** | OK (`363713`) |
| `petgraph_alloc` | allocation/pointer-chasing/drop (`petgraph 0.8.3`) | 7.22 | 10.40 | **1.440x** | **1.348x** | **1.343x** | OK (`9618738`) |
| `bigint_modpow` | wide-int + `BigUint` allocs (`num-bigint 0.5.1`) | 20.23 | 20.73 | 1.025x | **1.136x** | 1.010x | OK (`10290637671341670279`) |
| `chacha_arx` | portable branchless SIMD-shaped ARX | 29.05 | 29.05 | 1.000x | 1.012x | 0.987x | OK (`859654891168374`) |
| **GEOMEAN (5)** | | | | **1.242x** | **1.271x** | **1.209x** | **5/5 OK** |

`fft_f64` (`1.743x` insns) and `petgraph_alloc` (`1.348x` insns) expose major runtime
gaps invisible to `SPD` (0.902x) and sightglass (1.006x). Note: on `big-vps`,
`/persist/pliron/appbench` (8 existing x86-64 workloads) remains untracked and
`/tmp/dsa-build.lock` was held during this session; `bench/appbench-ext/run.py`
is ready to run there with `--perf` once the lock clears.

## 3. Correctness breadth (`crates.py` tier-2 refresh & `COR` aging)

### Harness changes
- `harness/crates.py`: added `--only-tier N`, `--dylib PATH`, `report-meta.json`, and
  per-tier `report-tier{N}.json` (so tier-1 runs no longer erase tier-2/3 history).
  Omitted `+{TOOLCHAIN}` when `rustup` is absent so Nix environments (`big-vps`) work.
- `harness/parity.py`: wired freshness thresholds into `COR` (`crates`/`fuzz`: aging > 7 d,
  `STALE` > 14 d; `ui`: aging > 14 d, `STALE` > 30 d). Stale suites keep their numeric
  contribution (no silent score jumps) but print `STALE` inline, add a warning line under
  the card header, show `t2`/`t3` freshness in `crates` detail, and record
  `correctness_freshness` + `stale_suites` in `summary.json`.

### Tier-2 refresh (`86364df5`, `aarch64-apple-darwin`, `--only-tier 2 --deps stock --jobs 4 --timeout 240`)

9/11 clean, **2 real pliron-only crashes caught** (total wall 18m50s, peak disk 1.4 GB
in `target/crates/target-*`, cleaned after run; `target/crates/report-tier2.json` retained):

| status | crate | stock pass/fail (s) | pliron pass/fail (s) | pliron-only failure |
|---|---|---|---|---|
| ok | `crossbeam-utils-0.8.23` | 221/0 (36.3s) | 221/0 (36.2s) | 0 |
| ok | `crossbeam-epoch-0.9.21` | 93/0 (12.1s) | 93/0 (12.3s) | 0 |
| ok | `crossbeam-deque-0.8.8` | 72/0 (10.3s) | 72/0 (11.8s) | 0 |
| ok | `crossbeam-queue-0.3.14` | 42/0 (5.4s) | 42/0 (7.1s) | 0 |
| ok | `crossbeam-channel-0.5.17` | 463/0 (77.8s) | 463/0 (82.5s) | 0 |
| ok | `parking_lot-0.13.0` | 116/0 (15.2s) | 116/0 (16.6s) | 0 |
| ok | `rayon-core-1.13.0` | 137/0 (15.8s) | 137/0 (24.6s) | 0 |
| ok | `rayon-1.12.0` | 578/0 (71.5s) | 578/0 (66.6s) | 0 |
| **TIMEOUT** | **`tokio-1.54.1`** | **2310/0 (204.9s)** | 233/0 (240.0s) | **`SIGILL` (signal 4)** in `runtime::time::tests::change_waker` |
| **FAIL** | **`serde_json-1.0.154`** | **241/0 (71.6s)** | 164/0 (75.5s) | **`SIGSEGV` (signal 11)** in `tests/test.rs::test_effectively_string_keys` |
| ok | `toml-1.1.8+spec-1.1.0` | 17/0 (14.4s) | 17/0 (15.3s) | 0 |

Repro commands (isolated via `--test-threads=1`):
- `harness/crates.py --only serde_json --tier 2` → `test-cb51c7ad3d6921c7 --test-threads=1` crashes with `SIGSEGV` in `test_effectively_string_keys`.
- `harness/crates.py --only tokio --tier 2` → `tokio-439a49c0a4c1939a --test-threads=1` crashes with `SIGILL` in `runtime::time::tests::change_waker`.
- Note: `tokio` stock no longer stalls under `nightly-2026-10-22` (2310/0 in 204.9 s).

### Tier-3 checkout audit
| crate | local path | pinned commit | status |
|---|---|---|---|
| `nushell` | `~/code/nushell` | `4c175fa99ad9` | present (`OK`) |
| `rapier` | `~/code/rapier` | `a306004de244` | present (`OK`) |
| `prql` | `~/code/prql` | `28bbf13c0482` | present (`OK`) |
| `rune` | `~/code/rune` | `f67a45eac99e` | present (`OK`) |
| `uiua` | `~/code/uiua` | `637789911eae` | **missing** |
| `makepad` | `~/code/makepad-upstream` | `e72677c88036` | **missing** |

Not run locally on constrained macOS (23–32 GiB free; full tier-3 apps require multi-GB target dirs and hours). Run on `big-vps` once `/tmp/dsa-build.lock` is free.

### Proposed tier-1 expansion (with cost estimates)
Adding these 4 crates to tier 1 would catch static-table, FP/FFT, LZ4, and serialization
bugs inside the default ~10-min sweep (promote `serde_json` from tier 2 once its SIGSEGV is fixed):
- `unicode-normalization-0.1.26` (~15 s stock + ~15 s pliron; tiny dep `tinyvec`)
- `lz4_flex-0.14.2` (~20 s/side; pure Rust LZ4 compression)
- `rustfft-6.4.1` (~45 s/side; FP-heavy FFT test suite — pairs with `appbench-ext` `fft_f64`)
- `serde_json-1.0.154` (measured above: 71.6 s stock / 75.5 s pliron; currently **FAIL**)
Total incremental tier-1 cost: **~2.5 min/side (~5 min total, stock cached after run 1)**.

## 4. Round 2 follow-up: crash root causes, reproducers, and tier-1 promotion (`86364df5`)

Unwired minimal reproducers live in `tests/repro/` (kept out of `test.sh` and
`harness/gate.py` so `main` stays green). Both crashes are **longstanding**, not
recent regressions from `mem-siz`:

1. **`serde_json-1.0.154` `SIGSEGV` (`rc = -11`) — `tests/repro/serde_json_deadconst_xzrfold.clif`**
   - Fault: `IntoIter<String, Value>::next +84` (`str q21, [x8]`, `far = 0x1`, write abort `esr = 0x92000046`).
   - Caller: `<BTreeMap<Wrapper, i32> as Deserialize>::deserialize::<serde_json::Value>`.
     In `block21 -> block40`, `mov x0, sp` (`v1981 = stack_addr.i64 ss4`) is dropped,
     leaving stale `x0 = 1` from `block19` (`const0 = {1, 0}` via `mov w0, #1; fmov h26, w0`);
     `block40` passes `x0` as `sret` in `x8` (back-edge `block47` emits `mov x0, sp` properly).
   - Bisect: **fixes (`rc = 0`)**: `PLIRON_REMAT=0` (77/77 `tests/test.rs` pass),
     `PLIRON_REMAT_STORE=0`, `PLIRON_DEADCONST=0`, `PLIRON_XZRFOLD=0`.
     **Still crashes (`rc = -11`)**: `PLIRON_OPT=0`, `PLIRON_X16_BASECACHE=0`, `PLIRON_X17=0`,
     `PLIRON_RA2_POSTOPT=0`, `PLIRON_RA2_REGION=0`, `PLIRON_RA2_SPILLHOIST=0`, `PLIRON_RELOADCSE=0`,
     `PLIRON_SPILLCSE=0`, `PLIRON_RELOADCSE_ANY=0`, `PLIRON_REMATW=0`, `PLIRON_REMAT_SADDR=0`,
     `PLIRON_PLACEFIX=0`, `PLIRON_VCONST_DEDUP=0`, `PLIRON_MCP=0`.
   - Disasm diff: `PLIRON_XZRFOLD=0` emits `mov w0, wzr; str x0, [sp, #0x198]; mov x0, sp; b block40`.
     `PLIRON_DEADCONST=0` keeps `Inst 22` (`mov x0, sp`) but still drops the `mov x0, sp` after
     `str xzr, [sp, #0x198]`. Default drops both.
   - Introducing commits: `3577fbd8` (`xzr_fold_scan`), `9589c9f7` (`dead_slots`), `d87a7bdd` (`PLIRON_DEADCONST`).

2. **`tokio-1.54.1` `SIGILL` (`rc = -4`) — `tests/repro/tokio_isb_align.rs`**
   - Fault: `___pliron_llvm_aarch64_isb` placed at `0x10002742b` (`mod 4 == 3`) immediately
     after a 43-byte table (`0x100027400..0x10002742b`) in `__TEXT,__text`. AArch64 `bl`
     truncates the low 2 bits to `0x100027428` (`df313731`, `<unknown>`) -> `SIGILL`.
     Also hits `drop_timer`, `reset_future`, `single_timer`, and `mpsc::list::Tx::find_block`.
   - Root cause: `push_stub` in `src/asm.rs:296` emits Mach-O stubs directly into
     `__TEXT,__text,regular,pure_instructions` without `.p2align 2` (lines 300 COFF and
     304 ELF also omit it; alias trampolines at lines 267/273 have `.p2align 2`).
   - Introducing commit: `fa55db79` (initial Mach-O support).

### Tier-1 promotion (measured at `86364df5`, `aarch64-apple-darwin`, `--deps stock`)
Added 3 clean crates to tier 1 in `harness/crates.py` (now **23 crates**; `serde_json` stays
in tier 2 until fixed):

| status | crate | stock pass/fail (s) | pliron pass/fail (s) | pliron-only |
|---|---|---:|---:|---:|
| ok | `unicode-normalization-0.1.26` | 14/0 (1.5s) | 14/0 (2.6s) | 0 |
| ok | `lz4_flex-0.14.2` | 29/0 (30.6s) | 29/0 (29.2s) | 0 |
| ok | `rustfft-6.4.1` | 143/0 (16.7s) | 143/0 (31.1s) | 0 |

Measured incremental cost: **48.8 s stock (cached after run 1) + 62.9 s pliron (~1.0 min recurring)**
for 186 new passing tests.

### Pending environment items
- **`big-vps`**: `/tmp/dsa-build.lock` remained held by `/persist/lanes/slot-2` (`tools/memex web build`)
  throughout this pass, so `ctime-v3`, `appbench-ext`, and tier-3 runs remain queued.
- **Windows (`haydu@desktop-e1abthn`)**: confirmed reachable (`DESKTOP-E1ABTHN`, Windows `10.0.26300.10251`);
  full card refresh remains queued behind crash fixes and `big-vps` breadth.

Note on baselines: all ratios above (`ctime-v3`, `appbench-ext`, tier-1 additions, tier-2 refresh)
were measured on `86364df5` (`aarch64-apple-darwin`), not re-run after later `main` commits;
the `v2 -> v3` `SIZ` delta (`1.122 -> 1.203x`) is purely input mix on the same binary.

## 5. Round 3: crash fixes verified, `serde_json` promoted, `big-vps` & Windows baselines (`d86627b3`)

Both fixes landed on `main` (`9f97c568` `push_stub` `.p2align 2`; `d86627b3` `mirror_dead` ignoring
`dead_slots`) with permanent regression tests (`tests/asm/stub_align.rs`,
`pliron-clif-opt/tests/repro_serde_json.rs`).

### Release-dylib verification (`d86627b3`, `aarch64-apple-darwin`, `--deps stock`)
| status | crate | stock pass/fail (s) | pliron pass/fail (s) | pliron-only |
|---|---|---:|---:|---:|
| ok | `tokio-1.54.1` | 2310/0 (204.9s cached) | **2310/0** (283.8s) | 0 |
| ok | `serde_json-1.0.154` | 241/0 (71.6s cached) | **241/0** (36.4s) | 0 |

Promoted `serde_json` from tier 2 to tier 1 in `harness/crates.py` (tier 1: **24 crates**;
tier 2: 10 crates; all 34 green).

### Refreshed `ctime-v3` (`d86627b3`, interleaved `med/3`)

| input | macOS CMP / MEM / SIZ | `big-vps` x64 CMP / MEM / SIZ | Win x64 CMP / MEM / SIZ (partial) |
|---|---|---|---|
| `kernels` | 1.11 / 1.17 / 1.26 | 1.55 / 1.26 / 1.31 | 1.03 / 1.04 / 1.34 |
| `kernels-wasm` | 0.79 / 1.18 / 1.20 | 0.97 / 1.20 / 1.20 | 0.77 / 1.05 / 1.20 |
| `regex-syntax` | 0.91 / 1.28 / 1.21 | 1.39 / 1.65 / 1.35 | 1.18 / 1.52 / 1.27 |
| `regex-wasm` | 0.78 / 1.24 / 1.16 | 0.85 / 1.26 / 1.16 | 0.77 / 1.12 / 1.17 |
| `syn` | 1.09 / 1.02 / 0.78 | 1.20 / 1.82 / 0.83 | *(SSH timeout)* |
| `aho-corasick` | 1.01 / 1.27 / 1.25 | 1.31 / 1.78 / 1.22 | — |
| `regex-automata` | 1.39 / 1.35 / 1.37 | 1.14 / 2.02 / 1.39 | — |
| `gimli` | 1.05 / 1.03 / 0.88 | 1.15 / 1.08 / 1.03 | — |
| `serde-derive` | 1.10 / 1.24 / 0.99 | 1.50 / 1.96 / 1.00 | — |
| `serde-json` | 1.21 / 1.12 / 1.47 | 1.24 / 1.25 / 1.34 | — |
| `miniz-oxide` | 1.26 / 1.25 / 1.55 | 1.52 / 1.28 / 1.69 | — |
| `num-bigint` | 1.21 / 1.37 / 1.58 | 1.48 / 1.84 / 1.54 | — |
| `unicode-norm` | 1.03 / 0.99 / 1.20 | 1.03 / 1.06 / 1.20 | — |
| `futures-util` | 1.11 / 0.95 / 1.22 | 1.01 / 1.05 / 1.23 | — |
| **`v1` subset (5)** | **0.925 / 1.173 / 1.105** | **1.164 / 1.417 / 1.152** | — |
| **`v2` subset (8)** | **1.000 / 1.187 / 1.120** | **1.178 / 1.473 / 1.171** | — |
| **`v3` full (14)** | **1.062 / 1.168 / 1.200** | **1.220 / 1.425 / 1.230** | — |

### Refreshed `appbench-ext` (`d86627b3`, interleaved `med/5`, 5/5 OK on both)

| workload | macOS wall / ins / cyc | `big-vps` x64 wall / ins / cyc | `big-vps` L ms / P ms |
|---|---|---|---|
| `lz4_roundtrip` | 1.094 / 1.233 / 1.083 | 1.139 / 1.224 / 1.133 | 47.31 / 53.91 |
| `fft_f64` | 1.877 / 1.745 / 1.818 | **29.866 / 27.981 / 29.482** | **34.81 / 1039.59** |
| `petgraph_alloc` | 1.397 / 1.357 / 1.312 | 1.535 / 1.516 / 1.480 | 9.44 / 14.49 |
| `bigint_modpow` | 0.996 / 1.134 / 1.001 | 1.320 / 1.358 / 1.310 | 35.58 / 46.97 |
| `chacha_arx` | 0.991 / 1.011 / 0.982 | 1.046 / 0.979 / 1.055 | 43.77 / 45.80 |
| **GEOMEAN (5)** | **1.232 / 1.273 / 1.205** | **2.353 / 2.332 / 2.328** | — |

**Major x86-64 finding**: `perf report` attributes **98.4%** of `fft_f64` (`1,039.6 ms`, `29.9x` LLVM) to 4 `rustfft` AVX `f64` routines:
- `Butterfly512Avx64::<f64>::column_butterflies_and_transpose` — `42.46%`
- `MixedRadix8xnAvx::<f64, f64>::perform_column_butterflies` — `25.69%`
- `Butterfly512Avx64::<f64>::row_butterflies` — `20.13%`
- `MixedRadix8xnAvx::<f64, f64>::transpose` — `10.13%`

### Remaining environment notes
- **Windows (`DESKTOP-E1ABTHN`)**: release `rustc_codegen_pliron.dll` (`49.2 MB`) built cleanly in `10m 51s` (`BelowNormal`) in `D:\pliron-win-card` (external `Elements` USB HDD). Moving the runner to internal NVMe SSD `C:\pliron-win-fast` resolved the HDD/SSH timeouts (archived JSONs to `D:\pliron-win-card\target\parity\`, cleaned `C:\pliron-win-fast` back to `24.3 GB` free).
- **Tier 3 (`big-vps`)**: all 4 available apps completed below (`prql`, `rune`, `nushell` **ok**, `rapier` **FAIL** due to `stmxcsr`/`ldmxcsr` `ud2` stubs); `uiua`/`makepad` are absent on both macOS and `big-vps`.

## 6. Round 4: `big-vps` tier-3 (4/4 available apps) and Windows NVMe `ctime-v3`/`appbench-ext` (`d86627b3`)

All measurements below used the `d86627b3` release dylib (prior to `b2cd531e` on `main`, which landed `mem-siz`'s `aarch64` `fft_f64` work, `PLIRON_PGO_INLINE_TWOPHASE`/`MEMOP`, `PLIRON_AVX1_YMM`/`VSHUF256_SPLIT`/`VEC_FMA`, and `bd2c4bec` stepcache fixes).

### `big-vps` x86-64 tier-3 (`--deps stock --jobs 4`, `nice -n 10`, under `/tmp/dsa-build.lock`)

| status | crate | stock pass/fail (s) | pliron pass/fail (s) | pliron-only failure |
|---|---|---|---|---|
| ok | `prql-28bbf13c0482` | 543/15 (222.6s) | 543/15 (441.9s) | 0 |
| **FAIL** | **`rapier-a306004de244`** | **155/0 (502.9s)** | **80/1 (973.4s)** | **`SIGILL` (signal 4)** in `rapier2d`, `rapier2d-f64`, `rapier3d`, `rapier3d-f64` + `rapier3d` doctest `PhysicsPipeline::step (line 449)` |
| ok | `rune-f67a45eac99e` | 608/2 (340.0s) | 608/2 (391.9s) | 0 *(w/ OpenSSL 3.5.9 dev)* |
| ok | `nushell-4c175fa99ad9` | 3504/5 (2041.8s) | 3504/5 (2503.5s) | 0 *(w/ OpenSSL 3.5.9 dev)* |

- First `rune` run printed a false **`ok 0/0`** because `openssl-sys` failed without `OPENSSL_LIB_DIR`/`OPENSSL_INCLUDE_DIR`/`PKG_CONFIG_PATH` and `harness/crates.py:230` only checked `"could not compile"`. Fixed `crates.py` to also match `"warning: build failed, waiting for other jobs to finish"`, `"error: build failed"`, and non-zero `0/0` exits; cleared poisoned `stock-cache` entry and re-ran cleanly with `/nix/store/*-openssl-3.5.9*`.

- Isolated `rapier2d` crash (`--test-threads=1`): `pipeline::physics_pipeline::test::collider_removal_before_step` dies with `RC=132` (`SIGILL: illegal instruction`).
- **Root cause (minimized, unrelated to AVX2/YMM)**: all four core lib binaries (`rapier2d` `0xcc908`, `rapier2d-f64` `0x112e90`, `rapier3d` `0x13e488`, `rapier3d-f64` `0x109de0`) trap on **`ud2`** inside **`__pliron_llvm_x86_sse_stmxcsr`** (with `__pliron_llvm_x86_sse_ldmxcsr` immediately after it, also `ud2`). `rapier/src/utils.rs:458-479` calls `_mm_getcsr()` / `_mm_setcsr(orig | _MM_FLUSH_ZERO_ON | (1 << 6))` to enable DAZ/FTZ and restore on drop. `src/asm.rs:232` falls through to `ud2` for both intrinsics (longstanding since `ee28fc45`).
- Unwired minimal reproducer: `tests/repro/x86_stmxcsr_ldmxcsr.rs` (`STOCK_RC=0`, `PLIRON_RC=132`, `PLIRON_AVX2_YMM=0` `RC=132`). Preserved original failing binary: `/root/pliron-cb-x64/target/repro-rapier/rapier2d.orig`.
- `rapier3d` doctest `crates/rapier3d/../../src/pipeline/physics_pipeline.rs - pipeline::physics_pipeline::PhysicsPipeline::step (line 449)`: `Test executable failed (terminated by signal)` (`dmesg`: `rust_out[3132868] trap invalid opcode`).
- `uiua` and `makepad` unavailable on both macOS and `big-vps`.

### Windows x86-64 NVMe SSD (`DESKTOP-E1ABTHN`, `C:\pliron-win-fast`, `d86627b3`, `BelowNormal`)

Staging a lightweight runner on the internal Samsung 970 EVO Plus NVMe SSD (`C:`, `24.6 GB` free) completed 13/14 `ctime-v3` inputs per-input in `5m 56s` (`futures-util` skipped: missing cached dependency in Windows cargo registry):

| input | LLVM ms | pliron ms | CMP | MEM | SIZ | spread L/P |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 974 | 1073 | 1.101x | 1.030x | 1.341x | 16.6% / 29.4% |
| `kernels-wasm` | 1239 | 923 | 0.745x | 1.053x | 1.196x | 1.7% / 7.5% |
| `regex-syntax` | 4181 | 4923 | 1.178x | 1.491x | 1.267x | 4.2% / 1.1% |
| `regex-wasm` | 5976 | 4705 | 0.787x | 1.125x | 1.171x | 1.7% / 0.9% |
| `syn` | 12320 | 11813 | 0.959x | 1.507x | 0.710x | 1.8% / 1.6% |
| `aho-corasick` | 4257 | 4760 | 1.118x | 1.433x | 1.340x | 3.1% / 3.0% |
| `regex-automata` | 9351 | 12170 | 1.302x | 1.557x | 1.364x | 9.4% / 1.6% |
| `gimli` | 3515 | 3609 | 1.027x | 1.052x | 0.974x | 4.1% / 0.5% |
| `serde-derive` | 9565 | 10256 | 1.072x | 1.708x | 1.015x | 6.3% / 1.8% |
| `serde-json` | 1973 | 2296 | 1.164x | 1.104x | 1.444x | 11.7% / 6.3% |
| `miniz-oxide` | 1427 | 1772 | 1.242x | 1.030x | 1.665x | 2.3% / 3.6% |
| `num-bigint` (r2) | 4535 | 11059 | 2.438x* | 1.332x | 1.655x | 77.2% / 56.7% |
| `unicode-norm` | 664 | 659 | 0.992x | 1.019x | 1.216x | 1.8% / 2.3% |
| `futures-util` | — | — | *(missing cached dep)* | — | — | — |
| **`v1` subset (5)** | | | **0.939x** | **1.223x** | **1.110x** | |
| **`v2` subset (8)** | | | **1.011x** | **1.262x** | **1.147x** | |
| **`v3` partial (13/14)** | | | **1.114x** | **1.243x** | **1.230x** | |

\*`num-bigint` hit transient Windows jitter in both r1 (`min 3.34s vs 6.24s`, med `2.604x`) and r2 (`min 4.37s vs 6.51s`, med `2.438x`, min ratio `1.491x`).

Fixed `bench/appbench-ext/run.py` for Windows (`.exe` suffix and forward-slash `-Zcodegen-backend` path) and ran `appbench-ext` (`--rounds 5 --clean`, MSVC wall clock only, 5/5 checksums OK):

| workload | LLVM ms | pliron ms | wall | chk |
|---|---:|---:|---:|---|
| `lz4_roundtrip` | 115.63 | 73.69 | 0.637x | OK |
| `fft_f64` | 124.21 | 1439.69 | **11.591x** | OK |
| `petgraph_alloc` | 23.66 | 22.59 | 0.955x | OK |
| `bigint_modpow` | 44.38 | 68.93 | 1.553x | OK |
| `chacha_arx` | 56.17 | 57.65 | 1.026x | OK |
| **GEOMEAN (5)** | | | **1.622x** | **5/5 OK** |

`fft_f64` reproduces the x86-64 AVX gap on Windows MSVC (`11.591x`, routed to `mem-siz`).

## 7. Round 5: End-to-end verification of `03d5be10` (`rust-compression`) and `f7bbf822` (`rapier`) at `cca42808`

Built fresh `cca42808` release `.so` (`72M`) in `/root/pliron-cb-x64` on `big-vps` x86-64 Linux (includes both `03d5be10` RELOADFOLD/TWOADDR TAILDUP-aliasing fix and `f7bbf822` `llvm.x86.sse.{st,ld}mxcsr` stubs):

- **Sightglass `rust-compression`** (`default.input` 60,000 B, SHA256 `2fd0accb2633950c2988d7ef3b550b1ef8ad35401626fd8ae3fd0564b102f876`):
  - `STOCK_RC=0`, **`PLIRON_RC=0`**
  - gzip: **`220 B`**, SHA256 `320970fc194d8605e3965b6a7f310b24672eeabb2dc70c5d8542d532da39fcfe` (`GZ_BYTE_EXACT=OK`)
  - brotli: **`31 B`**, SHA256 `49e1c2e4de2e57cf8bbccd250c31869f809ecd1c0cd865cfbc59c444e6e26805` (`BR_BYTE_EXACT=OK`)
- **`rapier-a306004de244` (`--deps stock`)**:
  - `rapier2d --lib`: **`ok` (16/0)** — `collider_removal_before_step ... ok`
  - `rapier2d-f64 --lib`: **`ok` (16/0)** — `collider_removal_before_step ... ok`
  - `rapier3d --lib`: **`ok` (19/0)** — `collider_removal_before_step ... ok`
  - `rapier3d-f64 --lib`: **`ok` (15/0)** — `collider_removal_before_step ... ok`
  - `rapier3d --doc`: **`ok` (81/0, 15 ignored)** — `PhysicsPipeline::step (line 449) ... ok`
  - `RC_LIB=0 RC_DOC=0`. All 4 available tier-3 apps (`prql`, `rapier`, `rune`, `nushell`) are now verified green on x86-64 Linux.
- Moved `tests/repro/x86_stmxcsr_ldmxcsr.rs` → `tests/asm/x86_mxcsr.rs` and wired it into `test.sh` (`t_asm`), following `9f97c568` (`stub_align.rs`).
- Added `harness/capstone.py` (ready-to-fire `ctime-v3` + `appbench-ext` sweep with `--per-input` for Windows, auto-`perf` on Linux, `--llvm-cache`, `--dry-run`, and markdown/JSON summary generation).
- **Tier-2 refresh on `big-vps` x86-64 Linux (`cca42808`, `--only-tier 2 --deps stock --jobs 4 --timeout 600`)**: **10/10 `ok`, 0 pliron-only** (`4,070` passing tests, `report-tier2.json` saved; `crossbeam-utils 221/0`, `crossbeam-epoch 93/0`, `crossbeam-deque 72/0`, `crossbeam-queue 42/0`, `crossbeam-channel 464/0`, `parking_lot 116/0`, `rayon-core 137/0`, `rayon 578/0`, `tokio 2330/1` matching stock, `toml 17/0`; `21m 28s` total wall).
