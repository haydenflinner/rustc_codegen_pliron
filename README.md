# rustc_codegen_pliron

An out-of-tree rustc codegen backend with no LLVM:

```
rustc MIR → rustc_codegen_ssa → pliron LLVM dialect → Cranelift → cranelift-object (+ rsasm for asm) → system linker / wild
                                                             └→ waffle → wasm (+ tools/pliron-wasm-ld)
```

[pliron](https://github.com/vaivaswatha/pliron) is vendored in `vendor/` with its LLVM (llvm-sys) features disabled.
`pliron-clif-lower/src/lower.rs` lowers the pliron LLVM dialect to Cranelift IR.
Optimizations: pliron-IR passes in `pliron-ir-opt/` (inlining, SROA, IPO summaries, ...) and CLIF passes in `pliron-clif-opt/` (the step list is `pipeline.rs::DEFAULT`).

**Status and work list: [`docs/PARITY.md`](docs/PARITY.md)** (runtime and compile-time parity with LLVM, native and wasm).
**Proven ecosystem & platform results: [`proven.md`](proven.md)** (verified `--release` test suites across Linux x86-64, Windows MSVC, WASM32-WASIP1, and Stage-2 self-hosting).
Working on the code: [`AGENTS.md`](AGENTS.md).

## Usage
```
cargo build
rustc -Zcodegen-backend=$PWD/target/debug/librustc_codegen_pliron.{so,dylib} main.rs
./test.sh            # nostd/std/asm/unwind tests against the prebuilt sysroot
./test.sh --sysroot  # also rebuild core/alloc/std with this backend
```
Uses the nightly pinned in `rust-toolchain.toml`. It needs `rustc-dev` because the backend links against rustc_private crates.
```
PLIRON_DIFFCHECK=1 rustc ...   # differentially check every CLIF optimization (see AGENTS.md)
tests/ui_run_pass.py           # rustc UI run-pass slice (needs a rust checkout, default ~/work/rust)
bench/run.sh                   # criterion kernels: LLVM baseline vs pliron, with significance stats
examples/bevy-game/build.sh    # then run target/x86_64-unknown-linux-gnu/debug/pliron_bevy_game
```

## Status

Developed mainly on aarch64-apple-darwin; x86_64 Linux and x86_64 Windows (MSVC, including an MSVC-free link path — `docs/platforms.md`) also work.

- `no_std` and `std` programs compile and run.
- `-Zbuild-std=std,panic_unwind`: core, alloc and std build with this backend, and the resulting binaries run.
- Unwinding: `invoke` lowers to Cranelift `try_call`, and `.eh_frame` and LSDA are emitted (adapted from rustc_codegen_cranelift).
  `catch_unwind` and `Drop` during panics work.
- `asm!`/`global_asm!`: each asm block becomes an out-of-line wrapper (allocator adapted from rustc_codegen_cranelift).
  The wrappers are assembled in-process by [rsasm](https://crates.io/crates/rsasm) and spliced into the object (`pliron-clif-lower/src/objmerge.rs`).
  No external assembler and no `ld -r` run for asm. (The only relocatable link is `-Clto`'s, below.)
- Linking: `test.sh` links with [wild](https://github.com/davidlattimore/wild) when it is on `PATH`. The `cc` driver still runs it.
- `llvm.*` `link_name` intrinsics: the ones reached via runtime feature detection are emulated lane-wise.
  These include pshufb, cmpps/cmppd and vcvtps2ph, plus xgetbv, rdtsc, pause, fences and a few aarch64 NEON ops in asm; `llvm.prefetch` is a no-op.
  The rest become stubs that trap only if called (`src/asm.rs`, `llvm_intrinsic_stub`): weak hidden symbols on ELF and Mach-O; on COFF, which has no weak symbols without COMDAT, ordinary globals with a per-CGU-unique name.
- rustc UI tests: `tests/ui_run_pass.py` runs the 2594 directive-free run-pass tests.
  All 2537 that pass with stock rustc on the test box also pass here.
- `examples/bevy-game`: a small bevy 0.17 2D game (sprites, text, input).
  Its target crates are compiled by this backend and linked with wild, and it runs on Vulkan (tested on Mesa lavapipe).
  `--frames N --autoplay` gives an unattended smoke run.
  `build.sh --host` also compiles all proc macros and build scripts with this backend (they load into stock rustc, against the prebuilt host std); `build.sh -Zbuild-std=std,panic_unwind` rebuilds the game's std with it. All modes render.
- Hot reload (subsecond-style, no linker in the loop): with `PLIRON_HOT=<crate>` (and `-Ccodegen-units=1`), each function of that crate is emitted as `<sym>.hot` behind an indirect `__hot_slot.<sym>` thunk (`pliron-clif-lower/src/hot.rs`).
  A patch is the crate recompiled normally with `--emit=obj`. `examples/pliron-hot` (call `pliron_hot::start()`) loads it in the running process: it maps the object next to the executable, resolves symbols against the executable's own symbol table, keeps Rust statics bound to the live copies, registers `.eh_frame` (ELF), and repoints the slots of the functions whose code changed.
  `examples/hot-dev.sh` is the generic edit loop for any crate — see [`docs/hot-reload.md`](docs/hot-reload.md); `examples/bevy-game/hot.sh` is the Linux/bevy variant: save `src/main.rs`, the patch builds in ~1.2s and applies in ~50ms, and ECS state is kept. `tests/hot/run.sh` is a smoke test.
  Limits: x86_64 ELF and arm64 Mach-O, no new thread-locals in patches, changed struct layouts need a restart.
- Self-hosting: a pliron-built stage1 rustc builds a working stage2 compiler (`selfhost/`).
  The stage2 compiler builds core and std, and passes rustc's UI suite except for 6 tests more than stage1 fails (21710 pass, `selfhost/verify.sh --stage2-only`).
  Those 6 are deep-recursion tests that overflow the stack: pliron's frames are still 2–10× LLVM's in rustc's parser and AST lowering.
- Wasmtime: [sightglass](https://github.com/bytecodealliance/sightglass)'s test suites (all of Wasmtime and Cranelift, running wasm benchmarks through a pliron-compiled Wasmtime) pass, 16 of 16, as with stock rustc.
- LTO: `-Clto` / Cargo `lto = true` builds and links (`-Clto=thin` falls back to fat), but without cross-crate optimization yet: the fat-LTO module is a relocatable link (the linker driver run with `-r`: `cc -r`, `ld -r` or ld64 `-r`) of the crate's objects and every upstream rlib's (`src/lto.rs`), so the result matches a non-LTO build. Not on MSVC or wasm targets (a clear error there).
- Debug info (`-g`, ELF and Mach-O): line tables, inlined frames (rustc's and pliron's own inlining), lexical blocks, statics, and variables with their types — data-carrying enums, generics' type parameters and `usize` as LLVM describes them, so rust-lldb's formatters work. Optimized builds track variables through SSA values to location lists (registers, spill slots, constants). lldb and std's panic backtraces read it (gdb untested); optimized code is byte-identical with and without `-g`. `harness/dbgsuite.py` (rustc's tests/debuginfo) and `harness/dbgcorpus.py` measure lldb against stock. `PLIRON_DWARF=0` drops it.
- Not done yet: cross-crate (real) LTO.
- CubeCL / Burn CPU kernels: `CUBECL_PLIRON_CLIF=1` makes CubeCL's CPU runtime JIT its kernels through pliron -> Cranelift instead of LLVM, in the same binary as the LLVM path. cubecl-cpu's 1068 runtime tests and Burn's `burn-backend-tests` (cpu, 2366 tests) pass on both; kernel JIT is ~2x faster than LLVM, kernel throughput ~1.35x behind (geomean). Recipe, numbers and the CubeCL parity card: [`docs/cubecl-burn.md`](docs/cubecl-burn.md).

## wasm32

wasm32 goes through the same FnLower + CLIF pipeline as native, then
`src/wasm.rs::clif_emit` translates the optimized CLIF to
[waffle](https://github.com/bytecodealliance/waffle) IR, which does the
reducify/stackify/localify into structured wasm. Each
codegen unit becomes a wasm "object" that imports memory, the stack pointer,
the function table and GOT-style globals, plus a `pliron.link` custom section
with data and relocations. `tools/pliron-wasm-ld` links those objects and
rlibs into one module (wasm-ld is LLVM, so it is not used).

`tests/wasm/run.sh` builds core, std (wasm32-unknown-unknown and
wasm32-wasip1, with a pure-Rust libc in `tools/pliron-wasi-libc`) and
panic=unwind (emulated EH) test crates this way and runs them in node /
wasmtime. Not done yet: rustc itself as wasm.
