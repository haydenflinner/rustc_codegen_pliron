# 2026-12-26: CubeCL JIT Kernel Compile-Latency Profile

Attribution-first profile of the CubeCL CPU JIT path (`CUBECL_PLIRON_CLIF=1`:
`scan` → `iropt::{inline, instcombine, memcpyopt, phisimp, sroa, constload}` →
`pliron-clif-lower::lower_to_object` → `OrcJit` load) at kernel scale, where
fixed per-module and per-function overheads dominate over rustc-scale
algorithmics. Correctness is already established (cubecl-cpu 1068/1068,
burn-backend-tests 2366/2366). No pass edits in this report.

---

## 1. Real CubeCL Data (`neon-arrow/target/parity/cubecl-measure.json`, 405 kernels)

Measured 2026-12-26 on Apple M3 Max (aarch64 macOS):

- Geomean `clif / llvm`: **`0.328x`** (**3.0× faster** than LLVM ORC).
- Per-kernel `clif_us` (`codegen + OrcJit load`): min **`967`**, p25 **`1,688`**,
  med **`2,260`**, p75 **`3,426`**, p95 **`11,120`**, max **`55,789`**.
- Per-kernel `llvm_us`: min `2,410`, p25 `7,053`, med `8,530`, p75 `10,020`,
  p95 `19,323`, max `78,728`.

### `codegen_us` vs `OrcJit load_us` (`total_us - codegen_us`)

| side / metric | min | p25 | med | p75 | p95 | max |
|---|---:|---:|---:|---:|---:|---:|
| CLIF `codegen_us` | 816 | 1,474 | 1,986 | 3,124 | 10,833 | 55,453 |
| CLIF `orcload_us` | 137 | 207 | **233** | 272 | 337 | 7,333 |
| LLVM `codegen_us` | 2,368 | 6,995 | 8,428 | 9,924 | 19,246 | 76,988 |
| LLVM `orcload_us` | 42 | 59 | **67** | 80 | 126 | 1,740 |

### Three anomalies visible before profiling a single pass

1. **Cold #0 kernel spike (18× warm median)**: the first kernel of every fresh
   process takes **35–51 ms** on CLIF (`compute_direct` 35.7 ms, `memory` 48.5 ms,
   `memory_read` 38.1 ms, `memory_write` 46.1 ms, `cubecl-cpu f32` 51.2 ms,
   `cubek gemm_cpu` 40.8 ms, `cubek contiguous` 37.8 ms, `cubek pool` 38.2 ms;
   outlier `cubek reduce` 478.7 ms) vs **1.99 ms** warm median.
2. **3.5× `OrcJit` load gap**: loading a CLIF `.o` into `OrcJit` takes **233 us**
   median vs **67 us** for an LLVM `.o` (11.7% of warm CLIF kernel time).
3. **`cubecl-llvm/src/cpu/jit/engine.rs` uncached setup**:
   - `clif_isa()` rebuilds Cranelift `Flags` and calls `cranelift_native::builder().finish()` on **every** kernel (no `OnceLock`).
   - `init_native()` (LLVM target initialization) is called unconditionally even when `CUBECL_PLIRON_CLIF=1`.

---

## 2. Controlled Phase & Pass Profile (5 CubeCL-shaped kernel sizes, Apple M3 Max, release)

A standalone harness (`jitprof`, deleted after measurement) drove 5 representative
`llvm`-dialect kernel modules with the exact CubeCL ABI through the exact
`compile_clif` sequence (`scan` → 6 `iropt` passes → `lower_to_object` with
`NoHost`, `PLIRON_STEPCACHE=0`, warm process, median of 25 runs):

- `tiny`: 1 block, ~25 ops (scalar load → `fmul` → `fadd` → store).
- `small_vec4`: 4 blocks, 1 counted `f32x4` loop (~70 ops).
- `med_stencil`: 4 blocks, 4× unrolled `f32x4` loop with reduction + `fcmp`/`select`.
- `large_u16`: 4 blocks, 16× unrolled `f32x4` loop.
- `huge_u48`: 4 blocks, 48× unrolled `f32x4` loop.

### 2.1 Top-Level Split (`PLIRON_STEPCACHE=0`, non-`TIMING`, median of 25)

| shape | total | `isa` | `scan` | `inl` | `ic` | `mc` | `phi` | `sroa` | `cl` | `lower` | `lower` % | bytes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **COLD #0 `tiny`** | **9,861 us** | 228 | 818 | 541 | 68 | 44 | 26 | 57 | 12 | **8,064** | 81.8% | 576 |
| `tiny` | 333 us | 3 | 10 | 9 | 1 | 0 | 0 | 1 | 0 | **305** | **91.6%** | 576 |
| `tiny` (cached ISA) | 322 us | 0 | 10 | 8 | 1 | 0 | 0 | 1 | 0 | **299** | 92.9% | 576 |
| `small_vec4` | 1,020 us | 7 | 30 | 12 | 5 | 1 | 1 | 6 | 0 | **957** | **93.8%** | 776 |
| `med_stencil` | 1,477 us | 8 | 59 | 14 | 9 | 2 | 1 | 7 | 0 | **1,373** | **93.0%** | 784 |
| `large_u16` | 4,395 us | 17 | 168 | 37 | 28 | 5 | 4 | 18 | 0 | **4,041** | **91.9%** | 1,120 |
| `huge_u48` | 10,489 us | 22 | 423 | 71 | 66 | 13 | 6 | 36 | 0 | **9,793** | **93.4%** | 2,016 |

`scan + iropt` is only **6–8%** across all sizes. Over **91.6–93.8%** is inside
`lower_to_object`. (`clif_isa()` uncached adds `3–22 us` per kernel.)

### 2.2 CLIF Pipeline vs Everything Else (`PLIRON_PIPELINE=""`, non-`TIMING`, cached ISA)

| shape | `full` | `empty_pipe` (scan+iropt+lower+emit+obj) | CLIF pipeline delta | **pipeline %** |
|---|---:|---:|---:|---:|
| `tiny` | 317 us | **109 us** | 208 us | **65.6%** |
| `small_vec4` | 996 us | **205 us** | 791 us | **79.4%** |
| `med_stencil` | 1,446 us | **376 us** | 1,070 us | **74.0%** |
| `large_u16` | 3,753 us | **798 us** | 2,955 us | **78.7%** |
| `huge_u48` | 12,120 us | **2,311 us** | 9,809 us | **80.9%** |

The minimum floor **without** the 223-step CLIF pipeline is **`109 us`** on
`tiny` and **`205 us`** on `small_vec4`. **65.6–80.9%** of cold kernel compile
latency is our CLIF pipeline.

### 2.3 Exact Per-Step Breakdown (`PLIRON_TIMING=1`, 2nd steady-state run)

*Note: `PLIRON_TIMING=1` adds ~1 ms of timer/tracing overhead across 223 steps,
so use these numbers for **relative shares** and the non-`TIMING` table above
for absolute microseconds.*

| shape | steps run | `<1 us` | `<5 us` | `*pipeline*` | `clif_sum` | outside-step overhead | `*compile*` | `emit:Egraph` | `emit:Regalloc` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `tiny` | **223** | **69** | **201** | 0.671 ms | 0.570 ms | **0.101 ms (15.1%)** | 0.202 ms | 0.073 ms | 0.050 ms |
| `small_vec4` | **223** | 28 | 124 | 1.839 ms | 1.748 ms | 0.091 ms (4.9%) | 0.472 ms | 0.198 ms | 0.113 ms |
| `med_stencil` | **223** | 31 | 125 | 1.861 ms | 1.788 ms | 0.073 ms (3.9%) | 0.428 ms | 0.177 ms | 0.100 ms |
| `large_u16` | **223** | 24 | 91 | 4.691 ms | 4.564 ms | 0.127 ms (2.7%) | 1.090 ms | 0.544 ms | 0.254 ms |
| `huge_u48` | **223** | 29 | 90 | 7.225 ms | 7.127 ms | 0.098 ms (1.4%) | 1.745 ms | 0.805 ms | 0.280 ms |

Top CLIF steps by shape (% of `*pipeline*`):
- **`tiny`**: `egraph` 6.9%, `loadfwd` 6.1%, `loadfwd2` 4.0%, `loadfwd3` 3.7%, `clifpeep` 3.1%, `egraph2` 3.1%, `jumpthread` 2.1%, `slp` 1.9%, `mergechain` 1.8%, `edgespec` 1.8%, `iconst128` 1.8%, `dse` 1.6%.
- **`small_vec4`**: `egraph2` 4.9%, `ifconv2` 4.5%, `egraph` 3.3%, `loadfwd` 3.1%, `unroll` 3.0%, `loadfwd2` 2.7%, `indvars` 2.3%, `clifpeep` 2.3%, `unroll2` 2.2%, `iconst128` 1.8%.
- **`med_stencil`**: `unroll` 4.7%, `egraph` 4.3%, `ifconv2` 4.0%, `loadfwd` 3.6%, `egraph2` 3.5%, `clifpeep` 3.2%, `unroll3` 2.4%, `unroll2` 2.1%, `slp` 2.0%, `loadfwd2` 1.9%, `indvars` 1.9%, `loadfwd3` 1.8%.
- **`large_u16`**: `unroll` 4.9%, `egraph` 4.7%, `loadfwd` 4.2%, `egraph2` 4.1%, `clifpeep` 3.7%, `unroll3` 3.3%, `loadfwd3` 3.0%, `loadfwd2` 3.0%, `ifconv2` 2.9%, `slp` 2.9%, `splink` 2.5%.
- **`huge_u48`**: **`splink` 8.0% (0.575 ms)**, `loadfwd` 6.4%, `loadfwd3` 4.9%, `loadfwd2` 4.8%, `egraph` 4.7%, `clifpeep` 4.0%, `egraph2` 3.7%, `slp` 3.6%, `unroll` 2.6%, `ifconv2` 1.8%, `unroll3` 1.8%.

---

## 3. Disproportionate Costs & Root Causes

1. **Fixed 223-step pipeline tax (huge on `tiny`/`small_vec4`)**: on a 25-op
   single-block kernel (`tiny`), **201/223 steps take `<5 us`** and **69 `<1 us`**,
   yet all 223 run, plus `~101 us` of outside-step loop/analysis bookkeeping
   (15% of `*pipeline*`).
2. **`egraph` runs 3 times per kernel (`egraph` + `egraph2` + `emit:Egraph`)**:
   `7.8–10.0%` of `*pipeline*` plus `36–50%` of Cranelift `*compile*` —
   **~22–28% of total `pipeline + compile` on every single kernel size**.
   Note from non-`TIMING` ablations: disabling `egraph`/`egraph2` makes `huge_u48`
   *slower* (`+4.8 to +5.7 ms`) because Cranelift's `emit:Egraph` then sees
   unsimplified IR, whereas disabling both drops `huge_u48` by `-2.23 ms`
   (`12.12 → 9.89 ms`).
3. **`loadfwd`×3 (`loadfwd` + `loadfwd2` + `loadfwd3`)**:
   **13.9%** of `*pipeline*` on `tiny` (a 3-load kernel) and **16.1%** on
   `huge_u48`.
4. **O(D × N) quadratic in `pliron-clif-opt/src/splink.rs:206-248`**:
   - For every sunk constant/splat `d` and every use block `b`, `splink` scans
     every instruction in `b` **twice**, allocates a `Vec<Inst>` and
     `FxHashSet<Value>`, and then scans the **entire function** for `still_used`.
   - Scales superlinearly with unroll factor: `large_u16` `0.117 ms` (2.5%) →
     `huge_u48` **`0.575 ms` (8.0%, #1 single step)**. Directly explains tail
     latency on unrolled CubeCL kernels (`pool2d_direct_n_16`/`n_64`,
     `compute_direct_n_16`).
5. **Cold-start & `OrcJit` integration overhead**:
   - `clif_isa()` rebuilds `TargetIsa` every kernel (`3–22 us`).
   - First-kernel cold spike: `9.86 ms` (`jitprof`), `35–51 ms` (real `cubecl-cpu`).
   - `OrcJit` load gap: `233 us` (CLIF) vs `67 us` (LLVM), 3.5× slower.

---

## 4. Ranked Next Fixes (for Follow-Up Task)

1. **Make `splink.rs` strictly O(N)** — track `has_def_block_use` during the
   initial scan (drops the full-function `still_used` scan), build one
   per-block `remap: FxHashMap<Value, Value>`, and rewrite each block once.
   Zero output change, removes the #1 step on large unrolled kernels.
2. **Small-kernel / single-block early-exit & JIT pipeline profile** — skip
   loop/switch/table/unroll passes when a function has 1 block or no loops,
   avoid redundant `loadfwd2`/`loadfwd3` and `egraph2` when prior pass changed
   nothing, and disable on-disk `stepcache` in CubeCL's in-memory JIT path.
   Targets the **65.6–80.9%** pipeline share (`tiny 317 → ~150 us`,
   `small_vec4 996 → ~450 us`).
3. **Cache `clif_isa()` in `OnceLock` and skip LLVM `init_native()`** on the
   `CUBECL_PLIRON_CLIF=1` path in `cubecl-llvm/src/cpu/jit/engine.rs`.
4. **Investigate the 3.5× `OrcJit` load gap (`233 us` vs `67 us`)** — compare
   Mach-O sections/relocs/symbols emitted by `cranelift-object` vs LLVM (or load
   CLIF objects without `OrcJit` LLJIT overhead).

---

## 5. Root Cause of the 3.5× `OrcJit` Load Gap (`233 us` vs `67 us`)

Emitting the exact same single-function `k_tiny` kernel (`pub extern "C" fn k_tiny(...)`,
no unwind/panic) to Mach-O arm64 with stock LLVM vs pliron/CLIF:

| property | `llvm.o` (536 B, ~67 us load) | `clif.o` (752 B, ~233 us load) |
|---|---|---|
| sections | 2 (`__text` 32 B, `__compact_unwind` 32 B) | 3 (`__text` 44 B, `__const` 12 B, `__eh_frame` 72 B) |
| `__text` relocs | 0 | 0 |
| unwind section | `__LD,__compact_unwind` (1 reloc: `ARM64_RELOC_UNSIGNED __text`) | `__TEXT,__eh_frame` (4–5 relocs incl. `ARM64_RELOC_SUBTRACTOR` pairs) |
| externs / GOT | 0 | `_rust_eh_personality` via `ARM64_RELOC_POINTER_TO_GOT` when `unwind=true` |

Even when CubeCL passes `unwind = false`, `pliron-clif-lower/src/eh/mod.rs:95-210`
(`UnwindContext::new`) still creates a System V CIE (`cie_id = Some(...)`) and emits
a full `__TEXT,__eh_frame` section with `ARM64_RELOC_SUBTRACTOR` relocations. Under
macOS `OrcJit` (JITLink), `__eh_frame` triggers `EHFrameRegistrationPlugin` (DWARF CFI
parsing, subtractor fixups, and libunwind `__register_frame` registration), whereas
LLVM emits Apple's flat 32-byte `__compact_unwind` record (no DWARF parsing). Emitting
`__const` as a separate section adds a third Mach-O section to map and protect.
Omitting `__eh_frame` for `unwind = false` kernels (or emitting `__compact_unwind`
on Mach-O) is the direct fix.

---

## 6. Drop-In Patch for `cubecl-llvm/src/cpu/jit/engine.rs`

Both `~/code/cubecl` and `~/code/cubecl-latest` have uncommitted integration edits to
`crates/cubecl-llvm/src/cpu/jit/engine.rs`, so they were left untouched. Apply in the
integration lane:

```rust
// 1. In PlironEngine::compile: move `init_native()` AFTER the CUBECL_PLIRON_CLIF check
//    (keep `init_native()` only inside the LLVM path and `from_object`).
if std::env::var_os("CUBECL_PLIRON_CLIF").is_some() {
    static NO_CACHE: Once = Once::new();
    NO_CACHE.call_once(|| pliron_clif_opt::stepcache::disable());
    return Self::compile_clif(ctx, module, kernel_name, requirements, io, keep_object);
}
init_native();

// 2. Cache `clif_isa()` in a `OnceLock` instead of rebuilding per kernel:
fn clif_isa() -> Arc<dyn cranelift_codegen::isa::TargetIsa> {
    static ISA: std::sync::OnceLock<Arc<dyn cranelift_codegen::isa::TargetIsa>> =
        std::sync::OnceLock::new();
    ISA.get_or_init(|| {
        // ... existing builder code ...
    }).clone()
}
// 3. Emit JIT object without System V `__eh_frame` / `ARM64_RELOC_SUBTRACTOR`:
//    replace `lower::lower_to_object(false, ...)` with:
let bytes = lower::lower_to_jit_object(
    false,
    lower::CtxSlot::Ref(ctx),
    &mut st,
    isa,
    kernel_name,
    &lower::NoHost,
);
```

Expected combined latency once `neon-arrow` applies §6 (against the 405-kernel
`cubecl-measure.json` baseline on Apple M3 Max, warm median `2,260 us` = `codegen_us 1,986`
+ `orcload_us 233`, min `967 us`):

- `lower_to_jit_object` drops `__TEXT,__eh_frame`, `ARM64_RELOC_SUBTRACTOR` relocs, and
  `EHFrameRegistrationPlugin` / `__register_frame` overhead, targeting closing most of
  the `233 us` vs `67 us` (`~166 us`) `OrcJit` load gap (~7% of warm median, ~17% of min).
- `OnceLock` `clif_isa()` saves `3–22 us` per kernel.
- `stepcache::disable()` removes stepcache setup/lookup on cold/first kernel; skipping
  LLVM `init_native()` removes LLVM target init from cold #0 startup (`35–51 ms` spike).
- `splink` O(N) removes the `#1` step on heavily unrolled kernels (`huge_u48` `0.575 ms`).
- Estimated combined warm median: **`~2,000–2,100 us`** (exact figure must be re-measured
  by `neon-arrow` after applying §6 to `engine.rs`), with larger percentage drops on
  tiny (`967 → ~800 us`) and unrolled kernels. The remaining dominant warm cost is the
  223-step CLIF pipeline (`65.6–80.9%` of cold `codegen_us`).

---

## 7. Repo Fixes Landed (Output-Neutral)

1. **`pliron-clif-opt/src/splink.rs`**: replaced the O(D × N) per-def rescan + full-function
   `still_used` scan with a single O(N) scan + per-block `remap`/`raw` rewrite (preserving
   `splat(iconst)` scalar operand defs via `unmoved.insert(src)`, and filtering `unmoved`
   strictly to candidate splats/constants/remat-addrs). Added regression test
   `splat_clone_keeps_scalar_const_operand_alive` (5/5 `splink` unit tests pass).
   Measured `sc0` across 5 crates (`syn -0.21G`, `regex-syntax -0.09G`, `serde-json -0.02G`,
   `num-bigint -0.01G`, `regex-automata +0.05G`).
2. **`pliron-clif-opt/src/pipeline.rs`**: added exact fixed-point `lf2_idle` gate
   (`PLIRON_LOADFWD3_GATE=1`, default-off, mirroring `PLIRON_LICM3_GATE`): skips `loadfwd3`
   only when `loadfwd2` returned `0` with unchanged `(num_insts, num_values, num_blocks)` and
   no mutating step fired in between. Verified **5/5 byte-identical (`eq=Y`)** and **5/5
   down-or-flat** with `PLIRON_LOADFWD3=1`: `regex-automata -0.12G`, `syn -0.12G`,
   `serde-json -0.04G`, `num-bigint -0.01G`, `regex-syntax -0.00G`.
3. **`pliron-clif-opt/src/stepcache.rs`**: added `pub fn disable()` in-process API for
   in-memory runtime JIT embedders (zero-overhead `AtomicBool::load(Relaxed)` check in
   `stepcache::enabled()`; affects caching only, never step selection).

---

## 8. Follow-Up Landed: Explicit JIT No-EH Path & `PLIRON_LOADFWD3_GATE` Default-On

1. **`pliron-clif-lower/src/eh/mod.rs` + `pliron-clif-lower/src/lower.rs`**:
   added explicit `emit_eh: bool` lowering input (`UnwindContext::disabled()`,
   `lower_to_jit_object`, `lower_to_object_with_eh`, `lower_module_with_eh`).
   `lower_to_object` and `lower_module` keep `emit_eh = true` unchanged so native
   non-JIT builds (including `-Cpanic=abort`) still emit unwind tables.
   Added bidirectional test `pliron-clif-lower/tests/jit_no_eh.rs` confirming
   `lower_to_object(false, ...)` still emits an unwind section while
   `lower_to_jit_object(false, ...)` omits all unwind sections, has 0 relocations,
   and produces a smaller object (`1 passed; 0 failed`).
2. **`pliron-cfg/src/lib.rs`**: flipped `PLIRON_LOADFWD3_GATE` default-on in
   `DEFAULT_ON` (keeps `PLIRON_LOADFWD3_GATE=0` off switch). Qualified across all
   14/14 `ctime-v3` inputs (`PLIRON_LOADFWD3=1`, `GATE=0` vs `GATE=1`,
   `PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`, release dylib): **14/14 byte-identical**
   (`serde-derive` proc-macro `.dylib` differed only in Mach-O linker UUID/timestamp;
   verified `.o` byte-identical via `--emit=obj`: `f9d349aa431f`), net **`-0.51G`**
   (`kernels -0.19G`, `kernels-wasm -0.06G`, `regex-syntax -0.08G`, `syn -0.11G`,
   `serde-json -0.03G`, `futures-util -0.04G`).
3. **`~/code/cubecl` and `~/code/cubecl-latest`**: left untouched (uncommitted
   `engine.rs` integration edits owned by `neon-arrow`).

