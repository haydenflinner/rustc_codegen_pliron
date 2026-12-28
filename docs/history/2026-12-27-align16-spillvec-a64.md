# 2026-12-27: Eliminating Tile-DSL `CpuGemm` `f16`/`bf16` Scratch-Slot Spills (`PLIRON_ALIGN16_LOCAL_A64`)

Measured on Apple M3 Max against latest-master CubeCL/CubeK (`cubecl ffcd704b8`, `cubek b5c1f785`) in isolated `--shared` clones `target/{cubecl,cubek}-latest-hd` (`CUBEK_BENCH_SAMPLES=5`, `stable` host, CLIF JIT).

---

## 1. Root Cause Answers

1. **Where does the over-aligned 32-byte `x19 = (sp + 31) & !31` slot come from?**
   - **Not** an `AllocaOp` — the CLIF dump of `unit_composition_kernel_ea_f32_el_f16_er_f16_e_f16_vo_8_0f86d4dc` shows **4× `explicit_slot 64, align = 16`** emitted by **`pliron-clif-lower/src/lower.rs::spill_vec`** (`ExtractElementOp` with a dynamic induction-variable index `k = 0..8` on an `<8 x f32>` vector produced by `fvpromote_f16_{lo,hi}`).
   - `spill_vec` calls `self.slot(32, 32)`, which (because Cranelift frames are 16-byte aligned) emits:
     ```clif
     ss0 = explicit_slot 64, align = 16
     v371 = stack_addr.i64 ss0
     v373 = iadd v371, 31
     v375 = band v373, -32
     store notrap aligned v369, v375
     store notrap aligned v370, v375+16
     ```
   - (`cubecl-llvm/src/cpu/f16_evaluation.rs::hold_in_f32` also sets `alignment = wide_ty.align(ctx)` = 32 on widened local `AllocaOp`s, and `lower.rs:9548` already had `PLIRON_ALIGN16_LOCAL` for that exact `AllocaOp` pattern — gated strictly on `self.st.target.is_x64()`.)
2. **Why did the 64+ dead stores survive `slotprom`, `loadfwd`, and `dse`?**
   - Even after `unroll` turned `k` into constants `0..7`, `loadfwd` forwarded the scalar reads, and `slotmerge` collapsed `ss0..ss3` into one `ss0`, the `band(iadd(stack_addr ss0, 31), -32)` round-up kept the slot pointer opaque to `slotprom` and `dse`.
3. **Was the `40 vs 8 fcvtl/fcvtl2` gap a separate sub-genus?**
   - **No** — it was a direct consequence of #2. Because the dead `store`s survived into the inner K-loop, all 32 widened A-tile vectors stayed live (`40 fcvtl + 40 fcvtl2`, `116–119` spills, `880 B` frame vs LLVM's `144 B` frame).

---

## 2. Fix (`PLIRON_ALIGN16_LOCAL_A64=1`, opt-in AArch64)

In `pliron-clif-lower/src/lower.rs`:
1. **`AllocaOp` (L9548):** allow non-escaping over-aligned (`>16 B`) local allocas on AArch64 under `PLIRON_ALIGN16_LOCAL_A64=1` (matching existing default-on `PLIRON_ALIGN16_LOCAL` on x86-64 via `alloca_safe_align16`).
2. **`spill_vec` (L10984):** cap alignment of this compiler-internal, non-escaping scratch slot at `16` bytes on AArch64 under `PLIRON_ALIGN16_LOCAL_A64=1`, using `MemFlagsData::new().with_notrap()` (clearing `aligned`). Every AArch64 NEON leaf is `<= 16` bytes and every scalar element load is `<= 8` bytes, so 16-byte alignment is exact for all accesses. (x86-64 `spill_vec` is left unchanged pending its own sweep.)

Regression tests: `pliron-clif-lower/tests/align16_local_a64.rs` (3 tests: non-escaping `AllocaOp` drops realign + dead vector stores, escaping `AllocaOp` preserves dynamic realign, `spill_vec` dynamic `extractelement` on `<8 x f32>` drops realign; both positive cases verified to fail under `PLIRON_ALIGN16_LOCAL_A64=0`).

---

## 3. Latest-Master `gemm_cpu` Results (`CpuGemm (tile-DSL CPU)`)

| Problem | `llvm` | `base` (`=0`) | `PLIRON_ALIGN16_LOCAL_A64=1` | Speedup vs `base` | Ratio vs `llvm` |
|---|---:|---:|---:|---:|---:|
| `b=2 1024³ [f16]` | `21.23 ms` | `40.85 ms` (`1.92×`) | **`19.68 ms`** | **2.08×** | **`0.93×`** |
| `b=2 1024³ [bf16]` | `25.26 ms` *(20.91 ms quiet)* | `40.27 ms` (`1.59×`) | **`19.44 ms`** | **2.07×** | **`0.77×`** *(`0.93×` quiet)* |
| `b=1 512³ [f16]` | `1.35 ms` | `2.56 ms` (`1.90×`) | **`1.21 ms`** | **2.11×** | **`0.90×`** |
| `b=1 512³ [bf16]` | `1.35 ms` | `2.62 ms` (`1.94×`) | **`1.28 ms`** | **2.05×** | **`0.95×`** |
| `b=1 1536³ [f16]` | `37.25 ms` | `73.83 ms` (`1.98×`) | **`32.78 ms`** | **2.25×** | **`0.88×`** |
| `b=1 1536³ [bf16]` | `36.47 ms` | `76.27 ms` (`2.09×`) | **`32.76 ms`** | **2.33×** | **`0.90×`** |

### Static AArch64 Object Counts (`unit_composition_kernel_..._vo_8_*`)

| Kernel | `llvm` | `base` (`=0`) | `PLIRON_ALIGN16_LOCAL_A64=1` |
|---|---:|---:|---:|
| `f16_vo_8_0f` | `356i / 29sp` (`fcvtl:8, fcvtl2:8, str:16`) | `569i / 116sp` (`realign=1, fcvtl:40, fcvtl2:40, str:69`) | **`346i / 59sp` (`realign=0, fcvtl:12, fcvtl2:12, str:4`)** |
| `f16_vo_8_b8` | `337i / 26sp` (`fcvtl:8, fcvtl2:8, str:15`) | `557i / 112sp` (`realign=1, fcvtl:40, fcvtl2:40, str:69`) | **`326i / 56sp` (`realign=0, fcvtl:12, fcvtl2:12, str:4`)** |
| `bf16_vo_8` (1) | `356i / 29sp` (`str:16`) | `661i / 119sp` (`realign=1, str:72`) | **`442i / 62sp` (`realign=0, str:4`)** |
| `bf16_vo_8` (2) | `337i / 26sp` (`str:15`) | `638i / 121sp` (`realign=1, str:72`) | **`416i / 56sp` (`realign=0, str:4`)** |

*Every `str` count dropped `69–72 → 4` (−94%), `realign` dropped `1 → 0` on 4/4 kernels, `fcvtl`/`fcvtl2` dropped `40/40 → 12/12` (−70%), and both `f16` kernels are now **strictly smaller than LLVM** (`346i < 356i`, `326i < 337i`).*

---

## 4. `popular-10` Callgrind No-Regression Sweep (`aarch64-unknown-linux-musl`, `--iters 1`)

| Crate | `llvm` | `base` (`=0`) | `PLIRON_ALIGN16_LOCAL_A64=1` | Delta | Checksum |
|---|---:|---:|---:|---:|---|
| `arrow` | `866.96M` | `868.31M` (`1.0016×`) | `868.31M` (`1.0016×`) | `0.00M` | exact |
| `blake3` | `122.16M` | `144.04M` (`1.1791×`) | **`144.03M` (`1.1790×`)** | **`−0.01M`** | exact |
| `csv` | `1090.29M` | `1104.69M` (`1.0132×`) | `1104.69M` (`1.0132×`) | `0.00M` | exact |
| `httparse` | `100.42M` | `101.98M` (`1.0155×`) | `101.98M` (`1.0155×`) | `0.00M` | exact |
| `image` | `254.33M` | `237.76M` (`0.9348×`) | `237.76M` (`0.9348×`) | `0.00M` | exact |
| `rayon` | `78.93M` | `83.40M` (`1.0567×`) | `83.40M` (`1.0567×`) | `0.00M` | exact |
| `ripgrep` | `593.91M` | `586.37M` (`0.9873×`) | `586.37M` (`0.9873×`) | `0.00M` | exact |
| `sha2` | `30.14M` | `35.09M` (`1.1642×`) | `35.09M` (`1.1642×`) | `0.00M` | exact |
| `tokio` | `275.11M` | `275.58M` (`1.0017×`) | `275.58M` (`1.0017×`) | `0.00M` | exact |
| `zstd` | `496.71M` | `479.32M` (`0.9650×`) | `479.32M` (`0.9650×`) | `0.00M` | exact |

Zero regressions (10/10 checksums exact, `blake3 −0.01M`, 9/10 exact `0.00M`). Ready to flip `PLIRON_ALIGN16_LOCAL_A64` default-on in a separate commit per `AGENTS.md` Rule 2; x86-64 `spill_vec` align-16 capping is queued separately pending its own sweep.
