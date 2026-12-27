# x86-64 vectorization gap taxonomy: `paeth` bytes 1–2 `i16x8`, `total_cmp` `min/max`, `arrow_string::length`

Date: 2026-12-26
Base: `8f01caec` (`origin/main`)
Inspected binaries (static non-PGO LLVM on `big-vps`):
- `/root/pliron-hd/target/x64pop/image/llvm/release/popular-image` (`llvm.2.icallgrind`)
- `/root/pliron-hd/target/x64pop/arrow/llvm/release/popular-arrow` (`llvm.2.icallgrind`)

## Executive verdict

These are **three distinct shapes**, not one widening-pattern mechanism — and
two of the three are **tractable increments** inside `pliron-clif-opt/src/slp.rs`
(plus one small SSE2 lowering rule), while only the third touches `loopvec`'s
control-flow/sliding-window model:

| # | Kernel | x64 gap (`x2`) | Pass | Shape class | Difficulty |
|---:|---|---:|---|---|---|
| 1 | `png::filter::paeth::unfilter` bytes 1–2 | `~6–9M` (`57.18M` vs `48.18M`) | `slp.rs::run_acc` | 2-lane partial `i16x8` loop-carried SLP + byte-pair widen/narrow | **Tractable increment** (all `i16x8` ops already baseline SSE2) |
| 2 | `arrow_arith::aggregate::min/max` (`f64` nullable) | `+1.18M` (`43.48M` vs `42.30M`) | `slp.rs` `cmp64` + `x64/lower.isle` | Existing `PLIRON_SLP_ACC_SEL` gated off by `cmp64 = !x64` | **Small increment** (already beats LLVM on AArch64!) |
| 3 | `arrow_string::length` (256k) | `+2.39M` (`2.88M` vs `0.49M`, `5.86x`) | `loopvec.rs` | `windows(2)` sliding-window `i32x4` `psubd` + dual-exit `TrustedLen` | **Architectural** (distinct loop-CFG + shift-carry shape) |

## 1. `png::filter::paeth::unfilter` bytes 1–2 (`i16x8`)

### What LLVM actually emits (`0x5c380..0x5c453`, `48,184,120` x2, `942,820` iters)

- **Byte 0 (`5c380..5c3b6`, 16 insns)**: scalar (`movzbl`, `lea` ×3, `sub`, `cmp`/`cmov`, `add`, `movb`).
- **Bytes 1–2 (`5c3ba..5c437`, 30 insns)**: 2-lane `i16x8` **intra-iteration SLP** packed into the low 2 `i16` lanes of `xmm` (upper 6 lanes unused):
  - `movdqa %xmm3, %xmm4; pmullw %xmm1, %xmm4` (`c_bpp * 3` recomputed inside the loop — no hoisted `c_bpp_x3` param).
  - `movzwl 0x1(%rcx,%rdx,1); movd; movzwl 0x1(%rsi,%rdx,1); movd; punpcklbw %xmm0` (2-byte load + zero-extend `u8 -> i16`).
  - `paddw; psubw; pminsw; pmaxsw` + 2× `(pcmpgtw; pand; pandn; por)` (`filter_paeth_stbi`).
  - `packuswb %xmm4, %xmm4; paddb %xmm6, %xmm4; movdqa -> movzwl -> movw 0x1(%rcx,%rdx,1)` (narrow `i16 -> u8`, add `curr[1..2]`, 2-byte store).
- **Loop carry (`5c43d..5c453`, 7 insns)**: `movdqa %xmm4, %xmm2; movdqa %xmm5, %xmm3` — **zero reloads** of `prev[0..2]` and minimal GPR pressure (relieves the 15-GPR exhaustion that caused `PLIRON_LOADFWD_NOALIAS_PAIR=1` to regress `+1.89M` x2 via `+5` spills/pixel; see `2026-12-26-x64-paeth-noalias-pair.md`).

Note: this is **SLP** (`slp.rs::run_acc`), NOT `loopvec`: `a_bpp = [c[0], c[1], c[2]]` has a loop-carried recurrence per channel, so iterations are serial; channels 1 and 2 are independent within one iteration.

### Type legalization: ZERO blocker

Every `i16x8` instruction LLVM uses is already native baseline SSE2 in `vendor/cranelift-codegen/src/isa/x64/lower.isle`:
- `imul.i16x8` -> `pmullw` (line 1715)
- `smin.i16x8` -> `pminsw` (line 2462: `(has_pmins $I16X8) true`)
- `smax.i16x8` -> `pmaxsw` (line 2467: `(has_pmaxs $I16X8) true`)
- `icmp.i16x8` -> `pcmpgtw`, `bitselect` -> `pand`/`pandn`/`por`, `iadd`/`isub` -> `paddw`/`psubw`.

### Exact 5 gaps in `pliron-clif-opt/src/slp.rs::run_acc`

1. **`acc_lanes` line 7170**: rejects `i16` (`!matches!(ty.bytes(), 4 | 8)`).
2. **`acc_plan` lines 7314–7318**: requires full-width vectors (`if x64 && bytes != 16 { continue; }`, so `i16` requires `n = 8` lanes, rejecting `n = 2` packed into the low 2 lanes of `i16x8`).
3. **Coupled param pairs + hoisted `c_bpp * 3` shadow param**: `block400` carries `a_bpp[1..=2]`, `c_bpp[1..=2]`, and a strength-reduced `c_bpp_x3[1..=2]` param; `acc_plan` expects one contiguous slice `lanes[s..s+n]` with identical `op` (here `a_new` is `uextend.i16` wrapping `select`, `c_new` is `ireduce.i16(uload8.i32)`).
4. **Widening/narrowing leaf + store wrap**: `acc_lanes` requires `l.inst` to be `Select` (or a single ALU op), whereas `a_new[i]` wraps `Select` in `ireduce.i8 -> iadd(load.i8, .) -> store.i8 -> uextend.i16`. Lowering as `packuswb` (`unarrow`/`snarrow`) + `paddb` matches LLVM; staying in `i16x8` (`paddw` + `band 0xff`) costs +1 insn/px.
5. **2-byte adjacent load/store**: pack 2 contiguous `u8` loads into `load.i16` + `insertlane`/`uwiden_low` (emits `movzwl` + `movd` + `punpcklbw`), and store the low 2 bytes back via `extractlane.i16` + `store.i16` (or `movw`).

## 2. `arrow_arith::aggregate::min/max` (`f64` nullable, 2-wide `total_cmp`)

**NOT a vectorizer gap — already implemented and beating LLVM on AArch64.**

- On AArch64, `PLIRON_SLP_ACC_SEL=1` (default-on) already packs `aggregate_nullable_lanes<f64, Min/Max, 2>` to `10.21M` vs LLVM `11.17M` (**`-1.93M` faster than LLVM**; `2026-12-26-arrow-vec.md`).
- On baseline SSE2 x86-64, `slp.rs:4050` passes `cmp64 = !x64` (`false`), which disables `icmp.i64x2` in `pack_mask` / `pack_widen_int` (`slp.rs:1823`, `1856`, `1963`).
- LLVM's exact baseline SSE2 lowering (`0x312e65..0x312e92`, `42.30M` x2) avoids `pcmpgtq` using 7 SSE2 ops:
  `pcmpgtd; pshufd $0xf5; pcmpeqd; pshufd $0xf5; pshufd $0xa0; pand; por`
  (plus `psrad $0x1f; psrlq $1` for `sshr.i64x2(..., 63)`).
- **Fix path**: implement SSE2 `i64x2` `sgt` (or enable `cmp64` for `total_cmp` when the 7-op SSE2 sequence beats scalar — ~19 vs 28 insns/iter, matching `2026-12-26-arrow-vec.md`).

## 3. `arrow_string::length` (`windows(2)` + `TrustedLen` dual exit)

**Different shape from both (1) and (2) — genuinely `loopvec` architectural.**

LLVM's `SpecFromIter<i32, Map<Windows<i32>, ..>>` (`0x342ca0..0x342cdc`, `983k` vs our `2.88M`):
- **NOT** widening at all — pure `i32x4` unrolled 2× (`8` strings/iter = 14 insns per 8 strings):
  `movups 0x4(%rax,%rdx,4), %xmm1; shufps $0x3, %xmm1, %xmm0; shufps $0x98, %xmm1, %xmm0; psubd %xmm0, %xmm1`
  (sliding-window 1-element shift carrying the previous lane across iterations in `%xmm0`/`%xmm2`).
- Requires two `loopvec` features unrelated to `slp.rs`:
  1. Handling the `windows(2)` + `TrustedLen` dual-exit CFG shape.
  2. Carrying the last element of vector `i` into lane 0 of vector `i+1` (1-element sliding shift via `shufps` / `ext.16b`).

## 4. AArch64 parity notes

- `paeth` (1): `slp.rs::run_acc` already runs with `bytes == 8` (`i16x4`) when `!x64`. Opening `ty.bytes() == 2` and partial-lane packing must be gated behind an opt-in knob first (e.g., `PLIRON_SLP_ACC_PARTIAL=1`) and re-measured across all 10 popular crates on **both** x86-64 and AArch64 — note that AArch64 `png-0.18.1` already uses the NEON/chunked `unfilter` path (`uhadd`/`uqxtn`), so we must confirm zero unintended firing or spill regressions there.
- `min/max` `total_cmp` (2): AArch64 already uses `cmp64 = true` (`cmgt.2d`); SSE2 `i64x2` `sgt` lowering lives purely in `isa/x64/lower.isle` and has zero AArch64 effect.
- `arrow_string::length` (3): future `loopvec` work applies symmetrically to NEON (`ext.16b` + `sub.4s`).

## 5. Recommended next order

1. **Prototype `PLIRON_SLP_ACC_PARTIAL=1`** in `slp.rs::run_acc` for `paeth` bytes 1–2 `i16x8` (`~6–9M` x2 on `image`, and eliminates the GPR exhaustion behind the `noalias` reload issue).
2. **Check SSE2 `i64x2` `sgt` cost** for `PLIRON_SLP_ACC_SEL` on x86-64 (`+1.18M` on `arrow`, already proven on AArch64).
3. Defer `arrow_string::length` (`+2.39M`) to a dedicated `loopvec` dual-exit + sliding-window design.
