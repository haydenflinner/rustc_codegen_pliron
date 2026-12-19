# rustc_codegen_pliron

An out-of-tree `rustc` codegen backend with no LLVM:

```
rustc MIR → rustc_codegen_ssa → pliron LLVM dialect → Cranelift → cranelift-object (+ rsasm for asm) → system linker / wild
                                                             └→ waffle → wasm (+ tools/pliron-wasm-ld)
```

[pliron](https://github.com/vaivaswatha/pliron) is vendored in `vendor/` with its LLVM (`llvm-sys`) features disabled.
`pliron-clif-lower/src/lower.rs` lowers the pliron LLVM dialect to Cranelift IR (with a default-on single-pass `-O0` backend in `tpde.rs` on x86-64 ELF).
Optimizations live in `pliron-ir-opt/` (inlining, SROA, `memcpyopt`, IPO summaries, cross-crate IR LTO, ...) and `pliron-clif-opt/` (`pipeline.rs::DEFAULT`).

**Status at a glance: ready to try on your Rust application.**
- **Platforms:** macOS `aarch64-apple-darwin`, Linux `x86_64-unknown-linux-gnu`, Windows `x86_64-pc-windows-msvc` (native SEH unwinding default-on, plus MSVC-free linking — see [`docs/platforms.md`](docs/platforms.md)), and `wasm32-{unknown-unknown,wasip1}` (pure-Rust `tools/pliron-wasm-ld` + `tools/pliron-wasi-libc`, no LLVM `wasm-ld`).
- **Speed:** Faster than LLVM on `-O0 -g` dev builds (`0.86×` on Linux x86-64 via TPDE, `0.95×` Windows, `0.97×` macOS) and native/wasm micro-kernels (`0.91–0.98×`). Across 8 real-world crates (`syn`, `serde_json`, `toml`, `regex`, `flate2`, `sha256`, `tiny-skia`, `hashbrown`, 8/8 bit-exact), runtime geomean is **`1.049×` LLVM on Linux x86-64** (`1.051×` cycles; `sha256`, `tiny_skia_2d`, `serde_json`, and `hashbrown_100k` beat LLVM) and **`~1.05×` on Windows x86-64**.
- **Correctness & ecosystem:** 2,537/2,537 rustc UI run-pass parity, green compiler gates on Linux and Windows, Stage-2 self-hosting (`21,710` rustc UI tests), and verified `--release` builds/tests on `ripgrep`, `bevy`, `nushell`, `oxc`, `hyper`, `axum`, `rustls`, `image`, `tiny-skia`, `burn`, `wasmtime`, `makepad-studio`, and `uiua`.
- **Current caveats:** Pinned to the nightly in `rust-toolchain.toml` (building the backend requires `rustc-dev`); release `.text` is ~15–21% larger than LLVM; peak compiler RAM is ~1.3–1.4× LLVM; cross-crate fat LTO is ELF/Mach-O only (no cross-crate ThinLTO yet); debug info (`-g`) is DWARF on ELF/Mach-O only (MSVC PDB not yet); `rustc` itself as wasm is not done yet. `nightly-2026-12-19` rebase notes: `codegen_const` is a no-op (matching `rustc_codegen_gcc`; never called by `rustc_codegen_ssa`, only used by `rustc_codegen_llvm` for debuginfo of scalar `<=64`-bit const items without provenance, so const eval is unaffected); `type_x87_f80` panics only for unstable `LangItem::X87F80` / `X87F80Raw` (80-bit x87 `long double` on x86/x86-64 C ABI, never standard `f16`/`f32`/`f64`/`f128`); `ArgExtension::with_assumption` is ignored (unchanged from `nightly-2026-10-22`, affecting only `extern "C"` callees receiving sub-32-bit int/bool arguments from pre-fix older Clang on x86/x86-64).

**Proven ecosystem & benchmark results: [`proven.md`](proven.md)**
**Detailed parity tracker: [`docs/PARITY.md`](docs/PARITY.md)**
**Working on the code: [`AGENTS.md`](AGENTS.md)**

## Try It on Your Application

Build the backend once (uses the nightly pinned in `rust-toolchain.toml`, with `rustc-dev`):

```sh
cargo build --release
```

Then build or test any Cargo project with it (`.so` on Linux, `.dylib` on macOS, `.dll` on Windows):

```sh
# Linux / macOS
RUSTFLAGS="-Zcodegen-backend=/path/to/rustc_codegen_pliron/target/release/librustc_codegen_pliron.so" \
  cargo +nightly-2026-12-19 build --release

# Direct rustc invocation
rustc -O -Zcodegen-backend=$PWD/target/release/librustc_codegen_pliron.{so,dylib} main.rs
```

```powershell
# Windows (PowerShell)
$env:RUSTFLAGS = "-Zcodegen-backend=C:\path\to\rustc_codegen_pliron\target\release\rustc_codegen_pliron.dll"
cargo +nightly-2026-12-19 build --release
```

Development & test harnesses:

```sh
./test.sh                        # nostd/std/asm/unwind tests against the prebuilt sysroot
./test.sh --sysroot              # also rebuild core/alloc/std with this backend
PLIRON_PROFILE=release python harness/gate.py   # full compiler gate
PLIRON_DIFFCHECK=1 rustc ...     # differentially check every CLIF optimization (see AGENTS.md)
tests/ui_run_pass.py             # rustc UI run-pass slice (needs a rust checkout, default ~/work/rust)
bench/run.sh                     # criterion kernels: LLVM baseline vs pliron, with significance stats
examples/bevy-game/build.sh      # then run target/x86_64-unknown-linux-gnu/debug/pliron_bevy_game
```

## Capabilities & Status

- **`no_std`, `std`, and `-Zbuild-std=std,panic_unwind`**: `core`, `alloc`, and `std` build with this backend and run cleanly.
- **Unwinding**: `invoke` lowers to Cranelift `try_call`, emitting `.eh_frame` + LSDA on ELF/Mach-O and native Windows x86-64 SEH (`UNWIND_INFO` / `__C_specific_handler`, default-on; `PLIRON_SEH=0` opts out to emulated EH). `catch_unwind` and `Drop` during panics work across all three OSes.
- **Inline assembly (`asm!` / `global_asm!`)**: Out-of-line wrappers assembled in-process by [rsasm](https://crates.io/crates/rsasm) and spliced into the object (`pliron-clif-lower/src/objmerge.rs`). No external assembler and no `ld -r`.
- **SIMD & hardware crypto**: Per-function `#[target_feature]` ISA propagation, native 128-bit SIMD, default-on 256-bit AVX2 (`%ymm`, `PLIRON_AVX2_YMM=0` off), inline x86-64 SHA-NI (`sha256rnds2` / `sha256msg1` / `sha256msg2`), and SLP/loop auto-vectorization. Remaining runtime-detected `llvm.*` intrinsics are lowered or lane-emulated; unreachable stubs trap only if called (`src/asm.rs`).
- **Fast `-O0` dev builds**: Default-on single-pass x86-64 ELF compiler ([`tpde.rs`](pliron-clif-lower/src/tpde.rs)) handles 99.66% of `syn -O0 -g` (including `invoke`/LSDA and DWARF `-g`), compiling `syn -O0 -g` at `0.859×` LLVM (`PLIRON_TPDE=0` falls back to Cranelift fastalloc).
- **Stack frames**: `sret`-forwarding `memcpyopt`, `slotmerge` (including giant functions >50k insts), and hot-sorted spill layout keep `syn` stack frames at **`0.78×–0.85×` LLVM** across Linux, macOS, and Windows.
- **Cross-crate LTO (`-Clto`)**: Pre-iropt postcard IR (`LtoPayload` v2, `src/lto.rs` + `src/lto_ir.rs`) merges across crates on ELF/Mach-O (`-Clto=thin` falls back to fat) with internalization, cross-crate inlining, constant folding, and dead-function/global pruning — verified on `tests/lto`, `regex`, and `nushell`. Not yet supported on MSVC or wasm (emits a clear error).
- **Linking**: `test.sh` links with [wild](https://github.com/davidlattimore/wild) when it is on `PATH`.
- **Debug info (`-g`, ELF & Mach-O)**: DWARF line tables, inlined frames, lexical blocks, statics, and variables with types (enums, generics, `usize`) tracked through SSA/registers/spill slots so `rust-lldb` formatters and panic backtraces work. Optimized code is byte-identical with and without `-g` (`PLIRON_DWARF=0` disables).
- **Hot reload (no linker in the loop)**: `PLIRON_HOT=<crate>` (`-Ccodegen-units=1`) routes functions through indirect `__hot_slot.<sym>` thunks (`pliron-clif-lower/src/hot.rs`) so object patches load in-process in ~50 ms while keeping live statics and ECS state. See [`docs/hot-reload.md`](docs/hot-reload.md) and `examples/bevy-game/hot.sh` (x86-64 ELF and arm64 Mach-O).
- **Self-hosting**: Stage-1 pliron compiles Stage-2 `rustc_codegen_pliron` (`--release`, byte-identical `.o` determinism, `226/226` `pliron-clif-opt` tests on default 2 MB threads) and a Stage-2 `rustc` (`selfhost/verify.sh --stage2-only`: builds `core`/`std` and passes `21,710` rustc UI tests).
- **Ecosystem & JIT**: `rustc` UI run-pass (`2,537/2,537`), Wasmtime/[sightglass](https://github.com/bytecodealliance/sightglass) (`16/16`), `examples/bevy-game` (Vulkan/lavapipe, including `--host` proc macros & `-Zbuild-std`), and CubeCL/Burn CPU JIT (`CUBECL_PLIRON_CLIF=1`: `1,068 + 2,366` tests pass — [`docs/cubecl-burn.md`](docs/cubecl-burn.md)). See [`proven.md`](proven.md) for the full verified matrix.

## wasm32

`wasm32` runs the same `FnLower` + CLIF optimization pipeline as native, then `src/wasm.rs::clif_emit` translates optimized CLIF to [waffle](https://github.com/bytecodealliance/waffle) IR for structured wasm emission. Each CGU becomes a wasm object with a `pliron.link` custom section, linked by pure-Rust `tools/pliron-wasm-ld` (no LLVM `wasm-ld`) alongside pure-Rust `tools/pliron-wasi-libc`.

`tests/wasm/run.sh` builds `core`, `std` (`wasm32-unknown-unknown` and `wasm32-wasip1`), and emulated `panic=unwind` test crates and runs them in `node` / `wasmtime`. Verified across `pulldown-cmark`, `serde_json`, and `regex` (`1,657` tests passing under `PLIRON_WASM_AUDIT=panic`).
