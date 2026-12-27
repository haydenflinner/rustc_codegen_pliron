# 2026-12-27: `PLIRON_OMIT_EH` Unwind-Table Gating & `PLIRON_A64_LEAF_NOFP` Tier 1 Leaf FP Omission (CubeCL Card 114)

Implemented and shipped both general pliron-side size/codegen fixes default-on (with `=0` off switches and regression tests), verified against `harness/gate.py`, `cubecl-cpu` (1,068/1,068), and a quiet-box full 45-row / 348-kernel CubeCL parity card.

---

## 1. `PLIRON_OMIT_EH` — Non-JIT Unwind-Table Gating (`src/cgupool.rs`, `src/lib.rs`, `src/cgucache.rs`)

### Semantics audited against stock `rustc` (`nightly-2026-12-19`)

Stock `rustc` target specs differ on `default_uwtable` / `requires_uwtable`:
- `aarch64-apple-darwin`, `aarch64-unknown-linux-gnu`, `thumbv7em-none-eabihf`: `default_uwtable = false`, `requires_uwtable = false` (`-Cpanic=abort` omits `__eh_frame`/`.eh_frame` by default).
- `x86_64-unknown-linux-gnu`: `default_uwtable = true` (`-Cpanic=abort` keeps `.eh_frame` for backtraces; `-Cpanic=abort -Cforce-unwind-tables=no` omits it).
- `x86_64-pc-windows-msvc`: `requires_uwtable = true`, `default_uwtable = true` (always keeps `.pdata`/`.xdata`).
- **Critical `-Cpanic=unwind -Cforce-unwind-tables=no` edge case**: `sess.must_emit_unwind_tables()` returns `false` there, but LLVM still emits `__eh_frame` + `__gcc_except_tab` on functions with landing pads (`Drop` cleanups) while omitting `uwtable` only on `nounwind` functions. Because `pliron-clif-lower`'s `emit_eh` is per-CGU, gating on `unwind || sess.must_emit_unwind_tables()` ensures `-Cpanic=unwind` ALWAYS keeps unwind tables and working `Drop` unwinding, while matching stock `rustc` on every `-Cpanic=abort` / `-Cforce-unwind-tables` / target combination:

| Flags / Target | `unwind` | `must_emit_unwind_tables()` | `emit_eh` (`PLIRON_OMIT_EH=1`) | Matches stock `rustc` |
|---|---:|---:|---:|---|
| `-Cpanic=unwind` (any `-Cforce-unwind-tables`) | true | true/false | **true** | Yes (unwinding + `Drop` intact) |
| `-Cpanic=abort` (`aarch64-apple-darwin` / `aarch64-linux` / `no_std`) | false | false | **false** (`0 B` `__eh_frame`) | Yes |
| `-Cpanic=abort -Cforce-unwind-tables=yes` | false | true | **true** | Yes |
| `-Cpanic=abort` (`x86_64-linux-gnu`, `default_uwtable=true`) | false | true | **true** | Yes |
| `-Cpanic=abort -Cforce-unwind-tables=no` (`x86_64-linux-gnu`) | false | false | **false** (`0 B` `.eh_frame`) | Yes |
| `-Cpanic=abort -Cforce-unwind-tables=no` (`x86_64-windows-msvc`, `requires_uwtable=true`) | false | true | **true** (`.pdata`/`.xdata`) | Yes |

### Implementation & measured impact

- `CrateCfg` (`src/cgupool.rs`) computes `emit_eh = unwind || sess.must_emit_unwind_tables() || !env_is("PLIRON_OMIT_EH", "1")`, hashes it in `src/cgucache.rs::cfg_hash`, passes `unwind_info = emit_eh` to `build_isa` (`src/lib.rs`, skipping `MachBuffer` `UnwindInst` recording too), and calls `lower::lower_to_object_with_eh(cfg.unwind, cfg.emit_eh, ...)`.
- Native `rustc` check on `tests/ehomit/main.rs` (`-O -Ccodegen-units=1 --emit=obj`):
  - `PLIRON_OMIT_EH=0` (`-Cpanic=abort -Cforce-unwind-tables=no`): `1,592 B` (`__eh_frame = 168 B`)
  - `PLIRON_OMIT_EH=1` (`-Cpanic=abort -Cforce-unwind-tables=no` and macOS `-Cpanic=abort`): **`1,264 B` (`__eh_frame = 0 B`, `-328 B` = `-20.6%`, smaller than stock `rustc`'s `1,392 B`)**
  - `PLIRON_OMIT_EH=1` (`-Cpanic=unwind`): `2,104 B` (`__eh_frame = 184 B`; `Drop` unwinding verified against stock)
- Regression test: `test.sh` stanza `ehomit` (`tests/ehomit/main.rs`) checks all five cases (`unwind`, `unwind + force-unwind-tables=no`, `abort + force-unwind-tables=no` on/off, `abort + force-unwind-tables=yes`, plus end-to-end 10-arg leaf execution).

---

## 2. `PLIRON_A64_LEAF_NOFP` — Tier 1 AArch64 Leaf Frame-Pointer Omission (`vendor/cranelift-codegen/src/isa/aarch64/abi.rs`)

### ABI & Cranelift ownership check

- **Decision owner**: Cranelift's own `AArch64MachineDeps::compute_frame_layout` (`abi.rs:1615`) forced `setup_area_size = 16` whenever `incoming_args_size > 0` under a stale comment claiming stack arguments were FP-relative (`emit.rs:95–116` `mem_finalize` and `emit.rs:5139` `pair_ldp_stp` already address `AMode::IncomingArg` strictly via `sp`).
- **ABI & unwinding safety**: AAPCS64 and Apple's Darwin ARM64 ABI require a frame record (`x29`/`x30`) only on **non-leaf** functions (`function_calls == FunctionCalls::Regular`, untouched) and explicitly permit omitting it on leaf functions (`FunctionCalls::None`, which make no calls and therefore cannot propagate panics/unwinds). For frameless leaves (`clobber_size == 0`, `fixed_frame_storage_size == 0`, `outgoing_args_size == 0`, `!uses_lr`, `tail_args_size == incoming_args_size`), `sp` never moves and no registers are saved, so the AArch64 CIE (`CFA = sp + 0`) remains exact without emitting any `UnwindInst`s. Explicit `-Cforce-frame-pointers=yes` / `PLIRON_OMIT_FP=0` (`flags.preserve_frame_pointers()`) and `CallConv::Winch` remain untouched.
- **Covers both `apple_aarch64`/`system_v` AND `tail`**: Rust internal functions use `CallConv::Tail` (>6 args spill to stack); on true leaves (`FunctionCalls::None`), `gen_epilogue_frame_restore` pops `tail_args_size` cleanly via `add sp, sp, #N` without needing a frame record, so Tier 1 transfers to native AArch64 `rustc` code as well as CubeCL's 9-arg kernels.
- **Tier 2 scope (not implemented yet)**: leaves with `clobber_size > 0 || fixed_frame_storage_size > 0` (`121/261` = `46.4%` of CubeCL leaves, `~1.8 KB`) require ~80–120 LOC across `abi.rs` (`flat_save_slots`) and `vendor/cranelift-codegen/src/isa/unwind/systemv.rs:174` (which currently hardcodes x86-64's `cfa_offset = 8` instead of AArch64's `0` when `StackAlloc` runs without `DefineNewFrame`).

### Isolated measurement & regression test

- **Isolated A/B (`PLIRON_A64_LEAF_NOFP=0` vs `=1` on identical CubeCL binary, 296 kernels)**:
  - Changed kernels: **`140 / 296`** (`100.0%` of Tier-1 leaves)
  - Instructions: `32,923 -> 32,363` (**`-560` insns = `-2,240 B` `__text`**, exact 100% match to prediction)
  - Object bytes: `244,056 -> 241,816 B` (**`-2,240 B`**, `-0.92%`)
  - Kernels emitting `stp x29, x30`: `296/296 -> 156/296` (`-140` eliminated)
- **Regression test**: `pliron-clif-opt/tests/a64_leaf_nofp.rs` (self-re-execs with `=0` and `=1`, covering `apple_aarch64` 10-arg leaf, `tail` 10-arg leaf, non-leaf keeping FP/LR, `preserve_frame_pointers=true` keeping FP/LR, and valid `UnwindInfo::SystemV`), plus end-to-end 10-arg leaf execution & disassembly check in `test.sh` stanza `ehomit`.

---

## 3. Quiet-Box CubeCL Parity Card (Card **114**, Load `8.5 → 19.7`)

Measured on `target/cubecl-recheck` (`6690bab9`, combining `lower_to_jit_object`, `PLIRON_A64_LEAF_NOFP=1`, and `helium-hd`'s `a0e06508` CubeCL `bf16`/`f16`/`copy_perpendicular` fixes):

| Metric | `ccb5ede1` (`lower_to_object`) | `bac48fe1` (`lower_to_jit_object`) | **`6690bab9` (`+ LEAF_NOFP + a0e06508`, quiet box)** |
|---|---:|---:|---:|
| **Overall card** | **111** | **113** | **114** |
| **SPD (45 rows)** | `97` (`1.045x`) | `102` (`0.976x`) | **`103` (`0.955x` — 4.5% faster than LLVM; 26/45 rows faster)** |
| **CMP (348 kernels)** | `150` (`0.282x`, `1/348` slower) | `150` (`0.487x`) | **`150` (`0.226x` — 4.42× faster, `0/348` slower; `935.5` vs `3,408.4 ms`)** |
| **ORC JIT load median** | `258 µs` vs `215 µs` (`1.20x`) | `242` vs `246.5 µs` (`0.98x`) | **`160 µs` vs `198 µs` (`0.808x`)** |
| **COR (`cubecl-cpu`)** | `100` (`1,068/1,068`, `39 s` vs `53 s`) | `100` (`1,068/1,068`, `40 s` vs `51 s`) | **`100` (`1,068/1,068`, `19 s` vs `35 s`, 0 failures)** |
| **MEM (9 runs)** | `100` (`1.001x`) | `100` (`0.999x`) | **`100` (`0.996x`)** |
| **Object size geomean (348 kernels)** | `1.3255x` (`376.5 KB`, `21/348 <= LLVM`) | `1.0578x` (`309.5 KB`, `139/348 <= LLVM`) | **`1.0444x` (`305.7 KB` vs `284.4 KB` = `1.0748x` sum; `165/348` = `47.4% <= LLVM`)** |

Per-group SPD on quiet box (`load 8.5 → 19.7`): `gemm_cpu` (24 rows) **`0.8685x`**, `compute_direct` (3 rows) **`0.9541x`**, `memory_write` **`0.989x`**, `memory` **`1.007x`**, `memory_read` **`1.023x`**, `reduce` (4 rows) **`1.068x`**, `contiguous` (1 row) **`1.091x`** (down from `1.440x` via `a0e06508`), `pool` (10 rows) **`1.115x`**.

---

## 4. Gate Verification & Warm Harness

- Full `harness/gate.py` run with `PLIRON_OMIT_EH=1 PLIRON_A64_LEAF_NOFP=1`: **202/203** passed on `518cdb93` (only failure was pre-existing `loadfwd_trivial_params`, resolved upon rebasing onto `28f7ec53`), followed by a clean default-on gate run after flipping both knobs default-on.
- `target/cubecl-recheck/{cubecl,cubek}` remains built and warm for upcoming `neon-arrow` Burn end-to-end verification.
