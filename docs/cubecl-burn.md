# CubeCL / Burn CPU kernels through pliron -> Cranelift

CubeCL's CPU runtime (`cubecl-cpu`, used by Burn's `cpu` feature) lowers every
kernel to a pliron `llvm`-dialect `ModuleOp`. Normally `pliron-llvm` turns that
into LLVM IR and LLVM's ORC JIT compiles it. With `CUBECL_PLIRON_CLIF=1` (or in
zero-LLVM builds with `--no-default-features --features std,persistence`) the
same `ModuleOp` instead goes through this repo's pipeline
(`pliron-clif-lower`: scan, ir-opt, Cranelift, our CLIF passes), comes out as a
native object, and loads through our pure-Rust ELF/Mach-O in-memory loader
(`pliron_clif_lower::jitload`, no LLVM ORC). **When built with default features
both paths live in one binary (`CUBECL_PLIRON_CLIF=1` picks CLIF); with
`--no-default-features --features std,persistence` LLVM is omitted from the
dependency graph and binary completely.** This page is the recipe, the
test table and the numbers. (A different integration, building Burn/CubeCL's
*host* code with `-Zcodegen-backend`, is in [`cubecl-burn-host.md`](cubecl-burn-host.md).)

Status, 2026-12-26, Apple M3 Max (aarch64, macOS; details in
[`history/2026-12-26-cubecl-throughput.md`](history/2026-12-26-cubecl-throughput.md)
and [`history/2026-12-26-cubecl-x86-64.md`](history/2026-12-26-cubecl-x86-64.md)):

- Builds against current main (`96d6b98c`), runs, and passes everything the LLVM
  path passes: **cubecl-cpu 1068/1068, Burn `burn-backend-tests` (cpu, fusion)
  2366/2366** under both paths (**3,434/3,434 total, 0 failures on either**).
- Kernel JIT is faster than LLVM (per-kernel geomean **0.707x** on `2a6c1cdc` at
  load 34–39; **0.271x** / 3.7x faster under heavy load where LLVM startup
  contends). Peak RSS is parity (**1.001x**). Object size dropped from **1.68x**
  (Oct) / 1.455x (Dec pre-fix) to **1.34x** over 348 kernels.
- Kernel throughput on the lower-load 45-row re-measurement (`2a6c1cdc`, load
  34–39, 3 interleaved reps) reached **1.022x** geomean (**SPD 98**): every
  non-pool group is at or faster than LLVM (`gemm_cpu f16` **0.931x**,
  `gemm_cpu f32` **0.920x**, `reduce` **0.792x**, `contiguous` **0.857x**,
  `compute_direct` **1.006x**, `memory*` **1.006x**).
- Follow-up fix `PLIRON_EDGESINK_PUSHLOAD` (`96d6b98c`, default-on) sinks plain
  `notrap` loads out of high-load (`>= 6` loads) blocks to their use-LCA,
  eliminating 7–23 metadata spills across all 8 `pool` kernels (`pool2d_direct`
  `resnet_init` 0.70x insns and fewer spills than LLVM) and closing `pool`
  interleaved geomean from **1.043x to 0.990x** (`max_pool2d_forward_resnet_init`
  0.841x, `avg_pool2d_backward` 0.866x).
- CubeCL parity card ([`harness/cubecl_card.py`](../harness/cubecl_card.py)):
  **106 overall** (SPD **98**, CMP **125**, COR **100**, MEM **100**) on
  `2a6c1cdc`; post-campaign re-measurement on `ccb5ede1`
  ([`history/2026-12-26-cubecl-main-recheck.md`](history/2026-12-26-cubecl-main-recheck.md))
  reached **111 overall** (object size `1.326x`); switching `engine.rs` to
  `lower::lower_to_jit_object` on **`bac48fe1`**
  ([`history/2026-12-27-cubecl-jit-object-and-leaf-fp.md`](history/2026-12-27-cubecl-jit-object-and-leaf-fp.md),
  load 46.4→55.7, 3 interleaved reps) reaches **113 overall** (**SPD 102** at
  **`0.976x`** with 23/45 rows faster than LLVM, **CMP 150** at **`0.487x`**
  = 2.05× faster across 348 kernels with ORC JIT load penalty closed
  `258 → 242 µs` vs LLVM `246.5 µs`, **COR 100** with fresh `cubecl-cpu`
  **1,068/1,068** in `40 s` vs LLVM `51 s`, **MEM 100** at **`0.999x`**, and
  object size dropping **`1.3255x → 1.0578x`** geomean / **`376.5 → 309.5 KB`**
  vs LLVM `284.4 KB`, `-67.0 KB` = `72.8%` of total object-size gap closed,
  `139/348` kernels `<=` LLVM); adding default-on `PLIRON_A64_LEAF_NOFP`
  (Tier 1 AArch64 leaf FP omission, `-560` insns / `-2,240 B` across `140/296`
  leaves) + `PLIRON_OMIT_EH` (non-JIT `sess.must_emit_unwind_tables()` gating)
  plus `a0e06508` reaches **114 overall** on a quiet box (`load 8.5→19.7`,
  [`history/2026-12-27-eh-gate-and-a64-leaf-nofp.md`](history/2026-12-27-eh-gate-and-a64-leaf-nofp.md):
  **SPD 103** at **`0.955x`**, **CMP 150** at **`0.226x`** = 4.42× faster with
  `0/348` slower, **COR 100** with `cubecl-cpu` **1,068/1,068** in `19 s` vs
  LLVM `35 s`, **MEM 100** at **`0.996x`**, object size **`1.044x`** /
  `305.7 KB` with **`165/348` = `47.4%` kernels `<=` LLVM**); see
  [The card](#the-card).
- x86-64 cross-compile audit + tail closure (52/52 benchmark kernels compile,
  0 panics on Haswell + SSE2): `INLINE_ALWAYS` does not transfer to CubeCL JIT
  (single-fn pliron IR, zero `std::arch` wrappers); fixed `engine.rs` `F16C`
  detection bug (1,338 `__extendhfsf2`/`__truncsfhf2` libcalls → 0); landed
  default-on `PLIRON_VSELECT_WIDE`, `PLIRON_F16SPLAT`, `PLIRON_F16_EXACT_DEEP`,
  and `PLIRON_FMULADD_SPLIT` — across 44 CubeCL kernels, Haswell drops
  **23,450 → 19,872 insns (-15.3%)** (`max_pool2d_bwd` 1,011 → 401 = 3.44× →
  1.36× LLVM, `gemm_f16` 0.91–1.08× LLVM, `compute_f16_n_32` 2,309 → 1,279 with
  F16C converts 1,227 → 246), SSE2 drops **124,066 → 70,856 insns (-42.9%)**
  with **1,908 → 0 `fmaf` libcalls** (`gemm_f32` 3.2× → 0.93–1.05× LLVM), and
  AArch64 drops 51 insns with 0 regressions.

- **Latest upstream master E2E update (2026-12-27, [`history/2026-12-27-burn-e2e-report.md`](history/2026-12-27-burn-e2e-report.md)):**
  Rebased onto latest upstream `burn d81fd7b09` (zero `.rs` compat edits),
  `cubecl ffcd704b8`, and `cubek b5c1f785` (patches in
  [`docs/cubecl-burn/latest/`](cubecl-burn/latest/)) at `rustc_codegen_pliron`
  `01e5a53a`. **Full zero-LLVM double integration** (`burn-backend-tests`
  `cpu,std,fusion` compiled by keyed `-Zcodegen-backend` + `CUBECL_PLIRON_CLIF=1`):
  **2,930 passed, 0 pliron-only failures, 1 shared upstream failure, 8 ignored**
  (`17,924` CLIF kernels, `0` LLVM kernels; host build `2.89 GB` peak RSS vs Oct
  `4.5–6.3 GB`), plus `cubecl-cpu` **1,503/1,503 passed** (`1,844` CLIF kernels)
  — **4,433 passing tests, 0 pliron-only failures, 19,768 CLIF kernels**.
  Latest-master CubeCL card (`01e5a53a`, `load 33.8→10.1`, 3 interleaved reps):
  **107 overall** (**SPD 86 / `1.211x`** across 36 rows, **`0.993x`** across the
  25 steady-state rows; **CMP 150 / `0.277x`** = 3.61× faster across 405 kernels,
  `1.92 vs 8.11 ms` median, 1/405 slower; **COR 100**; **MEM 101 / `0.988x`**
  lower on 9/9 runs; object size **`1.085x`** with `40.7%` `<=` LLVM). Only two
  newly-introduced upstream kernel shapes remain above parity (`checked_io`
  whole-tensor `reduce` `3.49×–4.92×`, targeted by opt-in `PLIRON_VSELECT_MASK`;
  new `tile-DSL` `CpuGemm` f16/bf16 `1.92×–2.08×`, halved from `3.57×–3.67×` by
  `PLIRON_A64_FMLA16` while f32 `CpuGemm` is already at `1.017×–1.086×`). Caught
  and fixed 3 default-pipeline miscompiles (`1ee521b2`, `2188dca2`, `01e5a53a`)
  + `llvm.ldexp` (`86867a28`).

- **Linux x86-64 E2E, pure-Rust zero-LLVM `jitload`, and `pliron 0.20.0` rebase (2026-12-27, [`history/2026-12-27-burn-x64-and-jitload.md`](history/2026-12-27-burn-x64-and-jitload.md)):**
  - **Linux x86-64 E2E (`big-vps`, Intel i7-7700 AVX2/FMA/F16C, NixOS)**:
    full zero-LLVM double integration (`burn-backend-tests` `cpu,std,fusion`
    compiled by keyed `-Zcodegen-backend=librustc_codegen_pliron.so` +
    `CUBECL_PLIRON_CLIF=1` + ELF `jitload` at `102f46df`): **2,930 passed, 0
    pliron-only failures, 1 shared upstream failure** (same `graph_capture`
    test verified failing under LLVM control), **8 ignored** (`12,474` CLIF
    kernels, `0` LLVM kernels), plus zero-LLVM `cubecl-cpu` **1,505/1,505
    passed, 0 failed, 20 ignored** (`1,798` CLIF kernels, `0` LLVM kernels) —
    **4,435 passing tests on Linux x86-64, 0 pliron-only failures, 14,272 CLIF
    kernels**. Caught and fixed 5 real compiler bugs (`9d34267e` `loopvec`
    256-bit unordered reduction, `921a2067` AVX2+F16C wide cast lockstep,
    `dc17be19` `X64_RELOADFOLD` unconverged fallback, `d43ff070` `indvars`
    dead `noff` reuse, `102f46df` `ldmerge` `iconst.i128`).
  - **Pure-Rust zero-LLVM `jitload` (`f2148ecd` + `c79f04c7`)**:
    `cubecl-cpu --no-default-features --features std,persistence` drops
    `llvm-sys` / `tracel-llvm-bundler` completely (`0` LLVM crates in `cargo
    tree`, `0` LLVM symbols in `nm -u`, system libs only in `ldd`/`otool -L`).
    `release_jit` binary size drops **115 -> 54 MB** unstripped / **89 -> 40
    MB** stripped on macOS AArch64 (`2.23×` smaller) and **147.4 -> 74.5 MiB**
    unstripped / **116.0 -> 53.6 MiB** stripped on Linux x86-64 (`2.17×`
    smaller); object load latency drops from **~242 µs** (ORC) to **21 µs**
    median on macOS AArch64 (`11.5×` faster) and **31–39 µs** median on Linux
    x86-64.
  - **`vendor/pliron` rebased to `v0.20.0` (`6cc0a140`)**: preserves all
    `PLIRON:` memory-layout patches (`Operation` 64 B, `BasicBlock` 96 B,
    flat pools, intrusive use lists) while adopting upstream `0.20.0` APIs
    and restoring `ToLLVMOptions` DWARF debug info in `docs/cubecl-burn/latest/cubecl.patch`.

- **User-facing `cpu-pliron` feature & latest-master speed verification (`6b36cf88`, [`history/2026-12-27-burn-feature-and-speed-verify.md`](history/2026-12-27-burn-feature-and-speed-verify.md)):**
  - Wired zero-LLVM `cpu-pliron` across Burn + CubeCL (`burn = { features = ["cpu-pliron"] }`, works with `default-features = true`, zero `.rs` edits, `0` LLVM crates in `cargo tree`, `0` LLVM symbols in `nm -u`, no `CUBECL_PLIRON_CLIF=1` env var needed; `burn = { features = ["cpu"] }` stays 100% backward compatible with dual LLVM + CLIF).
  - Latest-master CubeCL card at `6b36cf88` (load `18.4 → 9.5`, 3 interleaved reps, with `PLIRON_VSELECT_MASK` + `PLIRON_SLP_FPROMOTE` + pure-Rust `jitload`): **109 overall** (**SPD 90 / `1.142x`** across 36 rows, **`1.023x`** across the 30 non-f16/bf16-tile-GEMM rows; **CMP 150 / `0.273x`** = 3.67× faster across 405 kernels with **`0/405` slower**, median `1.53 vs 6.51 ms`, pure-Rust `jitload` **`20.0 µs`**; **COR 100**; **MEM 102 / `0.976x`** lower on 9/9 runs, `compute_direct` `0.887x`; object size **`1.082x`** with `41.2%` `<=` LLVM).
  - **Clean-sweep latest-master CubeCL card at `84d0614f` (`+PLIRON_ALIGN16_LOCAL_A64` default-on, zero env flags, load `31.1 → 19.4`, 3 interleaved reps):** **111 overall** (**SPD 97 / `1.044x`** across all 36 rows: **`gemm_cpu` `0.981x`** across all 9 f32/f16/bf16 rows with f16 `0.870×–0.924×` and bf16 `0.994×–1.019×`, **`reduce` `0.989x`** across all 10 rows, **`memory` `0.993x`**, `compute_direct` `1.048x`, `contiguous` `1.050x`, `pool` `1.184x`; **CMP 150 / `0.280x`** = 3.57× faster across 405 kernels, median `1.61 vs 6.78 ms`, pure-Rust `jitload` **`18.0 µs`**, cold start `0.537x`; **COR 100** re-verified with **`cubecl-cpu` 1,503/1,503** + zero-LLVM **`burn-backend-tests --features cpu-pliron,fusion` 2,930/2,930** non-upstream in `18.2 min` with `10,163` CLIF kernels and `0` LLVM kernels; **MEM 103 / `0.965x`** lower on 9/9 runs; object size **`1.078x`** with `41.7%` `<=` LLVM).

## How to use Pliron with Burn today

This is the canonical setup for running Burn's CPU backend through Pliron on
macOS AArch64 or Linux x86-64. You can adopt **CPU kernel JIT only** (stable
Rust, zero LLVM dependency) or **full zero-LLVM double integration** (Pliron
compiles both Burn's host Rust code and every CubeCL CPU kernel).

### Step 1 — Clone and apply the latest-master patches

```sh
export PLIRON=/path/to/rustc_codegen_pliron   # at or after 6b36cf88

git clone https://github.com/tracel-ai/cubecl.git cubecl-latest
git -C cubecl-latest checkout ffcd704b8805329dd3a2db234c4aecbf9fa73afb
git -C cubecl-latest apply "$PLIRON/docs/cubecl-burn/latest/cubecl.patch"

git clone https://github.com/tracel-ai/cubek.git cubek-latest
git -C cubek-latest checkout b5c1f785facca64f4c4a89dcb64f20adbc4eac1c
git -C cubek-latest apply "$PLIRON/docs/cubecl-burn/latest/cubek.patch"

git clone https://github.com/tracel-ai/burn.git burn-latest
git -C burn-latest checkout d81fd7b09602a6898fd386d9c1bc5e4e453785cb
git -C burn-latest apply "$PLIRON/docs/cubecl-burn/latest/burn.patch"
```

Re-point the `LOCAL (pliron/kernel-jit-latest)` paths in the three manifests
to your `$PLIRON` checkout:

```sh
OLD=/Users/wow/orca/workspaces/rustc_codegen_pliron/neon-arrow
for f in cubecl-latest/Cargo.toml cubecl-latest/crates/cubecl-llvm/Cargo.toml \
         cubek-latest/Cargo.toml burn-latest/Cargo.toml; do
  python3 -c 'import pathlib, sys; p = pathlib.Path(sys.argv[1]); p.write_text(p.read_text().replace(sys.argv[2], sys.argv[3]))' \
    "$f" "$OLD" "$PLIRON"
done
```

### Step 2A — Zero-LLVM CPU kernels (stable Rust, no env vars)

Enable Burn's `cpu-pliron` feature in your application's `Cargo.toml` (with
normal `default-features = true`):

```toml
[dependencies]
burn = { path = "/path/to/burn-latest/crates/burn", features = ["cpu-pliron"] }
# Optional: add "fusion", "train", "vision", "linalg", "signal" — all stay zero-LLVM.

# Required in your workspace root Cargo.toml so pliron/cranelift types unify:
[patch.crates-io]
pliron = { path = "/path/to/rustc_codegen_pliron/vendor/pliron" }
pliron-derive = { path = "/path/to/rustc_codegen_pliron/vendor/pliron/pliron-derive" }
pliron-llvm = { path = "/path/to/rustc_codegen_pliron/vendor/pliron/pliron-llvm" }
regalloc2 = { path = "/path/to/rustc_codegen_pliron/vendor/regalloc2" }
cranelift-codegen = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-codegen" }
cranelift-codegen-meta = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-codegen-meta" }
cranelift-object = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-object" }
cranelift-assembler-x64 = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-assembler-x64" }
cranelift-assembler-x64-meta = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-assembler-x64-meta" }
cranelift-interpreter = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-interpreter" }
cranelift-reader = { path = "/path/to/rustc_codegen_pliron/vendor/cranelift-reader" }
rsasm = { path = "/path/to/rustc_codegen_pliron/vendor/rsasm" }
```

In Rust code, use `burn::backend::Cpu` and `Device::cpu()` unchanged — no
`CUBECL_PLIRON_CLIF=1` environment variable is needed because `cpu-pliron`
omits LLVM at compile time and loads native objects via
`pliron_clif_lower::jitload`:

```sh
cargo run --release
```

Feature matrix across the workspace:

| Crate | Zero-LLVM (pure-Rust `jitload`) | Dual LLVM + CLIF (`CUBECL_PLIRON_CLIF=1` selects CLIF) |
|---|---|---|
| `burn` | `features = ["cpu-pliron"]` (default features ON) | `features = ["cpu"]` (or `["cpu-llvm"]`) |
| `burn-cpu` | default features | `features = ["llvm"]` |
| `burn-backend-tests` | `--features cpu-pliron,fusion` (or `cpu,fusion`) | `--features cpu-llvm,fusion` |
| `cubecl` | `features = ["cpu"]` | `features = ["cpu-llvm"]` |
| `cubecl-cpu` | `--no-default-features --features pliron` | default features |

Verify zero LLVM in your build:

```sh
# 1. Dependency graph: must print nothing ("nothing to print")
cargo tree -i llvm-sys
cargo tree -i tracel-llvm-bundler

# 2. Linked binary: must print 0, and ldd/otool -L shows system libs only
nm -u target/release/<your-bin> | grep -iE 'LLVM|tracel_llvm' | wc -l

# 3. Runtime trace: every kernel line prints path=clif
CUBECL_PLIRON_LOG=1 target/release/<your-bin>
```

### Step 2B — Full zero-LLVM double integration (Pliron host + Pliron kernels)

To also compile Burn's host Rust code without LLVM, install the pinned
toolchain from `$PLIRON/rust-toolchain.toml` (`nightly-2026-12-19` with
`rustc-dev`, `rust-src`, `llvm-tools-preview`) and build the release backend
dylib once:

```sh
rustup toolchain install nightly-2026-12-19 --component rustc-dev,rust-src,llvm-tools-preview
cd "$PLIRON"
cargo build --release
```

Resolve a content-keyed backend path via `harness/backend_path.py` (this hashes
the dylib contents and code-affecting `PLIRON_*` flags so Cargo recompiles
automatically when the backend changes and cannot reuse objects across
different backend builds; clear any external `RUSTC_WRAPPER` such as `sccache`):

```sh
DYLIB=$("$PLIRON/harness/backend_path.py")
export RUSTUP_TOOLCHAIN=nightly-2026-12-19
export RUSTC_WRAPPER=

# Example: build & run Burn's backend test suite with zero LLVM anywhere
cd /path/to/burn-latest
RUSTFLAGS="-Zcodegen-backend=$DYLIB" \
  cargo test --release -p burn-backend-tests --features cpu-pliron,fusion --test execution_mode
```

Notes for double integration:
- On Linux x86-64, `$DYLIB` resolves to `librustc_codegen_pliron.so`; on macOS
  AArch64, `librustc_codegen_pliron.dylib`.
- Use `--gc <target-dir>` with `harness/backend_path.py` periodically to prune
  old keyed backend artifacts from `target/`.
- If your app links `cubecl-cpu` with dual `cpu` / `cpu-llvm` features enabled,
  set `CUBECL_PLIRON_CLIF=1` at runtime to select the CLIF + `jitload` path
  over LLVM ORC.

## Checkouts and branches

| repo | path | branch | base | what the branch adds |
|---|---|---|---|---|
| this repo (`rustc_codegen_pliron`) | any checkout, call it `$PLIRON` | main | | `pliron-clif-lower`, vendored pliron + Cranelift, harness scripts |
| CubeCL fork | `~/code/cubecl` | `pliron/kernel-jit` | fork `main` (`68fa214c` + the Oct-16 CLIF commit `902ef338`) | port to the vendored pliron API; `CUBECL_PLIRON_LOG`; `CUBECL_PLIRON_DUMP_OBJ`; clif-keyed cache fingerprint; absolute `LOCAL` paths to `$PLIRON` |
| CubeK fork | `~/code/cubek` | `pliron/kernel-jit` | fork `main` | `[patch]` paths to `$PLIRON` |
| Burn fork | a worktree of `~/code/burn` | `pliron/kernel-jit` | fork `main` (= upstream `00a9db74c`) | path deps on the local cubecl/cubek, the patch tables, `turso =0.8.2`, three compat edits for cubecl main |

The branches are local only (never pushed, no PRs). Patches of each are in
[`docs/cubecl-burn/`](cubecl-burn/) (`git apply`; cubecl.patch is relative to `902ef338`, the other two to `main`).

Burn's pinned cubecl (`5e521ef`) is ~90 upstream commits older than the fork's
cubecl, so Burn's `cpu` build uses the fork's cubecl and needed three small
fixes (all in the Burn branch): `F::new` takes `f64` (51 literals),
`cubecl_common::ue8m0` replaced the `quant::scheme` helpers, and
`tensor_map_store` returns `PendingExpand<()>`.

## Cargo wiring

Cargo `[patch]` tables only work in the workspace root, so each of cubecl,
cubek and burn carries the same block pointing the unified `pliron`,
`pliron-llvm`, `pliron-derive`, `regalloc2`, `cranelift-*` and `rsasm` at
`$PLIRON/vendor/...`; that makes the `Context`/`TargetIsa` types the engine
passes into `pliron-clif-lower` the same types. `cubecl-llvm` depends on
`pliron-clif-lower = { path = "$PLIRON/pliron-clif-lower" }`. All of these are
absolute paths marked `LOCAL (pliron/kernel-jit)`. Re-point them at your
checkout:

```sh
PLIRON=$HOME/code/rustc_codegen_pliron      # any checkout of this repo at or after the commits below
OLD=/Users/wow/code/purerust/rustc_codegen_pliron/.claude/worktrees/agent-a5b6f3bbe42f9acb7
for f in ~/code/cubecl/Cargo.toml ~/code/cubecl/crates/cubecl-llvm/Cargo.toml ~/code/cubek/Cargo.toml $BURN/Cargo.toml; do
  sed -i '' "s#$OLD#$PLIRON#g" "$f"           # GNU sed: drop the ''
done
```

Why the vendored pliron matters: it replaced the per-op operand/result/region
storage with context-global pools and interned attributes, so `Operation`
accessors take a `&Context` and attributes are immutable. `cubecl-ir`,
`-opt`, `-core`, `-cpp` and `-wgpu` were ported (mechanical: add `ctx`; the one
semantic change is `FuncInterface`'s argument/result attributes, which now go
through a read-copy-set helper in `cubecl-ir/src/attributes/entrypoint.rs`).
Upstream pliron's crate (`pliron-spirv` etc.) is **not** ported: build the
`cubecl-spirv`/Vulkan backends against stock pliron, not this tree.

LLVM itself comes from `tracel-llvm-bundler` (LLVM 23.1.0, downloaded once
to `~/.cache/tracel`, ~58 MB); Homebrew's LLVM is not used. Only the optional
default-on `llvm` feature needs it; building `cubecl-cpu` with
`--no-default-features --features std,persistence` eliminates `llvm-sys` and
`tracel-llvm-bundler` entirely and loads CLIF objects via
`pliron_clif_lower::jitload`.

## Build

Stable Rust is enough (cubecl's `rust-version` is 1.95; tested on 1.99.1). Use
`CARGO_BUILD_JOBS=3` on a shared box. Disk: ~8.5 GB cubecl `target`, 3.2 GB
cubek, 5.5 GB burn.

```sh
# CubeCL: the throughput examples and the cpu runtime's own test binaries
cd ~/code/cubecl
cargo build --release -p throughput --no-default-features --features cpu --examples
cargo test  --release -p cubecl-cpu --no-run       # cubecl-core + cubecl-std runtime tests run inside this

# CubeK benchmarks (cubecl's cpu runtime; ids are lower-case substrings for the filters)
cd ~/code/cubek
cargo build --release -p benchmarks --bench reduce --bench gemm_cpu --bench contiguous --bench pool

# Burn's CPU backend tests (the alias `cargo test-cpu` in crates/burn-backend-tests/.cargo)
cd $BURN
cargo test --release -p burn-backend-tests --no-default-features --features cpu,std,fusion --no-run
```

## Run, and check which path ran

```sh
CUBECL_PLIRON_CLIF=1 CUBECL_PLIRON_LOG=1 target/release/examples/compute_direct
# [cubecl-pliron] path=clif kernel=compute_direct_throughput_i_f32_n_4_... obj_bytes=... codegen_us=... total_us=...
#   compute-direct f32    439.4 GOPS/s
```

| variable | effect |
|---|---|
| `CUBECL_PLIRON_CLIF=1` (any value) | JIT through pliron -> Cranelift; unset = LLVM |
| `CUBECL_PLIRON_LOG=1` | one stderr line per compiled kernel: `path=clif|llvm`, object bytes, `codegen_us` (scan + ir-opt + lowering, or LLVM passes + codegen), `total_us` (adds the ORC load). `=<file>` appends to that file instead (test harnesses) |
| `CUBECL_PLIRON_DUMP_OBJ=<dir>` | write `<dir>/<kernel>.<path>.o`; `llvm-objdump -d --no-show-raw-insn` it, compare the two paths |
| `CUBECL_DEBUG_PLIRON=<dir>` | (cubecl built with it set at *build* time, feature `pliron-dump`) kernel `.pliron`, `llvm.ll`, `kernel.o`; a `.pliron` replays through `pliron-clif-lower/examples/plirun.rs` |
| `PLIRON_CLIF=<fn substr>` | dump CLIF after every step for matching kernels (kernel names are `<name>_<hash>`; `test_function` matches the runtime tests) |
| `PLIRON_<PASS>=0` | kill switch for one of ~80 passes (`PLIRON_SIMD=0` flattens vectors to scalars, `PLIRON_VEC`, `SLP`, `LICM`, `PEEP`, `INSTCOMBINE`, `SROA`, `INLINE=0`, ...); `PLIRON_STATS=1`, `PLIRON_TIMING=1` |
| `PLIRON_DIFFCHECK=step`, `PLIRON_OPT_FNS`, `PLIRON_OPT_BISECT` | the usual bisect tooling, see [`miscompile-triage.md`](miscompile-triage.md) |

Facts about the integration: the persistent compilation cache is off by default
(`[compilation] cache = true` in `cubecl.toml` turns it on); when on, the device
fingerprint carries a `-clif` suffix under `CUBECL_PLIRON_CLIF` so objects from
the two paths never mix. The kernel throughput probes cache results per device
fingerprint; a `cubecl.toml` with `[throughput] disable_cache = true` in the
working directory makes every run measure.

Host SIMD knobs (`types::WIDE_SIMD`, `NATIVE_F16`, `F16C`, `WIDE_F32_BITS`) are
read off the Cranelift ISA flags in `engine.rs::compile_clif`, so leaf planning
cannot disagree with the backend: aarch64 fp16 gives packed f16x8, AVX2/512
gives wide f32 splits.

## Tests

[`harness/cubecl_tests.py`](../harness/cubecl_tests.py) builds the test
binaries, runs each once per path, reruns tests that were unfinished when a
binary died one process each, checks no kernel took the other path
(`CUBECL_PLIRON_LOG=<file>`), and writes `target/parity/cubecl-tests.json`.

```sh
harness/cubecl_tests.py --dir ~/code/cubecl --suite cubecl-cpu --threads 8 -- --release -p cubecl-cpu
harness/cubecl_tests.py --dir $BURN --suite burn-cpu --threads 4 -- --release -p burn-backend-tests --no-default-features --features cpu,std,fusion
```

| suite | LLVM | CLIF (final) | CLIF (first run) |
|---|---|---|---|
| `cubecl-cpu` (lib: `cubecl-core` runtime tests x f16/bf16/f32/f64, i8-i64, u8-u64, `cubecl-std`; plus `f16_*`, `persistent_cache`, `relocation`) | 1068 pass, 0 fail, 20 ignored (1453 kernels, 78 s) | 1068 pass, 0 fail, 20 ignored (1453 kernels, 52 s) | 989 pass, **79 fail** |
| `burn-backend-tests` (`cpu,std,fusion`: tensor, autodiff, cubecl, f16 variants, fusion; 8 binaries) | 2366 pass, 0 fail, 140 ignored (4288 kernels, 368 s) | 2366 pass, 0 fail, 140 ignored (4287 kernels, 1023 s) | (ran once, after the fixes) |

`cubecl-llvm` has no tests of its own. The CLIF burn run's wall time is longer
(1023 s vs 368 s) but both ran at machine load 25-110 from other jobs, and
Burn's autotune and the slower pooling/f16 kernels below weigh in; do not read it
as a compile-time number.

The 79 first-run CLIF failures were all f16 (and `bf16_conversion`), from four
bugs, all fixed in this repo with tests that fail without the fix:

| commit | bug |
|---|---|
| `78fd569` | vendored `pliron-derive`: `format_op`'s `region($n)`/`regions` directives did not pass `ctx` to the pool accessors, so no op with a region format compiled against the vendored pliron (found porting `cubecl-ir`) |
| `21efaff` | aarch64: `fvdemote_f16` to a 64-bit `f16x4` leaf (CubeCL's 4-lane f16 lines) had no ISLE rule, so every f16 x 4 kernel panicked in the JIT ("should be implemented in ISLE"). Test `pliron-clif-opt/tests/f16x4_demote_aarch64.rs` |
| `ce117a4` | aarch64: `FPUOp1::Cvt16To32`/`Cvt32To16` had opcode bits 000000/000011, i.e. `fmov h,h` and `fsqrt s,s`: **every scalar f16 widen/narrow was garbage** while the vcode text still said `fcvt`. Test `aarch64_f16_cvt_encoding.rs` checks the emitted words |
| `ec415fc` | aarch64: the packed f16 demotes (`f16x4` and the `fvdemote_f16_pair` rule) passed the *source* lane size to `fcvtn`, encoding `fcvtn v.2s,v.2d` (f64->f32) instead of `v.4h,v.4s`. Test checks both words |

Anything failing on both paths would be listed here as "not ours"; there is
none (0 failures on LLVM in either suite). cubek's own test suites were not run
(they pick wgpu unless one other runtime feature is on, and their dev-dependency
features do not forward from the command line); the cubek *benchmarks* below do
run on the CPU runtime.

## Measurements

`harness/cubecl_bench.py` (run under `lockf <heavy.lock>`; other agents share
the box, load was 6-10 during the official 3-rep runs (an earlier 5-rep run at load 13-40 agreed within 0.01 on JIT time), medians; the
per-row ratios are interleaved so they are less noisy than the absolute numbers):

```sh
K=~/code/cubek/target/release/deps
lockf $LOCK harness/cubecl_bench.py --reps 5 --cubek-samples 5 \
  --cubek-bench "reduce=$K/reduce-<hash>|CUBEK_BENCH_STRATEGIES=unit;CUBEK_BENCH_PROBLEMS=sum" \
  --cubek-bench "gemm_cpu=$K/gemm_cpu-<hash>|CUBEK_BENCH_STRATEGIES=cpu_gemm" \
  --cubek-bench "contiguous=$K/contiguous-<hash>" --cubek-bench "pool=$K/pool-<hash>"
harness/cubecl_card.py
```

### Kernel JIT time (348 kernels, both paths compile the same kernels)

| | LLVM | CLIF | CLIF/LLVM |
|---|---|---|---|
| per-kernel codegen + load, geomean | | | **0.51** (median kernel 8.0 ms vs 3.2 ms) |
| per-kernel codegen only, geomean | | | 0.50 |
| first kernel of a fresh process ("cold"), median over 9 workloads | 13.3 ms | 6.3 ms | 0.44 (63 vs 27 ms at load 13-40: LLVM's start-up cost is the load-sensitive part) |
| all 348 kernels summed | 3.02 s | 1.60 s | 0.53 |
| kernels where CLIF is slower | | 11 of 348 (3.2%) | worst 1.25x (`kernel_fp8`; bf16/f16 compute n=32, 1.13-1.2x) |

"Cold" is the first compile in a process (LLVM target init, ORC session, cold
caches); "warm" is every later one. CubeCL has no cross-process kernel cache
unless enabled in `cubecl.toml`, so each process's first kernel is a real cold
compile.

### Kernel throughput (45 rows; time ratio = LLVM rate / CLIF rate, > 1 means CLIF is slower)

Default config, 3 interleaved reps at load 6-10 (`target/parity/cubecl-measure.json`;
an earlier 5-rep run at load 13-40 gave the same picture, SPD 76). Geomean **1.35**
(card SPD 78).

| group | CLIF time / LLVM time |
|---|---|
| `compute_direct` f32 / f16 / bf16 | 1.03 / 0.90 / 1.00 (f32 ~404 GOPS, f16 ~800, bf16 ~410) |
| memory read / write / copy (0.5-1 GiB) | 0.99 / 1.01 / 0.99 (bandwidth rows are noisy: 0.4-1.2x between runs) |
| reduce `Unit` sum f32 / f16 | 0.91-1.09 / 0.98-1.01 |
| contiguous (swap) | 1.25 |
| gemm_cpu (cubek `CpuGemm`) f32 | 0.96-1.21 |
| gemm_cpu f16 | 1.21-2.04 (fast leaf ~2.0 at 512 and 1024, tile-DSL 1.2-1.55) |
| pool (`max_pool2d` fwd / bwd, `avg_pool2d`, adaptive) | 1.2-3.0: `max_pool2d_forward_deep` 2.96, `forward_resnet_init` 2.71, `backward_resnet_init` 2.29, `adaptive_avg_pool2d_bwd_global` 2.13 |

The pool rows are two lowering gaps, found by diffing the objects
(`CUBECL_PLIRON_DUMP_OBJ`, `llvm-objdump`; details in
[`history/2026-10-29-cubecl-kernels.md`](history/2026-10-29-cubecl-kernels.md)):
a `<16 x f32>` `select(fcmp ogt ..)` was split into 16 scalar `fcmp`+`csel`, and
`llvm.maxnum` became one `fmaxf` libcall per lane. Both now have a fix. They
landed default-off and are default-on since 08dd5ae (`DEFAULT_ON` in
`pliron-cfg/src/lib.rs`):

| flag | what |
|---|---|
| `PLIRON_VSELECT` (default on; `=0` off) | fuse `select(fcmp/icmp(a, b), x, y)` on vectors of 32-bit lanes (all 128-bit native leaves) into the existing `pliron.vcmp.*` + `pliron.vbitselect`, per leaf (vector `fcmp` + `bitselect`) |
| `PLIRON_FMINMAX` (default on; `=0` off) | `llvm.minnum`/`maxnum` and `llvm.minimumnum`/`maximumnum` inline instead of `fminf`/`fmaxf` calls; per native leaf on vectors |
| `PLIRON_A64_FMINMAXNM` (default on since `2d958a24`; `=0` off) | native aarch64 `a64_fminnm`/`a64_fmaxnm` (`fminnm`/`fmaxnm`): bare single instruction for IEEE 754-2008 `llvm.minnum`/`llvm.maxnum` (CubeCL `FMaxOp`/`FMinOp`, `simd_fmax`), and `fminnm v, v` sNaN quietening + `fminnm`/`fmaxnm` for IEEE 754-2019 `llvm.minimumnum`/`llvm.maximumnum` (Rust `f32::min`/`f32::max`) |
| `PLIRON_VSPLAT` (default on since `2d958a24`; `=0` off) | rewrite splat `ShuffleVectorOp` directly to `pliron.vsplat` for all native 128-bit vector types (including `f16` when `native_f16`), commute unary casts over `pliron.vsplat`, fold `fptrunc(fpext(s)) -> s`, and fold post-SROA lane extracts (eliminates 20–26 `fcvt`s/kernel in f16 GEMM and 13–20 insn splat chains in pooling) |
| `PLIRON_ELABKEEP_SIB` (opt-in `=1`, default off) | keep multi-sibling pure subtrees in their dominating ancestor inside the same loop during egraph elaboration so sibling guarded taps share one computation instead of cloning |
| `PLIRON_EDGESINK_PUSHLOAD` (default on since `96d6b98c`; `=0` off) | sink plain `notrap` non-volatile loads out of high-load (`>= 6` plain loads) blocks to the dominator-tree LCA of their use blocks (same loop depth, store/call-free intermediate paths, 1 load -> 1 load); removes 7–23 metadata spills across all 8 `pool` kernels (`pool` geomean 1.043x → **0.990x**) |

With `PLIRON_A64_FMINMAXNM` and `PLIRON_VSPLAT` default-on (`2d958a24`, 3 reps
at load 38.6–97.7; see [`history/2026-12-26-cubecl-throughput.md`](history/2026-12-26-cubecl-throughput.md)):
**f16 GEMM dropped from 1.709x to 1.052x** (fast-leaf 1t Rect 512³ `2.038x -> 0.999x`,
4t Square 1024³ `2.038x -> 0.797x`, 8t Square 1024³ `1.964x -> 0.930x`),
**max-pool forward dropped from 1.768x to 1.200x** (`max_pool2d_forward_deep`
643 → 407 insns, `resnet_init` 569 → 371 insns), object size dropped from
1.68x (Oct) / 1.455x (Dec pre-fix) to **1.352x** (377 vs 278 KB), and JIT
speed reached **0.271x** (3.7x faster than LLVM, 0/348 kernels slower).
Semantics are pinned by native M3 Max tests (`pliron-clif-opt/tests/vecsel_native.rs`:
20 tests covering all 18×18 special values including `sNaN`, plus `fma.f16x8(splat)`
regression) and IR tests (`pliron-clif-lower/tests/ir_peeps.rs`, including
`f16 -> f32 -> bf16` non-fold). Popular crates (`image`, `csv`, `httparse`,
`zstd`, `sha2`, `blake3`) are flat (`image` -0.24% after `clifpeep::vwiden_id`
accepted direct high-half `extractlane`), and `cubecl-cpu` (1068/1068) +
`burn-backend-tests` (2366/2366) pass with 0 failures on both paths.

Previous PARITY line ("f16 clif ~4x faster, bf16 inconclusive") predates the
two aarch64 f16 encoding fixes and was measured on a different host; on this
host f16 and bf16 compute are at parity.

### Memory and size

Peak RSS (`/usr/bin/time -l`), nine runs: card MEM 0.99 geomean. The runs that
are compile-dominated (`compute_direct`: 72.5 MB LLVM vs 67.9 MB CLIF; cubecl-cpu
f32 test subset on one thread: 1066 vs 1095 MB; gemm_cpu 1287 vs 1225 MB) are
within +-6%; the rest are dominated by the benchmark's buffers. Object size per
kernel: CLIF is **1.68x** LLVM's (geomean; 504 KB vs 284 KB total over 348
kernels; median 1132 vs 712 B). Not rated on the card.

### The card

`harness/cubecl_card.py`, modelled on `harness/parity.py` (rating =
100 + 50*log2(LLVM/CLIF), clamped to 0-150), writes `target/parity/cubecl.json`
(`--measure target/parity/cubecl-measure-flags.json --out cubecl-flags.json` for the flags run):

| config | SPD | CMP | COR | MEM | overall |
|---|---|---|---|---|---|
| 2026-10-29 default (flags off) | 78 (1.35x) | 148 (0.51x) | 100 | 101 (0.99x) | 103 |
| 2026-10-29 `PLIRON_VSELECT=1 PLIRON_FMINMAX=1` | 85 (1.23x) | 150 | 100 | 101 | 107 |
| 2026-12-26 Phase 1 (`bfec0181`, post-vec campaign) | 92 (1.121x) | 150 (0.359x) | 100 | 100 (1.004x) | 109 |
| 2026-12-26 Wave 1 (`2d958a24`, +`A64_FMINMAXNM` +`VSPLAT`) | 93 (1.102x) | 150 (0.271x) | 100 | 101 (0.985x) | 110 |
| 2026-12-26 Lower-load (`2a6c1cdc`, load 34–39) | 98 (1.022x) | 125 (0.707x) | 100 | 100 (1.001x) | 106 |
| 2026-12-26 Post-campaign (`ccb5ede1`, load 75–76) | 97 (1.045x) | 150 (0.282x) | 100 | 100 (1.001x) | 111 |
| 2026-12-27 `lower_to_jit_object` (`bac48fe1`, load 46–56; obj size `1.058x`) | 102 (0.976x) | 150 (0.487x) | 100 | 100 (0.999x) | 113 |
| **2026-12-27 `+ LEAF_NOFP + a0e06508` (quiet box, load 8.5–19.7; obj size `1.044x`)** | **103 (0.955x)** | **150 (0.226x)** | **100** | **100 (0.996x)** | **114** |
| 2026-12-27 latest master (`cubecl ffcd704b8`, `01e5a53a`, 36 rows, load 33.8–10.1; obj size `1.085x`) | 86 (1.211x; 0.993x on 25 steady rows) | 150 (0.277x) | 100 | 101 (0.988x) | 107 |
| 2026-12-27 latest master (`cubecl ffcd704b8`, `6b36cf88`, `+VSELECT_MASK +jitload`, 36 rows, load 18.4–9.5; obj size `1.082x`) | 90 (1.142x; 1.023x on 30 non-f16/bf16-tile-GEMM rows) | 150 (0.273x, 0/405 slower) | 100 | 102 (0.976x) | 109 |
| **2026-12-28 latest master (`cubecl ffcd704b8`, `84d0614f`, `+ALIGN16_LOCAL_A64` default-on, 36 rows, load 31.1–19.4; obj size `1.078x`)** | **97 (1.044x; `gemm_cpu` 0.981x, `reduce` 0.989x)** | **150 (0.280x, 18 µs `jitload`)** | **100** | **103 (0.965x)** | **111** |
| **2026-12-28 Linux x86-64 (`big-vps` i7-7700, `7f2d9cdc`, 36 rows, load 16.5–15.8; obj size `0.795x`)** | **91 (1.136x; `bf16` gemm `0.059x–0.069x`, 33 non-bf16 `1.472x`)** | **150 (0.244x, 31 µs ELF `jitload`)** | **100** | **102 (0.976x)** | **109** |

Follow-up `96d6b98c` (`PLIRON_EDGESINK_PUSHLOAD` default-on) further improved
the 10-row `pool` interleaved geomean from `1.043x` to **`0.990x`** (and cuts
`pool` spills by 7–23 per kernel; `cubecl-cpu` 1068/1068 pass).

weights SPD 40, CMP 25, COR 25, MEM 10. COR = (CLIF-only failures + 1) /
(LLVM-only failures + 1) over both suites = 1 (3434 tests, no failure on either
path). SPD is the throughput geomean over the 45 rows above, CMP the 348-kernel
geomean, MEM the nine-run RSS geomean. Reproduce with the commands under
[Measurements](#measurements) (`--tag default` / `--tag flags --clif-env ...`).

## What is next

- Re-verify Linux x86-64 CubeCL card once the three remaining AVX2 gaps
  documented in [`history/2026-12-28-burn-tourn-and-x64-card.md`](history/2026-12-28-burn-tourn-and-x64-card.md)
  close (`compute_direct` `3.13×`, x86 `PLIRON_VSELECT_MASK` whole-tensor
  `reduce` `3.17×`/`7.01×`, 256-bit `i32x8` `max_pool2d_bwd` `2.20×–3.28×`).
- Profile `N=64` `conv2d` (`1.30×`) from the real-application `enclosure-net`
  benchmark and track upstream Burn/CubeCL master drift.
- Upstream the `pliron` flat-pool / interned-attribute APIs (or provide a
  compatibility shim) so `docs/cubecl-burn/latest/cubecl.patch` shrinks to just
  the `jitload` + CLIF engine hook.
