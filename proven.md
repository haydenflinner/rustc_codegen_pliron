# Proven Ecosystem & Platform Results

Verified `--release` test suites, flagship binaries/examples, self-hosting, WebAssembly, and Windows MSVC results for `rustc_codegen_pliron`. All runs use the pliron → Cranelift codegen backend with no LLVM (`-Zcodegen-backend=librustc_codegen_pliron.{so,dll} -Cpanic=unwind`).

Last verified on `main` (rustc `1.101.0-nightly`).

---

## Linux x86-64 (`x86_64-unknown-linux-gnu`, `--release`)

| Suite / Project | Result | Category / Notes |
|---|---|---|
| `harness/gate.py` (full compiler gate) | **153 / 153 passed** | Unit tests, fuzz regressions (`fuzzreg`, `rafuzz`), PGO, cross-crate pliron-IR LTO, WASM smoke, poison & opt-in matrices (`PLIRON_TPDE` default-on at `-O0` on x86-64 ELF; `optin:o0std` exercises `PLIRON_TPDE=0` Fastalloc fallback) |
| Cross-crate pliron-IR fat LTO (`-Clto`) | **Verified (`tests/lto` + `regex 1.13.2`)** | Pre-iropt postcard IR (`LtoPayload` v2) merged across crates with internalization & BFS reachability pruning: inlines & constant-folds cross-crate loops to zero calls; merges 7-crate `regex 1.13.2` graph (7,042 fns, 1,197 dead fns + 545 globals pruned) cleanly |
| `-O0` dev-build speed (TPDE default-on on x86-64 ELF) | **0.909× LLVM on `syn -O0 -g` (`2.12s` vs `2.34s`); 99.66% coverage** | Single-pass x86-64 ELF `-O0` compiler ([`tpde.rs`](pliron-clif-lower/src/tpde.rs)) handles 0/1/2-leaf scalar pairs (`RAX:RDX`), `invoke` + `.gcc_except_table` LSDA, overflow intrinsics, and `-g` DWARF line tables + alloca vars: compiles **6,221/6,242 (99.66%)** of `syn -O0` (cutting Cranelift `*compile*` CPU to `69.9 ms`, −75× total backend CPU vs baseline), passes `regex-syntax` `cargo test --lib` (`147/147` in `4.19s` at `-O0 -g`) and `debuginfo` (`RUST_BACKTRACE=1`, `llvm-dwarfdump --verify`, `lldb`) |
| Stack frames (`harness/frames.py --input syn`) | **0.796× LLVM (`146,616 B` vs `184,280 B`)** | `sret`-GEP `memcpyopt` forwarding + `slotmerge` `sret` write-only & unwritten-padding marker preservation cut `trailer_helper` −576 B (`1,624 -> 1,048 B`), `parse_expr` −144 B (`1,464 -> 1,320 B`), and `GenericParam::clone` (`664 B -> <50 B`) |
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
| `tiny-skia` | **157 passed, 0 failed** | 2D CPU rasterizer (SSE2/SSSE3/AVX2 intrinsics) |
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
| `harness/gate.py` (default native SEH) | **153 / 153 passed** | All unit, SEH unwind, `slotpromlt`, `waffle`, `xcgulink`, `repart`, `fuzzreg`, `rafuzz`, PGO, poison & opt-in jobs pass (`PLIRON_SEH=0` opt-out for emulated EH) |
| `ripgrep` (`--release`) | **1,360 passed, 0 failed** | Full Windows test suite |
| `hashbrown` (`0.17.1`, `--release`) | **387 passed, 0 failed** | SIMD SwissTable + SEH unwinding |
| `burn` (`core`/`tensor`/`ndarray`/`nn`, `--release`) | **168 passed, 0 failed** | Deep-learning tensor stack |
| `rayon` (`1.12.0`, `--release`) | **100% passed** | Work-stealing parallelism + panic propagation |
| `makepad-studio.exe` | **Built cleanly** | Full native GUI IDE binary |
| Core crates (`harness/crates.py` Windows slice) | **12 crates passed** | Including SEH `catch_unwind` & `Drop` cleanup |
