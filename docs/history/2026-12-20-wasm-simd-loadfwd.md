# 2026-12-20 — Wasm `simd128` Stack-Bouncing Investigation & `PLIRON_VEC_LOADFWD`

Following `PLIRON_UNREACH_PHICMP` (`aca3936b`), wasm32 is in the winning column
at **0.932× LLVM geomean** (`--perturb=8`). The question for the `simd128`
stack-bouncing work is how far that lead extends.

## 1. Audit Headline (`simd_add_mul` / `simd_dot_sum` / `simd_swizzle_mask`) — Already Fixed by `d6103fdc`

The `2026-12-20-wasm-parity-audit.md` report saw a 48–64 B `__stack_pointer`
frame and `3.25–4.0×` `v128` ops on `simd_add_mul` / `simd_dot_sum` /
`simd_swizzle_mask`. Reproducing with the stale `target/release` dylib
(built Dec 19 20:53) versus `target/debug` at `aca3936b` isolated the cause:

- **Pre-`d6103fdc` (`target/release`, Dec 19 20:53)**: `wasm32` `simd128` fell
  into `tf::OTHER`, where `inline_ok` returned `false`. The inliner refused to
  inline `core::arch::wasm32` wrappers (`v128_load`, `f32x4_add`, `f32x4_mul`,
  `v128_store`), leaving them as `sret` calls passing every `v128` through
  `[sp+0/16/32/48]`.
- **At `aca3936b` (with `d6103fdc`)**:
  - `simd_add_mul`: `0` `sp` refs, `6` `v128` ops (matches LLVM).
  - `simd_dot_sum`: `0` `sp` refs, `7` `v128` ops (matches LLVM).
  - `simd_swizzle_mask`: `0` `sp` refs, `1` `v128` op (matches LLVM).

## 2. Real Remaining `sp` Bouncing at `HEAD` (`tests/wasm/simd/lib.rs`)

15 of 28 exports in `tests/wasm/simd/lib.rs` still allocated 16–96 B
`__stack_pointer` frames for **mixed scalar/vector stack-slot round-trips**:

1. **Scalar/sub-vector stores → 128-bit vector load** (`arch_f32x4`,
   `arch_i32x4`, `arch_shuffle`, `ops_f64`, `ops_float`, `psimd_f32`,
   `ops_i64`): e.g. `f32 @ 0`, `f32 @ 4`, `f32x2 @ 8` (SLP packed lanes 2–3)
   feeding `load.f32x4 @ 0`.
2. **128-bit vector store → scalar loads** (`ops_i64`, `psimd_cmp_select`,
   `psimd_i16_sat`, `ops_bits`, `ops_cast`, `ops_int`, `ops_sat`,
   `ops_shuffle`): e.g. `store.i64x2` feeding `load.i64 @ 0` and `@ +8`.

## 3. Fix: Default-Off `PLIRON_VEC_LOADFWD=1` (`pliron-clif-opt/src/loadfwd.rs`)

Added two `Fwd` variants behind `PLIRON_VEC_LOADFWD=1` (little-endian only,
guarded against big-endian loads and stores via `has_big_endian_store`):

- `Fwd::VecExtract { v, lane, mty, signed }`: forwards scalar `load`,
  `uloadN`, and `sloadN` from an aligned lane of an available 128-bit vector
  store via optional `bitcast` + `extractlane` (+ extend). Checked ahead of
  `join_src` so `load.i64` extracts directly instead of re-joining two earlier
  extracted `i32` lanes.
- `Fwd::VecBuild(VecBuildPlan)`: forwards a 128-bit vector load from contiguous
  scalar or sub-vector entries in `av` (`splat` + `insertlane`, extracting lanes
  from sub-vectors like `f32x2`), or from two 64-bit halves (`Pair64` ->
  `splat` + `insertlane 1` + `bitcast`).

## 4. Results (`tests/wasm/simd/lib.rs`, `run_simd.mjs` vs stock LLVM)

- **All 38 runtime checks PASS** (`wasm simd OK`) with `PLIRON_VEC_LOADFWD=1`
  alone and combined with `PLIRON_VSIMD_FMINMAX=1`.
- **Module size**:
  - Default `aca3936b`: `14,188 B`
  - `PLIRON_VSIMD_FMINMAX=1`: `13,948 B` (`-240 B`)
  - `PLIRON_VEC_LOADFWD=1`: **`13,734 B` (`-454 B`, `-3.2%`)**
  - Both together: **`13,490 B` (`-698 B`, `-4.9%`)**
- **11 of 15 `sp`-using functions drop to `sp=0`** (no frame allocation):
  - `arch_f32x4`: `41/3/13 -> 29/0/12`
  - `arch_i32x4`: `56/3/15 -> 44/0/14`
  - `arch_shuffle`: `39/3/11 -> 27/0/10`
  - `ops_f64`: `107/3/22 -> 94/0/23`
  - `ops_float`: `192/3/38 -> 178/0/41`
  - `ops_i64`: `63/3/13 -> 44/0/15`
  - `psimd_cmp_select`: `84/3/9 -> 63/0/12`
  - `psimd_f32`: `67/3/20 -> 56/0/19`
  - `psimd_i16_sat`: `159/3/5 -> 131/0/18`
  - `ops_int`: `571/3/49 -> 583/0/91`
  - `ops_sat`: `517/3/12 -> 562/0/72`
- Remaining 4 `sp=3` functions: `ops_i32` / `ops_bits` keep a slot because it
  escapes into the cold panic formatter call (`PLIRON_ESC_TRAP`); `ops_cast`
  uses 64-bit `v128.load64_zero` vectors; `ops_shuffle` retains a slice/array
  scratch frame.

## 5. Verification

- `cargo test -p pliron-clif-opt --test loadfwd_vec` — `5/5` passed (all
  differentially checked via `clif-check` interpreter; covers `VecExtract`,
  mixed scalar+sub-vector `VecBuild`, `Pair64` -> `i32x4`, direct-lane
  preference over `join_src`, and big-endian skip).
- `cargo test -p pliron-clif-opt --test loadfwd_srccopy` — `6/6` passed.
- `PLIRON_VEC_LOADFWD=1 python3 harness/gate.py --only wasm` — passed
  (`2` jobs, `25.4s`).

## 6. Follow-up

- Replay `PLIRON_VEC_LOADFWD=1` on `big-vps` 5,428-fn `std` corpus with
  `PLIRON_VERIFY=full` before flipping default-on (and check native runtime/size
  on `ops_int`/`ops_sat`-like `i8x16`/`i16x8` loops).
- Note on `ops_i32`: `to_array()` emits `bor(uext(a), shl(uext(b), 32))` in IR
  which later gets `ushr 32; ireduce.i32` after `loadfwd` (outside
  `PLIRON_VEC_LOADFWD`'s scope).
