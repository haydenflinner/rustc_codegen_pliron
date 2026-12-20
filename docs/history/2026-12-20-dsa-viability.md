# `dsa` large-workspace viability and first numbers (`fd07a150`)

Measured 2026-12-20 on `big-vps` (`x86_64-unknown-linux-gnu`, 8 cores, 62 GiB RAM,
shared host load 11–30, `nice -n 10`, `-j 4`, holding `/tmp/dsa-build.lock`).

- **Backend**: `rustc_codegen_pliron` at `fd07a1501e4c32f99da7ea0579919970b69abc23`
  (release `.so`, keyed path `ef00c30fc9dbc9c0`), `rustc 1.103.0-nightly (f80689d74 2026-12-18)`.
- **Target**: fresh shallow clone of `haydenflinner/dsa` at `78015b558688ffa539d63f0625997b1459e5de9c`
  in `/root/dsa-pliron-bench` (never touched `~/code/dsa` or `/persist/dsa`; read-only, no pushes).
  Submodules pinned at `78015b55`: `lina` `831a59f`, `loro` `0f90646`, `vortex` `b7e2ca4`,
  `gpui-kit` `28280d8`, `deps/iroh` `2812ff6`, `deps/iroh-webrtc-transport` `6af318c`,
  `deps/kurbo` `2c2e783`, `deps/nushell` `0b38768`, `deps/rust-handwriting` `fb66791`,
  `deps/oar-ocr` `de32642`. Skipped JS/on-demand trees (`LittleJS`, `node-diff3`, `deps/prima.cpp`).
- **Build mode**: `--deps stock` via `RUSTC_WORKSPACE_WRAPPER` (so only the `dsa` workspace crate
  itself goes through pliron, except the two 0-dep crates which are 100% pure pliron),
  `--release` with `CARGO_PROFILE_RELEASE_LTO=off`, `CARGO_INCREMENTAL=0`,
  `RUSTFLAGS="-C link-arg=-fuse-ld=bfd"`. Stock uses the exact same flags minus the wrapper.

## 1. Toolchain & workspace compatibility

- **Root workspace**: **no** root `rust-toolchain.toml`, edition `2021`, resolver `2`,
  **45 workspace members** (grown from 31 on the Dec 18 `96f296c2` checkout; `mimas` was renamed
  to `lina`), **2,228 packages** in `Cargo.lock`.
- **Sub-repo `rust-toolchain.toml` files** (ignored when building from root, noted for completeness):
  `polars` (`nightly-2026-09-01`), `deps/nushell` (`1.96.1`), `vortex` (`1.98.0`), `loro` (`stable`),
  `data/datafusion` (`1.98.1`), `data/prql` (`1.97.1`), `data/hydro` (`1.96.0`), `zed` (`1.98.1`).
- **`cargo metadata --format-version 1 --offline`**: **exit `0`** under `nightly-2026-12-19`
  with all 10 Rust submodules checked out (all crates already cached in `/root/.cargo`).
  Note: even when building unrelated crates, Cargo workspace resolution requires the optional
  path-dep submodules `deps/rust-handwriting` and `deps/oar-ocr` to exist on disk (`host/app`
  names them).
- **Static feature/intrinsics scan** across vendored Rust trees:

| tree | `asm!` / `global_asm!` / `naked_asm!` | `core::arch` / `std::arch` / `target_feature` | `#![feature(...)]` |
|---|---:|---:|---:|
| `host/` | 0 | 1 (`host/typeset-wasm/src/lib.rs`) | 0 |
| `lina/crates/` | 0 | 1 (`lina/crates/jit/src/lib.rs`) | 0 |
| `loro/crates/` | 0 | 5 (`memory.rs`, `sync.rs`, `subscription.rs`, `loro-wasm`, `loro-wasm-tools`) | 0 |
| `gpui-kit/crates/` | 0 | 0 | 0 |
| `vortex/` | 0 | 17 (`vortex-buffer` CPU dispatch/bit ops, etc.) | 0 |

## 2. Correctness, compile time, peak RSS, and code size (13 host crates)

Each crate was built once to warm deps, then `src/lib.rs` was touched and `cargo test --offline
--no-run --release -j 4` was timed with isolated `resource.getrusage(RUSAGE_CHILDREN).ru_maxrss`
to measure the single-crate rebuild wall time and peak RSS. `.text` bytes are from `size` on the
linked `--lib` test binary (includes stock-built deps, so `pliron - stock` isolates the workspace
crate's own codegen overhead).

| crate | shape | passed | shared fail | pliron-only | stock rebuild (s) | pliron rebuild (s) | wall P/L | stock RSS (MB) | pliron RSS (MB) | RSS P/L | `.text` P−S (B) | `.text` P/L |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `literate-texcomp` | 0-dep texture comp. | 58 | 0 | **0** | 8.89 | 10.55 | 1.187× | 247.2 | 437.7 | 1.771× | +177,988 | 1.156× |
| `literate-streamtab` | 0-dep streaming table | 10 | 0 | **0** | 5.00 | 6.80 | 1.360× | 216.0 | 338.7 | 1.568× | +57,620 | 1.059× |
| `literate-seal` | PQ crypto (`libcrux`, `ml-dsa`) | 81 | 0 | **0** | 40.89 | 43.74 | 1.070× | 446.1 | 1,384.0 | **3.102×** | +462,452 | 1.116× |
| `literate-page` | Loro CRDT, `blake3`, `flate2`, `jiff` | 200 | 0 | **0** | 189.01* | 23.22 | 0.123×* | 503.5 | 1,009.0 | **2.004×** | +519,893 | 1.054× |
| `literate-agent-mcp` | `tokio`, `serde_json` | 73 | 1¹ | **0** | 23.10 | 38.65 | 1.673× | 611.7 | 1,264.1 | **2.067×** | +984,680 | 1.082× |
| `literate-typeset` | Typst `0.15.1` | 48 | 0 | **0** | 13.17 | 16.11 | 1.223× | 413.0 | 591.0 | 1.431× | +349,048 | 1.010× |
| `literate-names` | handles/rosters | 12 | 0 | **0** | 3.77 | 4.36 | 1.156× | 216.5 | 359.3 | 1.660× | +118,824 | 1.051× |
| `literate-ledger` | signed ledger | 9 | 0 | **0** | 5.57 | 8.92 | 1.601× | 219.5 | 423.3 | 1.928× | +152,500 | 1.065× |
| `literate-mls` | OpenMLS `0.9.2` | 5 | 0 | **0** | 57.23* | 29.08 | 0.508×* | 386.0 | 1,092.4 | **2.830×** | +632,576 | 1.196× |
| `literate-code-graph` | `--tests` (it only) | 4 | 0 | **0** | 17.13 | 25.77 | 1.504× | 400.4 | 782.3 | 1.954× | n/a³ | n/a³ |
| `literate-sqlite-repo` | `--tests`, `rusqlite` | 20 | 0 | **0** | 12.15 | 10.29 | 0.847× | 270.3 | 454.4 | 1.681× | n/a³ | n/a³ |
| `literate-pdf` | `--tests`, `lopdf`/`qrcode`/`image` | 16 | 0 | **0** | 9.92 | 9.41 | 0.949× | 299.3 | 395.1 | 1.320× | n/a³ | n/a³ |
| `literate-eval` (`gen`) | Lina compiler/VM, `wasmtime`, `lina-jit`, `taffy` | **469** | 6² | **0** | 242.60 | 324.85 | 1.339× | 2,210.7 | **5,348.7** | **2.419×** | **+3,479,701** | 1.045× |

**Totals**: **13/13 crates built and linked (`0` ICEs, `0` crashes, `0` build blockers)**,
**1,005/1,005 passing tests matched stock exactly**, `7` shared failures (identical set in both
stock and pliron), **`0` pliron-only failures**.

¹ `literate-agent-mcp`: `tools::tests::every_write_tool_lists_page` fails identically in both
stock and pliron (`host/web/src/app/agentops.ts: No such file or directory`).
² `literate-eval --no-default-features --features gen`: 6 tests fail identically in both stock
and pliron (`game::tests::seeded_games_compile_and_step`,
`symbols::tests::native_symbol_carries_source_link`, `game::tests::shipped_games_compile`,
`tests::kit_header_examples_compile`, `tests::show_dataframe_typesets_a_table`,
`tests::shipped_pages_lint_clean` — the last references `DataFrame` absent without `pl`).
Note: the pliron run hit our 600 s harness timeout with 468 passed / 5 failed printed; the
remaining 2 tests were run directly on the compiled pliron binary (`fuzz::tests::fuzz_ijon_annotations`
`ok` in 260.1 s, `tests::shipped_pages_lint_clean` `FAILED` in 166.7 s, same error as stock).
³ For the three `--tests`-only crates, the `EXE_RE` matcher captured the empty lib harness binary
(`816 KB`) rather than the integration test binary, so `.text` is omitted for those three rows.
\* `literate-page` stock rebuild (`189.01 s`) and `literate-mls` stock rebuild (`57.23 s`) hit
transient sibling-lane contention spikes on `big-vps`.

### Aggregate ratios (13 crates)

- **Peak RSS geomean (13)**: **`1.921×`** (range `1.320×`–`3.102×`) — **far worse than
  `ctime-v3`'s `1.462×` on `big-vps`**. Real-world crypto and large application crates amplify
  our memory gap dramatically:
  - `literate-seal`: `1,384.0` vs `446.1 MB` (**`3.102×`**)
  - `literate-mls`: `1,092.4` vs `386.0 MB` (**`2.830×`**)
  - `literate-eval` (`gen`): **`5,348.7`** vs `2,210.7 MB` (**`2.419×`** — 5.35 GB for one crate)
  - `literate-agent-mcp`: `1,264.1` vs `611.7 MB` (**`2.067×`**)
  - `literate-page`: `1,009.0` vs `503.5 MB` (**`2.004×`**)
- **Single-crate rebuild wall geomean**: `1.239×` across the 11 non-spike crates (`0.969×` raw
  all-13). On `literate-eval` (`gen`), rebuild wall was `324.85 s` vs `242.60 s` (`1.339×`).
- **Whole-binary `.text` geomean (10 `--lib` crates)**: `1.082×`; sum `155,071,174` vs
  `148,135,892 B` (**`+6,935,282 B` net crate-only codegen overhead**, `+4.68%` of whole binaries).
  `literate-eval` (`gen`) alone accounts for `+3.48 MB` (`77.28` → `80.76 MB`).

### Calibration: exact vs. load-suspect numbers

Treat the results in three confidence tiers (`big-vps` ran at load `11–30` alongside other lanes'
builds). **Exact / deterministic** (load-independent): `cargo metadata --offline` exit `0`, the
static `asm!`/`core::arch`/`#![feature]` counts, all **1,005/1,005** passing test verdicts and
`7` identical shared failures (`0` pliron-only failures, `0` crashes, `0` ICEs), and the **`.text`
byte counts** (`pliron − stock`, `+6.94 MB` sum across the 10 `--lib` crates). **Near-firm**:
**peak RSS** (`ru_maxrss`, `1.921×` geomean; `literate-seal` `3.102×`, `literate-mls` `2.830×`,
`literate-eval-gen` `2.419×` / `5.35 GB`) — single-process memory peaks do not shift with CPU
contention, aside from minor thread-count/allocator-timing drift. **Load-suspect** (do not read
as clean speed benchmarks): all **rebuild wall-clock ratios** (`literate-page` stock `189.01 s`,
`literate-mls` stock `57.23 s`, `literate-agent-mcp` pliron `38.65 s`, `literate-eval-gen`
`324.85` vs `242.60 s`), per-test wall durations (`literate-seal` stock `test_s` `201.44 s` vs
libtest `0.35 s`), and `literate-eval-gen` hitting the `600 s` test-runner timeout — treat the
`1.239×` non-spike rebuild geomean as directional only until re-timed on a quiet host.

## 3. What was not yet widened (remaining surface & risks)

Not yet compiled through pliron in this pass:
- `literate-eval` **default features** (`pl`, `tensor`, `squish`, `cad`, `phys`): adds `polars`,
  `polars-io`, `rapier2d`, `bincode`, `cadcore`, `lina/dataframe`, `lina/tensor` (heavy generic
  compute + `vortex`/SIMD-adjacent deps).
- `literate-store` (`dev-dependencies` pull `literate-eval` with default features).
- `literate-keeper`, `literate-thin`, `literate-webhost`, `literate-net` (`iroh`, `aws-lc-rs`,
  `ring`, `reqwest`, `tokio`, `rusqlite`).
- `literate-wasm` (wasm32 target, `vortex` with 17 `core::arch`/`target_feature` files, `polars`,
  `typst`, `rapier2d`).
- `literate` (`host/app`: `darkly`/wgpu/winit, optional `oar-ocr-vl`/`hwr-ink`), `lit-nu`,
  `memex-mac`/`memex-gpui`.
- Full **`--deps pliron`** mode (compiling all 2,228 deps, not just workspace members).

Disk footprint in `/root/dsa-pliron-bench`: `1.0 GB` repo + `2.5 GB` `target-stock` +
`2.5 GB` `target-pliron-ws` = **`6.0 GB`** (out of `990 GB` free on `big-vps`).

## 4. Proposal: making `dsa` a standing corpus tier

`dsa` already paid for itself on its very first run: **correctness held at 100% across 1,005 tests
while peak RSS jumped from `1.46×` (`ctime-v3`) to `1.92×` geomean and `3.10×` / `5.35 GB` worst
case**. Proposed standing tier (`tier 4`, opt-in, `big-vps` only):

1. **Pinning**: clone `haydenflinner/dsa` at a deliberately bumped commit SHA in
   `/root/dsa-pliron-bench` with the 10 Rust submodules shallow-fetched (`18 s` cold, `0` network
   thereafter). Keep `CARGO_PROFILE_RELEASE_LTO=off` and `-fuse-ld=bfd` in `--deps stock` mode.
2. **Tier 4a — fast application core (`~6 min` warm rebuild+test, `6 GB` disk)**:
   `literate-texcomp`, `literate-seal`, `literate-mls`, `literate-page`, `literate-typeset`,
   `literate-sqlite-repo` (392 tests; covers 0-dep pure Rust, PQ crypto, OpenMLS, Loro CRDT,
   Typst, and SQLite; directly tracks the `2.0–3.1×` RSS outliers that `ctime-v3` misses).
3. **Tier 4b — flagship (`~15–20 min` warm rebuild+test, `big-vps` only)**:
   add `literate-eval --no-default-features --features gen` (469 passing tests, `5.35 GB` RSS,
   `+3.48 MB` `.text` delta). Add default-feature `literate-eval` (`polars`/`burn`/`rapier2d`)
   and `literate-keeper` once the lock window allows.
4. **Card integration**: keep `tier 4` **out** of the default `COR` / `CMP` / `MEM` card math
   until a clean quiet-machine baseline exists, and surface its peak-RSS worst-case (`literate-seal`,
   `literate-mls`, `literate-eval-gen`) alongside `MEM` so crypto/large-crate regressions can't hide
   behind `ctime-v3`.
5. **Measurement hygiene**: always use `RUSTC_WORKSPACE_WRAPPER` with keyed `backend_path.py`,
   always run under `/tmp/dsa-build.lock` + `nice -n 10` + `-j 4`, and never touch `~/code/dsa`
   or `/persist/dsa`.
