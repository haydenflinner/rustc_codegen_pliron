# 2026-12-19 (Round 20) — `instcombine::safe_leaf` fix recovers `flate2_deflate` `+14.4%` (`x64` 8-app `0.989x` ins / `0.967x` cyc), final macOS `parity.py` board (`100`)

## 1. Root cause & bisect of `flate2_deflate` `+14.4%`

- Checked `origin/carbon/flate2-regex-x64` first (`00fc10dc`): only 2 commits ahead of `main` (opt-in `PLIRON_EQTREE_WIDE` and `toml_roundtrip` doc) — no fix there.
- Exact `big-vps` binary search across the 35 code commits in `4dd244b1..7eda90ef`:
  - `GOOD 4dd244b1`: `1,318,038,134` insns (`0x1ee0`)
  - `GOOD dc9f550f`: `1,318,038,117` insns (`0x1ee0`)
  - `GOOD 27961102`: `1,318,074,540` insns (`0x1ee0`)
  - **`BAD  c4b1f9cb`**: `1,507,830,404` insns (`0x1f28`) — `cfg: default PLIRON_CONSTINTER on`
  - (Round 19's `PLIRON_CONSTINTER=0` probe had silently failed to rebuild `miniz_oxide` because two versions exist in `Cargo.lock` and stderr was redirected.)
- Clean `PLIRON_CONSTINTER=0` vs `1` comparison on `7eda90ef` confirmed:
  - `CI=0`: `cyc=880M`, `ins=1,318,073,012`, `compress_inner=0x1ee0`, `egraph` (step 66) emitted **`31` `load.i16` / `12` `uload8`**.
  - `CI=1`: `cyc=931M`, `ins=1,507,831,958`, `compress_inner=0x1f28`, `egraph` (step 66) emitted **`28` `load.i16` / `18` `uload8` / `+3` `ishl` / `+3` `bor`** — the hot `movzbl; shl $8; or` sequence accounted for `10.9%` of all `flate2_deflate` samples!
- **Exact bug (`pliron-ir-opt/src/instcombine.rs:1202`, `safe_leaf`)**:
  ```rust
  // Before (buggy):
  if !seen.insert(a) || seen.len() > 256 {
      return false;
  }
  // After (fixed, e5d6bd47):
  if !seen.insert(a) {
      continue;
  }
  if seen.len() > 256 {
      return false;
  }
  ```
  Under `PLIRON_CONSTINTER=1`, `add(sub(x, c), c)` shares the exact same constant `Value` `c`. `safe_leaf`'s DFS popped `c` from the outer `add` (inserting `c` into `seen`), popped `sub(x, c)` pushing `[x, c]`, popped `c` again, and **returned `false` instead of `continue`**, aborting the DFS before reaching `x`! That dropped 3 `(v - 1) + 1 → v` folds in `compress_inner` (`instcombine` operand folds `28 → 25`), leaving duplicated `iadd`s between `uload8(p - 1)` and `uload8(p)` that prevented `egraph` from merging them into `load.i16`.
  - Audited all other `!seen.insert(...) ||` sites in `pliron-ir-opt/`, `pliron-clif-opt/`, `pliron-clif-lower/`, and `src/` — `instcombine.rs:1202` was the only `return false;` bug.
  - **Regression test**: added `instcombine::tests::safe_leaf_handles_shared_operand` — verified **failing** (`left: 0, right: 1`) without the fix and **passing** with it.
  - **`PLIRON_CONSTINTER=1` stays ON**, keeping all of its `-57.3 MiB` `syn` / `-24.0 MiB` `regex-syntax` / `-23.3 MiB` `regex-wasm` MEM and CMP wins.

## 2. Verification of fix (`e5d6bd47`)

- **Local unit tests**: `cargo test -p pliron-ir-opt` green (incl. `safe_leaf_handles_shared_operand`).
- **Full native gate**: `PLIRON_PROFILE=release python3 harness/gate.py` — **159/159 green in 759.8 s**.
- **`big-vps` x86-64 8-app PMU check (`nice -n 10`, load `4.02 → 5.22`, 8/8 checksums match)**:
  - `compress_inner`: `0x1f28` → **`0x1ee0`** (exact match to Dec 16 `def`).
  - `.text`: `4,806,110 B` → **`4,806,078 B`** (`-14,962 B` vs Dec 16 `def` `4,821,040 B`; LLVM `4,162,689 B`).

  | Workload | Cyc `fix/L` | Ins `fix/L` | Ins `fix/def` | IPC `L/fix` | BrMiss | L1iMiss | Wall `fix/L` |
  |---|---:|---:|---:|---:|---:|---:|---:|
  | `syn_parse` | `0.992x` | `0.991x` | `0.997x` | `2.07/2.07` | `0.932x` | `1.540x` | `0.997x` |
  | `serde_json` | `0.965x` | `0.981x` | `1.000x` | `2.40/2.44` | `0.982x` | `1.443x` | `0.977x` |
  | `toml_roundtrip` | `1.045x` | `1.055x` | `1.000x` | `2.30/2.32` | `0.999x` | `2.760x` | `1.057x` |
  | `regex_search` | `1.022x` | `1.032x` | `1.000x` | `2.75/2.77` | `1.003x` | `1.167x` | `1.021x` |
  | **`flate2_deflate`** | **`1.026x`** (was `1.101x`) | **`0.994x`** (was `1.138x`) | **`0.999x`** (was `1.144x`) | `1.56/1.51` | `1.020x` | `1.492x` | **`1.012x`** (was `1.108x`) |
  | `sha256` | `0.970x` | `1.006x` | `1.000x` | `3.34/3.47` | `1.080x` | `1.421x` | `0.979x` |
  | `tiny_skia_2d` | `0.884x` | `0.901x` | `1.009x` | `2.46/2.51` | `0.927x` | `1.136x` | `0.884x` |
  | `hashbrown_100k` | `0.851x` | `0.961x` | `1.005x` | `1.47/1.66` | `0.578x` | `0.985x` | `0.848x` |
  | **GEOMEAN** | **`0.967x`** | **`0.989x`** | **`1.001x`** | — | — | — | **`0.970x`** |

  All 3 headline x86-64 appbench metrics now beat LLVM (**cycles `-3.3%`, instructions `-1.1%`, wall `-3.0%`**).

## 3. Final macOS `parity.py` board (`e5d6bd47`, `aarch64-apple-darwin`, `ctime-v2`)

Overall: **`100`** (`99.91` exact weighted score, worst: `MEM 87 / 1.200x`).

| category | weight | pliron/LLVM | rating | notes |
|---|---|---|---|---|
| SPD runtime speed | 30 | **`0.902`** | **`107`** | native `0.883` (19 kernels) · wasm `0.922` (16 kernels, single-layout) |
| CMP compile time | 15 | `1.026` | **`98`** | `ctime-v2` 8 inputs (`v1`: **`0.975`**) |
| MEM compile memory | 10 | `1.200` | **`87`** | `ctime-v2` 8 inputs (`v1`: **`1.185`**, `syn 1.007x`, `gimli 1.030x`) |
| SIZ code size | 10 | `1.148` | **`90`** | `ctime-v2` `1.149` (`v1`: **`1.125`**) + `wasmbench.wasm` `110,958 / 97,403 B` (`1.139x`) |
| STK stack frames | 15 | `0.975` | **`102`** | `regex-syntax`, 339 shared fns (`48,096 / 49,312 B`) |
| COR correctness | 20 | `1.000` | **`100`** | fresh 20/20 `crates.py --tier 1` (`7eda90ef`, `1 h old`) |

| input | CMP | MEM | SIZ |
|---|---:|---:|---:|
| `kernels` | `1.098` (`324/295ms`) | `1.223` (`182.2/149.0M`) | `1.285` (`37,596/29,260B`) |
| `kernels-wasm` | `0.845` (`308/365ms`) | `1.184` (`153.1/129.3M`) | `1.196` (`32,082/26,827B`) |
| `regex-syntax` | `1.034` (`1064/1029ms`) | `1.336` (`384.7/287.9M`) | `1.236` (`277,936/224,792B`) |
| `regex-wasm` | `0.824` (`1517/1840ms`) | `1.200` (`304.7/253.8M`) | `1.162` (`241,662/207,914B`) |
| `syn` | `1.116` (`2553/2287ms`) | **`1.007`** (`607.5/603.0M`) | **`0.815`** (`819,400/1,005,456B`) |
| `aho-corasick` | **`0.997`** (`711/714ms`) | `1.321` (`340.2/257.5M`) | `1.291` (`169,400/131,220B`) |
| `regex-automata` | `1.369` (`2870/2097ms`) | `1.347` (`720.9/535.3M`) | `1.454` (`745,676/512,956B`, `-64 B`) |
| `gimli` | `1.017` (`1128/1109ms`) | **`1.030`** (`342.0/332.0M`) | **`0.901`** (`54,412/60,396B`) |
| **`v2` geomean** | `1.026` | `1.200` | `1.149` |
| **`v1` geomean** | **`0.975`** | `1.185` | `1.125` |

## 4. Remaining open items (unchanged from Round 19, minus `flate2_deflate`)

- `flate2_deflate` regression is **closed and fixed** (`e5d6bd47`).
- Carbon-lane handoff: `regex-automata` `PikeVM::search_imp` spill/move density (`65.9%` of the 803-fn gap, `vendor/regalloc2`).
- Linux x64 `MEM` (`1.477x` `v2`): single-arena 10 s `dirty_decay_ms` retention inside rustc's statically linked unprefixed `tikv_jemalloc_sys`.
- Optional future refresh: `crates.py --tier 2` / `--tier 3` and Windows x86-64 (last measured 2026-11-29).
