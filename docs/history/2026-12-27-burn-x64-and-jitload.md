# 2026-12-27 — Linux x86-64 Burn/CubeCL E2E, Pure-Rust Zero-LLVM `jitload`, and `pliron 0.20.0` Rebase

Completed all three follow-up items for the Burn / CubeCL integration:
1. **Linux x86-64 E2E** (Intel i7-7700 AVX2/FMA/F16C, NixOS `big-vps`): both
   `cubecl-cpu` and full zero-LLVM double-integration `burn-backend-tests`
   (`cpu,std,fusion` compiled by keyed `-Zcodegen-backend=librustc_codegen_pliron.so`
   + `CUBECL_PLIRON_CLIF=1` + pure-Rust ELF `jitload`), catching and fixing
   **5 real x86-64 / default-pipeline compiler bugs** along the way.
2. **Pure-Rust in-memory JIT object loader (`jitload`)**: replaced LLVM ORC
   for `CUBECL_PLIRON_CLIF=1` and gated `llvm-sys` / `tracel-llvm-bundler`
   behind an optional default-on `llvm` feature in `cubecl-llvm`/`cubecl-cpu`,
   eliminating the ~200 MB LLVM distribution dependency on both macOS AArch64
   and Linux x86-64.
3. **`vendor/pliron` rebase onto upstream `v0.20.0` (`435536c8`)**: preserved
   all `PLIRON:` memory-layout patches (`Operation` 64 B, `BasicBlock` 96 B,
   flat pools, intrusive use lists, fast same-context cloning) while adopting
   upstream `0.20.0` APIs and restoring `ToLLVMOptions` DWARF debug info in
   CubeCL.

---

## 1. Linux x86-64 E2E (`big-vps`, Intel i7-7700 AVX2/FMA/F16C, NixOS)

Pinned upstream snapshots (matching macOS AArch64 E2E):
- `burn` `d81fd7b09` (zero `.rs` compat edits)
- `cubecl` `ffcd704b8` (`docs/cubecl-burn/latest/cubecl.patch`)
- `cubek` `b5c1f785`

### Test results (zero LLVM in both host and JIT)

| Suite | Mode | Passed | Pliron-only fail | Shared upstream fail | Ignored | Kernels (CLIF / LLVM) |
|---|---|---:|---:|---:|---:|---|
| `cubecl-cpu` (LLVM control) | stock host + LLVM JIT | 1,504 | — | 0 | 20 | 0 / 1,834 |
| `cubecl-cpu` (CLIF + ORC, `0190a298`) | stock host + CLIF JIT | 1,504 | **0** | 0 | 20 | 1,823 / 0 |
| `cubecl-cpu` (**zero-LLVM**, `--no-default-features --features std,persistence`, `c79f04c7`) | stock host + CLIF + ELF `jitload` | **1,505** | **0** | 0 | 20 | **1,798 / 0** |
| `burn-backend-tests` (`cpu,std,fusion`, 15 binaries, `102f46df`) | **pliron host** + **CLIF + ELF `jitload`** | **2,930** | **0** | 1 (`graph_capture::cube::a_transaction_async_read_submits_before_the_next_replay`) | 8 | **12,474 / 0** |
| **Linux x86-64 combined** | **Zero-LLVM double integration** | **4,435** | **0** | 1 | 28 | **14,272 / 0** |

Notes:
- The lone `graph_capture::cube::a_transaction_async_read_submits_before_the_next_replay`
  failure reproduces identically under the LLVM JIT control on `big-vps`
  (`crates/burn-backend-tests/tests/graph_capture.rs:233:21`, exit code 101),
  matching the exact same shared upstream failure documented on macOS AArch64.
- `cubecl-cpu` zero-LLVM runs `perf_map` (`each_kernel_has_a_perf_map_line`)
  in addition to the 1,504 tests (`1,505` total) because `jitload` exposes
  `symbol_size` for `/tmp/perf-<pid>.map`.
- Host build of all 15 `burn-backend-tests` binaries + 100+ deps at `102f46df`
  with keyed release `librustc_codegen_pliron.so` (`-j 4`): `45m 12s`, 0 ICEs.

### Five real compiler bugs caught and fixed by Linux x86-64 Burn/CubeCL E2E

Every fix shipped with a bidirectional regression test verified to **FAIL**
before the fix and **PASS** after, and cleared `harness/gate.py` (205/205).

| Commit | Component | Trigger on Linux x86-64 | Root cause & fix | Regression test |
|---|---|---|---|---|
| `9d34267e` | `pliron-clif-opt/src/loopvec.rs` | Silent miscompile in `cubecl-cpu` `test_workgroup_uniform_load{,_atomic}_synchronizes` (`520,769` vs `522,753`) | 256-bit unordered integer reductions emitted illegal `bitcast.i8x16(i32x8)` and `half = 16 % 16 = 0` identity shuffle, doubling low 4 lanes and dropping high 4 lanes. Halve 256-bit reduction accumulators via `x86_vextract128(0/1)` before the 128-bit shuffle tree, and cap 512-bit unordered reductions at 256 bits. | `loopvec::tests::i32_unordered_sum_reduction_256_and_512_verify_cleanly` |
| `921a2067` + `0190a298` | `pliron-clif-lower/src/{scalarize,lower}.rs` | 3 crashes in `cubecl-cpu` (`test_quantized_view_two_level_narrow_float`, `test_vector_loop_unroll`, `test_vector_self_operand_folds`) | `plan_wide` kept `<n x f32>` wide (`F32X8`) when `<n x f16>` was rejected (`F16X4`), causing `lower.rs:9320` OOB / `Unsupported fvdemote_f16_pair.f32x8 -> F16X16`. Enforced bidirectional `f32 <-> f16/bf16` leaf-count lockstep in `plan_wide`, leaf-count compatibility in `native_leafwise`, and vector-result guards in `lower.rs`. | `pliron-clif-lower/tests/avx2_f16c_wide_cast.rs` |
| `dc17be19` | `vendor/cranelift-codegen/src/machinst/vcode.rs` | ICE compiling `burn-cubecl` `TuneTracker<AttentionKey>::decided` (`vcode.rs:5864:69: no entry found for key`) | `X64_RELOADFOLD` only built `reloadfold_edit_index` when the bounded live-out worklist converged (`reloadfold_liveout.is_some()`), but the per-block overwrite-only fallback still indexed it when `event_steps > event_cap`. Replaced the hash map with O(1) pointer-offset indexing into `regalloc.edits` and shared `reloadfold_enabled` via `OnceLock`. | `pliron-clif-opt/tests/x64_reloadfold_unconverged.rs` |
| `d43ff070` | `pliron-clif-opt/src/indvars.rs` | ICE compiling `burn-backend-tests` (`test "tensor"` `matmul_epilogue_view::matmul`): `egraph` `dfg.rs:433` OOB on `Value::reserved_value()` | `elim_shadowed` populated `noff` before computing transitively-dead pure insts (`dead`); `np_off` reused a dead `np + d` add to rewrite a live exit compare, and cleanup then deleted its defining inst via `adefs.union(&dead)`. Prune `dead` and `adefs` from `noff` before `np_off`. | `indvars::tests::elim_shadowed_does_not_reuse_dead_np_offset` |
| `102f46df` | `pliron-clif-opt/src/ldmerge.rs` | Verifier failure compiling `burn-backend-tests` (`burn_router::RouterClientLocator::client`) under `PLIRON_VERIFY=full` | Merging consecutive loads into an upper lane of an `i128` `bor` tree emitted `iconst.i128 64`, which violates Cranelift's `iconst` type set (`<= i64`). Use `types::I64` for shift amounts whenever `wty.bits() > 64`. | `ldmerge::tests::merges_i128_upper_half_without_iconst_i128` |

---

## 2. Pure-Rust In-Memory JIT Object Loader (`jitload`, `f2148ecd` + `c79f04c7`)

Added `pliron_clif_lower::jitload::LoadedObject` (pure Rust using `object` +
`libc`, zero LLVM):
- Parses and relocates relocatable **ELF** (`x86_64`, `aarch64`) and **Mach-O**
  (`aarch64`) objects directly into executable memory.
- macOS: `MAP_JIT` + `pthread_jit_write_protect_np` + `sys_icache_invalidate`;
  separate RW `mmap` when writable sections exist.
- Linux: single contiguous W^X `mmap` (RX pages followed by RW pages so
  PC-relative `.text -> .data/.bss` stays within ±2 GiB) transitioned via
  `mprotect`.
- Inline GOT + 16-byte branch veneers for external calls (`dlsym` + built-in
  libc/libm table); `symbol_size()` feeds CubeCL's `/tmp/perf-<pid>.map`.
- Gated `llvm-sys`, `tracel-llvm-bundler`, and `pliron-llvm/llvm-sys` behind
  default-on `llvm` feature in `cubecl-llvm` / `cubecl-cpu`. When built with
  `--no-default-features --features std,persistence`, CubeCL compiles and runs
  with **zero LLVM crates in `cargo tree`**, **zero LLVM symbols in `nm -u`**,
  and **zero `libLLVM`/`libstdc++` in `ldd`/`otool -L`**.

### Binary size & load latency comparison (`release_jit` test binary)

| Platform | Binary size (WITH LLVM) | Binary size (ZERO LLVM, `jitload`) | Reduction | Dynamic libs (`ldd`/`otool -L`) | Load latency (`total_us - codegen_us`) |
|---|---|---|---|---|---|
| **macOS AArch64** (M3 Max) | 115 MB unstripped / 89 MB stripped | **54 MB unstripped / 40 MB stripped** | **−61 MB (`2.13×` / `2.23×` smaller)** | system only (`0` LLVM symbols in `nm -u`) | **21 µs** median vs ~242 µs ORC (**`11.5×` faster**) |
| **Linux x86-64** (i7-7700, NixOS) | 147.4 MiB unstripped / 116.0 MiB stripped | **74.5 MiB unstripped / 53.6 MiB stripped** | **−72.9 MiB (`1.98×` / `2.17×` smaller)** | `libc`, `libm`, `libgcc_s` only (`0` LLVM symbols in `nm -u`) | **31.0 µs** median (44 µs p95, `cubecl-cpu` n=1,798); **39.0 µs** median (63 µs p95, Burn n=12,474) |

Note on NixOS/Linux packaging: `tracel-llvm-bundler`'s prebuilt `llvm-config`
could not even execute on NixOS without `patchelf`, whereas the zero-LLVM
`jitload` build compiles and passes **1,505/1,505 `cubecl-cpu`** out of the
box with zero external native toolchains.

---

## 3. `vendor/pliron` Rebase onto Upstream `v0.20.0` (`6cc0a140`)

Rebased `vendor/pliron` from `0.19.0` (`6ff5b3c8`) to upstream `v0.20.0`
(`435536c8`, 12 upstream commits):
- **Preserved all `PLIRON:` memory-layout optimizations**: context-global flat
  pools, intrusive 20-byte use lists, dense `NodeLinks`, interned attributes,
  fast same-context cloning (`clone_blocks_into_pairs` with `extend_from_within`),
  and 8-byte `CompactLoc`.
- **Upstream `0.20.0` reference-based `.loc()` with zero size regression**:
  `CompactLoc` now wraps `AtomicPtr<Location>` (still 8 B on 64-bit:
  `Operation` = 64 B, `BasicBlock` = 96 B). `Operation::loc(&self) -> &Location`
  and `BasicBlock::loc(&self) -> &Location` match upstream `0.20.0` verbatim
  (lazily promoting an inline `Dbg(u32)` on `&Location` borrow), while
  `dbg_loc()` and `loc_owned()` remain allocation-free for internal compiler
  passes.
- **Adopted upstream `0.20.0` features**: `RegionBranchOpInterface`,
  `Value::get_parent_block`, cross-context cloning (`clone_*_into_context`),
  and `pliron-llvm`'s `ToLLVMOptions` DWARF debug info (`debuginfo.rs`, with
  `Location::Dbg(_)` arms in `metadata_conversions.rs`).
- **CubeCL patch cleanup**: refreshed `docs/cubecl-burn/latest/cubecl.patch`
  to remove all `0.19` downgrade workarounds (`Located`, `get_defining_block`,
  `debug_info.rs`), restoring full upstream `ToLLVMOptions` DWARF emission in
  `cubecl-llvm`.
- **Verification**: `harness/gate.py` 205/205, `pliron-ir-opt` 239/239
  (including `compact_loc_operation_and_block_roundtrip`), and `cubecl-cpu`
  green in both zero-LLVM and with-LLVM (DWARF) builds.
