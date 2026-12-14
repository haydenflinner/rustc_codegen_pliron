# Proven Ecosystem & Platform Results

Verified `--release` test suites, flagship binaries/examples, self-hosting, WebAssembly, and Windows MSVC results for `rustc_codegen_pliron`. All runs use the pliron → Cranelift codegen backend with no LLVM (`-Zcodegen-backend=librustc_codegen_pliron.{so,dll} -Cpanic=unwind`).

Last verified on `main` (`4114ef32` for Linux & Windows 8-crate appbench + compiler gates; `d656ef98` for full 3-machine `parity.py` scorecard, rustc `1.101.0-nightly`).

---

## Three-Machine Release Scorecard (`d656ef98`, pliron / LLVM)

Parity card (`harness/parity.py`, weighted log scale: `100 + 50·log2(LLVM/pliron)`, `100` = LLVM parity, `< 1.0×` = pliron faster/smaller). Native kernel runtime on all three machines verified via 3-round interleaved A/B runs on the compiled `pliron-bench` binaries to eliminate E-core and frequency-scaling skew.

| Machine & Target | Overall | SPD (runtime) | CMP (`-O` compile) | Dev `-O0 -g` (`syn`) | MEM (peak RSS) | SIZ (code size) | STK (`regex-syntax` / `syn`) | COR |
|---|---|---|---|---|---|---|---|---|
| **macOS arm64** (`Apple M3 Max`, 14C / 36 GB, `aarch64-apple-darwin`) | **101** | **107** (`0.909×`: native **`0.916×`** · wasm **`0.902×`**) | **112** (**`0.843×`**; `syn` `1.00×`) | **`0.968×`** (`0.98s` vs `1.01s`) | **79** (`1.335×`) | **90** (`1.144×`; `syn` **`0.779×`**) | **100** (**`0.994×`** / **`0.781×`**) | **100** |
| **Windows x86-64 MSVC** (`Core i7-12700K`, 12C/20T / 32 GB, `x86_64-pc-windows-msvc`) | **101** | **101** (native **`0.981×`**) | **122** (**`0.735×`**; faster on all 5 inputs, `syn` `0.80×`) | **`0.951×`** (`1.72s` vs `1.81s`) | **78** (`1.358×`) | **90** (`1.143×`; `syn` **`0.728×`**) | **101** (**`0.992×`** / **`0.845×`**) | **100** (`154/154` gate) |
| **Linux x86-64** (`Core i7-7700`, 4C/8T / 62 GB, `x86_64-unknown-linux-gnu`) | **95** *(97 `parity.py`)* | **105** (`0.936×`: native `1.024×` interleaved / **`0.866×`** `parity.py` · wasm **`0.856×`**)* | **88** (`1.183×`*; `syn` **`0.997×`**) | **`0.859×`** (`2.64s` vs `3.07s`, TPDE default-on) | **72** (`1.473×`) | **87** (`1.196×`; `syn` **`0.844×`**) | **97** (`1.036×` / **`0.780×`**) | **100** (`156/156` gate) |

*\*Note: `big-vps` ran concurrently with standing `pliron-fuzz` and background builds (load average 10–15), adding wall-clock variance to Linux `SPD`/`CMP`; deterministic Linux `SIZ` (`1.241× → 1.196×`), `STK` (`1.087× → 1.036×` / `0.780×`), and 8-crate `.text` (`1.242× → 1.198×`) all improved cleanly.*

### Real-World 8-Crate Application Benchmark (`4114ef32`, Linux x86-64 & Windows x86-64 MSVC)

One Cargo workspace linking 8 widely used crates (`syn 2.x`, `serde_json 1.0.x`, `toml 0.8.x`, `regex 1.13.x`, `flate2 1.1.x` pure-Rust `miniz_oxide`, `sha2 0.10.x`, `tiny-skia 0.11/0.12`, `hashbrown 0.17.x`), compiled end-to-end with stock LLVM vs Pliron with bit-exact 8/8 output checksum verification. Includes per-function `#[target_feature]` ISA propagation, native 128-bit SIMD + default-on 256-bit AVX2 `%ymm` (`PLIRON_AVX2_YMM`), inline x86-64 SHA-NI (`sha256rnds2`/`sha256msg1`/`sha256msg2`), cross-block SLP & `f32x4 -> u16x8` clamped `packusdw` narrowing, `memwide` 16-byte vector swaps/copies, Win64 register-allocation preference ordering & register-only sibling calls, dense enum jump tables, `icmp_u8narrow` byte compares, `PLIRON_REPART_INLFREE`, `call_indirect` memory-operand folding, `lea+shl` struct-index scaling, guarded bare `bsf` (`ctz_nonzero`), x86-64 allocation-time & post-RA memory-operand spill folding, `TWOADDR` `mov+add/sub/shl -> lea`, rematerialization & SysV shrink-wrapping, and bottom-up hot-sorted `%rsp` spill layout:

#### Linux x86-64 (`big-vps`, Core i7-7700, hardware PMU via `perf_event_open`)
- **Dev clean build (`cargo build`, `-O0 -g`, TPDE default-on)**: **Pliron `0.980×` LLVM** (`16.52s` vs `16.85s`, faster than LLVM)
- **Release binary `.text`**: `5.06 MB` vs `4.16 MB` (`1.215×` LLVM; down from `6.20 MB` / `1.490×` baseline)

| Workload | Description | Baseline (`81102180`) | Prior (`d656ef98`) | Current (`4114ef32` Cycles) | Current (`4114ef32` Wall) | Insns | Parity |
|---|---|---:|---:|---:|---:|---:|---|
| **`sha256`** | Pure-Rust SHA-256 over 435 KB × 200 | 1.222× | 0.959× | **0.940×** *(6.0% faster)* | **0.940×** | 1.011× | exact |
| **`tiny_skia_2d`** | 512×512 anti-aliased Bezier fill + stroke × 150 | 4.360× | 1.181× | **0.949×** *(5.1% faster; 4.6× speedup!)* | **0.949×** | **0.977×** | exact |
| **`serde_json`** | Parse & re-serialize `syn.json` (~100 KB) × 120 | 1.188× | 1.199× | **0.994×** *(faster)* | **0.978×** | **1.000×** | exact |
| **`hashbrown_100k`** | 100k inserts + 100k lookups × 8 | 1.136× | 1.189× | **0.988×** *(faster)* | **0.994×** | 1.085× | exact |
| **`regex_search`** | 4 regexes over 435 KB `lower.rs` × 15 | 1.405× | 1.277× | **1.078×** | **1.086×** | 1.132× | exact |
| **`flate2_deflate`** | Pure-Rust DEFLATE compress + decompress 435 KB × 15 | 1.315× | 1.202× | **1.092×** | **1.080×** | 1.156× | exact |
| **`syn_parse`** | Parse all of `syn/src/*.rs` (~50 kLOC) × 4 | 1.064× | 1.283× | **1.134×** | **1.125×** | 1.176× | exact |
| **`toml_roundtrip`** | Parse & serialize `Cargo.lock` × 60 | 1.318× | 1.301× | **1.272×** | **1.277×** | 1.276× | exact |
| **Geomean (all 8 apps)** | **4 of 8 apps faster than LLVM** | 1.441× | 1.194× | **1.051×** | **1.049×** | **1.097×** | **8/8 exact** |

#### Windows x86-64 MSVC (`desktop-e1abthn`, Core i7-12700K Alder Lake, 10-trial interleaved A/B)
- Inline SHA-NI cut Alder Lake `sha256` from **`8.627×` → `1.005×`** (8.6× speedup); Win64 regalloc env ordering + SLP `f32x4 -> u16x8` `packusdw` narrowing cut `hashbrown_100k` to **`0.993×`** and `tiny_skia_2d` from **`1.456×` → `1.08×–1.11×`**.
- **8-app Windows geomean**: **`1.056×`** on `1c7dc6b9` (`hashbrown_100k` `0.993×`, `serde_json` `0.998×`, `sha256` `1.005×`, `syn_parse` `1.031×`, `regex_search` `1.077×`, `flate2_deflate` `1.099×`, `tiny_skia_2d` `1.110×`, `toml_roundtrip` `1.146×`), with `4114ef32` (`w8` x64 `packusdw`/`narrowand`/`memshift`/`ctz_nonzero`) shaving another `−0.5%` overall (`tiny_skia_2d` `−2.9%`, `serde_json` `−3.3%`, `flate2_deflate` `−0.8%`), 8/8 bit-exact.
- Also fixed two subtle correctness bugs exposed during the sprint: Win64 `CallConv::Tail` 256-bit wide-vector clobbers (`xmm6..15`, fixing Windows `simd_tf -O0` parity) and `pliron-ir-opt` `callgvn` speculation of throwing calls (fixing `ArrayVec` under `-Zcross-crate-inline-threshold=always`).

---

## Linux x86-64 (`x86_64-unknown-linux-gnu`, `--release`)

| Suite / Project | Result | Category / Notes |
|---|---|---|
| `harness/gate.py` (full compiler gate) | **156 / 156 passed** | Unit tests (incl. 238 `pliron-clif-opt`, 113 `pliron-ir-opt`, 30 `regalloc2`, plus x64 `ANYMEM`/`RELOADFOLD`/`TWOADDR`/`REMAT`/loop/SIMD integration suites), per-function `#[target_feature]` + SIMD parity (`simd_tf`), fuzz regressions (`fuzzreg`, `rafuzz`), PGO, cross-crate pliron-IR LTO, WASM smoke, poison & opt-in matrices (`PLIRON_TPDE` default-on at `-O0` on x86-64 ELF; `optin:o0std` exercises `PLIRON_TPDE=0` Fastalloc fallback) |
| Cross-crate pliron-IR fat LTO (`-Clto`) | **Verified (`tests/lto` + `regex 1.13.2`)** | Pre-iropt postcard IR (`LtoPayload` v2) merged across crates with internalization & BFS reachability pruning: inlines & constant-folds cross-crate loops to zero calls; merges 7-crate `regex 1.13.2` graph (7,042 fns, 1,197 dead fns + 545 globals pruned) cleanly |
| `-O0` dev-build speed (TPDE default-on on x86-64 ELF) | **0.859× LLVM on `syn -O0 -g` (`2.64s` vs `3.07s`); 99.66% coverage** | Single-pass x86-64 ELF `-O0` compiler ([`tpde.rs`](pliron-clif-lower/src/tpde.rs)) handles 0/1/2-leaf scalar pairs (`RAX:RDX`), `invoke` + `.gcc_except_table` LSDA, overflow intrinsics, and `-g` DWARF line tables + alloca vars: compiles **6,221/6,242 (99.66%)** of `syn -O0` (cutting Cranelift `*compile*` CPU to `69.9 ms`, −75× total backend CPU vs baseline), passes `regex-syntax` `cargo test --lib` (`147/147` in `4.19s` at `-O0 -g`) and `debuginfo` (`RUST_BACKTRACE=1`, `llvm-dwarfdump --verify`, `lldb`) |
| Stack frames (`harness/frames.py --input syn`) | **0.780× LLVM (`144,304 B` vs `184,912 B`)** | `sret`-GEP `memcpyopt` forwarding + `slotmerge` `sret` write-only & unwritten-padding marker preservation + bottom-up hot-sorted spill layout (`RA2_SLOTLIVE`) cut `syn` shared frames to `0.780×` LLVM (`0.781×` on macOS arm64, `0.845×` on Windows x86-64) |
| 25 Tier 1/2 ecosystem crates + `syn` | **7,278 passed, 0 pliron-only** | `harness/crates.py` corpus (`serde`, `regex`, `toml`, `rand`, `rayon`, `hashbrown`, `memchr`, `aho-corasick`, `flate2`, `zstd`, `brotli`, `pulldown-cmark`, `syn`, etc.) |
| `ripgrep` | **1,389 passed, 0 failed** | Full search tool + CLI test suite |
| `bevy` (`bevy_ecs`, `bevy_math`, full engine + `example "empty"`) | **1,023 + 84 passed, 0 pliron-only; `empty` EXIT=0** | 3 `bevy_ecs` `#[cfg(debug_assertions)]` `debug_assert!` tests do not panic under `--release`; full workspace compiles, links, and runs |
| `rune` (`--features workspace,fmt`) | **641 passed, 0 failed** | Embeddable dynamic language compiler + VM |
| `image` + `reference_images` | **568 passed, 0 pliron-only** | PNG/JPEG/TIFF/WebP/AVIF (`ravif`) decoders & encoders |
| `oxc` (`lexer`, `parser`, `codegen`, `semantic`, `minifier`) | **434 passed, 0 failed** | JS/TS compiler toolchain (`21 + 264 + 8 + 129 + 12`) |
| `axum` + 3 examples | **422 passed, 0 failed** | Async HTTP web framework (`tokio` + `tower` + `hyper`) |
| `hyper` | **328 passed, 0 failed** | HTTP/1 + HTTP/2 client & server |
| `rustls` (incl. `graviola`) | **298 passed, 0 failed** | TLS stack + inline-asm cryptography (`rsasm`) |
| `rusqlite` | **171 passed, 0 failed** | C FFI + SQLite bindings |
| `curve25519-dalek` + `ed25519-dalek` | **167 passed, 0 failed** | Constant-time elliptic-curve crypto + SIMD |
| `tiny-skia` | **218 passed, 0 failed** (`61` unit + `157` integration) | 2D CPU rasterizer (SSE2/SSSE3/AVX2 intrinsics, anchored RGBA `Stride4U8ToU16`) |
| `aho-corasick` + `memchr` | **163 + 142 passed, 0 failed** | SSE2/SSSE3/AVX2 Teddy & packedpair SIMD searchers |
| `prql` (`prqlc`) | **151 passed, 0 failed** | Relational query language compiler |
| `rapier` (`rapier2d` + `rapier3d`) | **64 + 81 passed, 0 failed** | 2D & 3D physics engine (CCD, broadphase, solvers) |
| `clap` | **81 passed, 0 pliron-only** | Derive & builder CLI parser |
| `nushell` (`nu-parser`, `nu-engine`, full `nu` binary w/ fat LTO) | **38 + 33 passed, 0 failed; `nu -c` ok** | Full shell built with fat LTO; pipeline smoke evaluated `[1 2 3 4 5] \| math sum \| print` → `15` |
| `uiua` | **27 passed, 0 failed** (1 ignored) | Array programming language compiler & interpreter (~200+ crate dependency graph) |
| `aes-gcm` + `chacha20poly1305` | **25 passed, 0 failed** | Authenticated encryption (AEAD) |
| `rustc` UI run-pass slice (`tests/ui_run_pass.py`) | **2,537 / 2,537** | 100% parity with stock rustc on directive-free run-pass tests |
| Wasmtime / `sightglass` | **16 / 16 passed** | Pliron-compiled Wasmtime + Cranelift running wasm benchmarks |
| CubeCL / Burn CPU JIT (`CUBECL_PLIRON_CLIF=1`) | **1,068 + 2,366 passed** | `cubecl-cpu` + `burn-backend-tests` (see [`docs/cubecl-burn.md`](docs/cubecl-burn.md)) |

---

## Self-Hosting (`x86_64-unknown-linux-gnu`)

| Target | Result | Notes |
|---|---|---|
| Stage-2 `rustc_codegen_pliron` (`--release`) | **Built & verified** | Stage-1 pliron compiles Stage-2 `librustc_codegen_pliron.so`; Stage-2 compiles `cranelift-codegen` + `pliron` + `pliron-clif-opt --release` and passes **226/226** `pliron-clif-opt` unit tests on default 2 MB threads (no `RUST_MIN_STACK`; giant-fn `slotmerge` cuts `constructor_simplify` fixed frame from ~448 KB to 153.7 KB) |
| Stage-2 determinism & core tests | **Byte-identical `.o` + 24/24 `./test.sh`** | Exact object-file match on `tests/{licm,unwindstd,asm}` |
| Stage-2 full `rustc` (`selfhost/verify.sh --stage2-only`) | **21,710 UI tests passed** | Builds `core` and `std`; only 6 deep-recursion stack-overflow diffs vs stage1 |

---

## WebAssembly (`wasm32-wasip1`, `--release`, `PLIRON_WASM_AUDIT=panic`)

Compiled via `pliron` → Cranelift → `waffle`, linked with pure-Rust `tools/pliron-wasm-ld` + `tools/pliron-wasi-libc` (no LLVM `wasm-ld`), executed in `wasmtime`:

| Suite / Crate | Result | Notes |
|---|---|---|
| `tests/wasm/run.sh` | **5 / 5 legs passed** | `core`, `std`, `wasm32-unknown-unknown`, `wasm32-wasip1`, emulated `panic=unwind` |
| `pulldown-cmark` (`cgu=1`) | **1,447 passed, 0 failed** | Full CommonMark + GFM spec suite |
| `serde_json` | **146 passed, 0 pliron-only** | JSON serializer/deserializer |
| `regex` (`--test integration`) | **64 passed, 0 failed** | NFA/DFA regex engines |
| **Total real ecosystem WASM tests** | **1,657 passed, 0 pliron-only** | Audited with `PLIRON_WASM_AUDIT=panic` |

---

## Windows x86-64 MSVC (`x86_64-pc-windows-msvc`, native SEH default-on)

| Suite / Project | Result | Notes |
|---|---|---|
| `harness/gate.py` (default native SEH) | **154 / 154 passed** | All unit, `simd_tf`, SEH unwind, `slotpromlt`, `waffle`, `xcgulink`, `repart`, `fuzzreg`, `rafuzz`, PGO, poison & opt-in jobs pass (`PLIRON_SEH=0` opt-out for emulated EH) |
| `ripgrep` (`--release`) | **1,360 passed, 0 failed** | Full Windows test suite |
| `hashbrown` (`0.17.1`, `--release`) | **387 passed, 0 failed** | SIMD SwissTable + SEH unwinding |
| `burn` (`core`/`tensor`/`ndarray`/`nn`, `--release`) | **168 passed, 0 failed** | Deep-learning tensor stack |
| `rayon` (`1.12.0`, `--release`) | **100% passed** | Work-stealing parallelism + panic propagation |
| `makepad-studio.exe` | **Built cleanly** | Full native GUI IDE binary |
| Core crates (`harness/crates.py` Windows slice) | **12 crates passed** | Including SEH `catch_unwind` & `Drop` cleanup |
