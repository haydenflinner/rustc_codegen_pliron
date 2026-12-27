# Wasm32 P0 `P::Iabs` Fix & Real-Program Gap Profiles (`2026-12-26`)

Follow-up to [`2026-12-26-wasm-real-board.md`](2026-12-26-wasm-real-board.md) (`c11c5eb7`).

## 1. P0 Miscompile Fixed: `pliron-wasm` `P::Iabs` Missing Sign Extension

- **Scope:** Strictly `wasm32`-specific (`pliron-wasm/src/lib.rs:12699`). Native ISAs are unaffected.
- **Symptom:** `image` lossless PNG round-trip mismatched LLVM on both scalar and `+simd128` (`png_len` `462,586 -> 502,625 B`, corrupted pixels, no CRC error).
- **Root cause:**
  1. Cross-decode proved pliron's encoder output was valid (`P_enc -> L_dec == -8956438952539144806` bit-exact) while pliron's decoder corrupted LLVM's valid PNG (`L_enc -> P_dec == 6298242812008029072`).
  2. Binary search over `PLIRON_PIPELINE::DEFAULT` (231 steps) isolated `k=24 (egraph)` (`k=23 clif_constload` OK, `k=24 egraph` BAD); `PLIRON_OPT_FNS=~paeth` reproduced it cleanly.
  3. `paeth::unfilter` CLIF diff showed `egraph` folding `select(x < 0, -x, x)` to `iabs.i16` (`iabs: 0 -> 72`, `select: 72 -> 24`, `isub: 120 -> 48`).
  4. `pliron-wasm/src/lib.rs` `P::Iabs` computed `s = a >> (bits - 1)` with `I32ShrS` **without** first sign-extending narrow `i8`/`i16` values (kept zero-extended on wasm32), so `-1i16` (`0xFFFF`) yielded `s = 1`, `(0xFFFF ^ 1) - 1 = 0xFFFD` (`-3`).
  5. Audited all other narrow signed ops in `pliron-wasm/src/lib.rs` (`P::Sdiv`, `P::Srem`, `P::Sshr`, `P::Cls`, `minmax_s`, `umulhi`, `smul_overflow`) — all already called `self.sext(a, w)`; `P::Iabs` was the sole omission.
- **Fix (`pliron-wasm/src/lib.rs`):** sign-extend when `t.bits() < 32` before the arithmetic shift.
- **Regression test (`tests/wasm/smoke/a.rs`, `run.mjs`, `smoke.sh`):** added `iabs_i8` and `iabs_i16` (7 assertions including `i8::MIN`/`i16::MIN` magnitudes).
  - **Failed before fix:** `iabs_i8(10, 11) = 253 (want 1)`, `iabs_i16(10, 11) = 65533 (want 1)`, `iabs_i16(5, 255) = 65286 (want 250)`.
  - **Passed after fix:** `tests/wasm/smoke.sh` green (`7/7` `iabs_*`, `peepdiff` 5 modules / 36 fns / 2,304 trials / `0` diffs, `ctors_manual` OK).
  - **Real-program verification (rebuilt via `backend_path.py`):** both scalar and `+simd128` `image` now match LLVM checksum `-2500653534321302922` (`413,098 B` / `1.12x` scalar, `424,901 B` / `1.14x` simd). Wall-time ratios were noisy under host load average `>100` (`50-132`) and should be re-timed with `--perturb=4` when quiet.

## 2. V8 CPU Profiles & `wasm2wat` Root Causes (Ranked Gaps)

Note: Machine load average was `50-132` during profiling; conclusions rely on V8 CPU profile tick shares and exact static `wasm2wat` opcode counts. `sha2` scalar (`0.841x`) is untouched.

| Rank | Crate (mode) | Hot Function(s) | V8 Tick Share / Exact `wasm2wat` Gap | Root Cause |
|---:|---|---|---|---|
| 1 | **`image` (`+simd128`)** | `png::filter::filter_internal`, `horizontal_sample`/`resize` | `filter_internal`: `75` vs `15` ticks (`5.0x`); LLVM `lines=1943 simd=303 v128.load=71 v128.store=24 i32.load=43` vs pliron `lines=1415 simd=36 v128.load=16 v128.store=8 i32.load=22`. `horizontal_sample`+`resize`+`ImageBuffer`: `238` vs `156` ticks. | **`Paeth` `chunks_exact(32)` loop stays scalar on wasm32** (see §3 below). Also note: `edgespec` dropping `44 -> 16` `load.i8x16` ops was **benign** — `vrp` had already proved the 64B-unrolled remainder loops dead (`len % 32 < 64`). |
| 2 | **`httparse` (scalar)** | `parse_headers_iter_uninit` | `443` vs `336` ticks (`78%` of total); LLVM `lines=1461 load_align1=3 load8_u_bigoff=9 load8_u_bare=20 br_table=8` vs pliron `lines=1540 load_align1=0 load8_u_bigoff=0 load8_u_bare=28 br_table=0`. | Constants `1051680` (`HEADER_NAME_MAP`) / `1051168` (`HEADER_VALUE_MAP`) stay hoisted in locals with `local.get; i32.add; i32.load8_u` (no `load_align1`, no `offset=`). Note `tools/pliron-wasm-ld/src/addroff.rs` already implements `PLIRON_WASM_ADDROFF=1` (left opt-in after an earlier `chars_mixed` `+1.0%` regression). |
| 3 | **`ripgrep` (scalar)** | `PikeVM::search_imp` | `466` vs `379` ticks (`74%` of total; `find_fwd`/`Core`/`try_find_fwd`/`Memchr2` at parity). LLVM `lines=4625 local.set/tee=353 br=126 br_table=18 mcopy=9 gget=1` vs pliron `lines=6146 local.set/tee=1097 br=235 br_table=10 mcopy=17 gget=75`. | **`3.1x` `local.set/tee` bloat** (`1,097` vs `353`), `1.9x` `br`, `1.9x` `memory.copy`, and `75x` `global.get` vs `1x`. |
| 4 | **`zstd` (scalar)** | `FSETable::next_state`, `HuffmanDecoder::next_state`, `RingBuffer::extend_from_within_unchecked`, `FSEDecoder::update_state` | `extend_from_within_unchecked`: `496` vs `842` lines (`mcopy 5` vs `10`). `update_state`: `83` vs `112` lines (`i64.eqz 0` vs `2`). `FSETable::next_state` (`94` lines) & `HuffmanDecoder::next_state` (`119` lines, `i64.eqz=2`) kept out-of-line. | Cross-CGU inlining rejection (`external (no body in this CGU)`), duplicated `memory.copy` (`10` vs `5`), and extra `i64.eqz` branches. |

## 3. Opt-In Fix Landed: `PLIRON_VEC_TRIPLIN_CFG=1` (`filter_internal` `Paeth` Vectorization)

### Mechanism
In standalone `png-0.17.16` `filter_internal` (`+simd128`):
- `default` (`PLIRON_VEC_SHORTUNROLL=1` on): `lines=1442 simd=36 v128.load=16 v128.store=8 bitselect=0`.
- `aarch64` (same source): `final` has **`30` `load.i8x16`** with `Paeth` vectorized (`block647`: `8 load.i8x16`, `umax=6`).
- `PLIRON_REMARKS` showed `wasm32` rejected 4 loops with **`trip <= 33 below one vector group`**, whereas `PLIRON_VEC_WASM_UNROLL=2` eliminated all 4 rejections and jumped `filter_internal` to `lines=1705 simd=99 v128.load=26 v128.store=10 bitselect=10`. (Global `PLIRON_VEC_WASM_UNROLL=2` stays opt-in because it regresses tight 1-op loops like `k_sum_u32`/`k_dot_i32` ~`1.9x`; see `docs/history/2026-12-26-wasm-simd.md`.)
- Root cause: `bcheck` inserted single-predecessor guard block `block1067(v5206: i32, ...)` forwarding `v4980 = 0` into `Paeth`'s `CHUNK_SIZE = 32` loop `block1068` (and the same shape for `Avg`'s `block1076`). `loopvec::plan` called `trip_eval(func, &iters)` → `ins_eval_lin(func, &iters)` **without `cfg`**, so it could not look through `block1067`'s single-predecessor param via `fwd_param`. `trip_eval` returned `None`, leaving `t = 0` and preventing `SHORTUNROLL` from shrinking `unroll` from `4 -> 2`.

### Change (Default-Off per `AGENTS.md` Rule 2)
- `pliron-clif-opt/src/loopidiom.rs`: factored `ins_lin_cfg(func, Option<&ControlFlowGraph>, e, depth)` and added `ins_eval_lin_cfg(func, cfg, e)` using existing `fwd_param`.
- `pliron-clif-opt/src/loopvec.rs`: gated `SHORTUNROLL`'s constant trip check on `PLIRON_VEC_TRIPLIN_CFG=1`.
- Unit test: `pliron-clif-opt/tests/vec_triplin_cfg.rs` (`=0` stays scalar, `=1` vectorizes with `load.i8x16` + verifier + `diffcheck`).

### Verification (Standalone `filter_internal`, `wasm32-unknown-unknown +simd128`)

| Variant | `wat` lines | SIMD ops | `v128.load` | `v128.store` | `v128.bitselect` |
|---|---:|---:|---:|---:|---:|
| Default (`PLIRON_VEC_TRIPLIN_CFG=0`) | `1,442` | `36` | `16` | `8` | `0` |
| `PLIRON_VEC_WASM_UNROLL=2` | `1,705` | `99` | `26` | `10` | `10` |
| **`PLIRON_VEC_TRIPLIN_CFG=1`** | `1,727` | **`109`** | **`30`** | **`12`** | **`10`** |

- `PLIRON_VEC_TRIPLIN_CFG=1` passes `PLIRON_VERIFY=full` cleanly and eliminates all 4 `trip <= 33 below one vector group` remarks while matching `aarch64`'s `30` vector loads without changing global `UNROLL=4`.
- **Next step:** run a quiet-machine `--perturb=4` sweep of `PLIRON_VEC_TRIPLIN_CFG=1` on `target/wasm-pop` (especially `image +simd128` and `sha2` scalar preservation) and native held-out exact counts before considering flipping it to `DEFAULT_ON`.
