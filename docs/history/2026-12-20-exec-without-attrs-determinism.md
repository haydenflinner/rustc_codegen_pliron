# 2026-12-20: `SelectorMatcher::exec_without_attrs` `x27`/`x28` investigation

Task: `task_673466b223a0` (investigation and root cause only; no compiler code changes).
Backend: `7a474013`, macOS `aarch64-apple-darwin`, `nightly-2026-12-19`, release dylib.
Target program: `rust-html-rewriter` (`lol_html::selectors_vm::SelectorMatchingVm::exec_without_attrs`).

## 1. Headline verdict

**This is NOT `regalloc2` nondeterminism.** Two independent builds with
identical inputs and configuration produce byte-identical `.rcgu.o` files
(`023bbd7ae536` on both `p0_run1` and `p0_run2`).

Instead, it is a **phase-leak / under-capture bug** in `PLIRON_COST_NOPAD`
(`vendor/cranelift-codegen/src/machinst/vcode.rs`) feeding **`PLIRON_IVSR=2`'s
`ivsr::pick`** (`pliron-clif-opt/src/ivsr.rs:437`, default on for aarch64):

- The 2026-12-20 `PLIRON_PLACE_OPT` audit saw `x27` vs `x28` across
  `ab-plpopt1_p0_` (`phase=0`) and `ab-plpopt1_p12_` (`phase=12`) because
  `PLIRON_PLACE_PHASE` was assumed to affect only alignment pads and cache-line
  crossings inside `VCode::emit`.
- In fact, `PLIRON_COST_NOPAD` (landed `2026-11-22`) **under-captures
  alignment-pad overhead**, leaking `PLIRON_PLACE_PHASE` (and any unrelated
  byte shift earlier in a function) into `pliron_cost_take()` and flipping
  `ivsr::pick`'s accept/reject decision between `alt` (IVSR-rewritten CLIF,
  Pattern A: `x28, x3, x27`) and the original CLIF (Pattern B: `x27, x1, x28`).
- Because it sits in `pliron_cost_take()` rather than `regalloc2`, it belongs to
  the same under-capture / leaked-state genus as the `stepcache` key bugs:
  `PLIRON_COST_NOPAD` was invalidated when `PLIRON_ALIGNFT=2` (`2026-11-26`) and
  `PLIRON_PADJUMP=2` (`2026-11-27`) added jump-covered pads without recording
  the jumps in `pad_cum`.

## 2. Repro across cached `rust-html-rewriter` builds

Across the 15 cached binaries in `target/heldout/`:

| build | `phase mod 16` | `n` (insns) | `exec_without_attrs` register signature |
|---|---:|---:|---|
| `ab-pliron`, `ab-la0`, `ab-plbase_p0/p12/p48` | various | `985–998` | Pattern A: `mov x28, x0`, `mov x3, x22`, `madd x27, x3, x30, x26` |
| `ab-popt1`, `ab-popt_la0`, `ab-plpopt1_p0`, `ab-plpopt1_p48` | **`0`** | `1001` | Pattern B: `mov x27, x0`, `mov x1, x22`, `madd x28, x1, x30, x26` |
| `ab-plpopt1_p12`, `ab-plpopt1_p44` | `12` | `993` | Pattern A: `mov x28, x0`, `mov x3, x22`, `madd x27, x3, x30, x26` |
| `ab-plpopt1_p20`, `ab-plpopt1_p36` | `4` | `1015` | Pattern A: `mov x28, x0`, `mov x3, x22`, `madd x27, x3, x30, x26` |
| `ab-plpopt1_p24`, `ab-plpopt1_p56` | `8` | `998` | Pattern A: `mov x28, x0`, `mov x3, x22`, `madd x27, x3, x30, x26` |

## 3. Controlled isolation probes (`.rcgu.o`, no linking)

Fresh builds of `target/heldout/src/rust-html-rewriter/rust-benchmark` into an
isolated `CARGO_TARGET_DIR` (with `harness/backend_path.py`):

| probe | `obj_sha1` | `ewa_n` | pattern |
|---|---|---:|---|
| `p0_run1` (`PLACE_OPT=1 PLACE_PHASE=0`) | **`023bbd7ae536`** | `1004` | **B** (`x27, x1, x28`) |
| `p0_run2` (`PLACE_OPT=1 PLACE_PHASE=0`) | **`023bbd7ae536`** | `1004` | **B** (`x27, x1, x28`) — byte-identical |
| `p12` (`PLACE_OPT=1 PLACE_PHASE=12`) | `d270dee0da3c` | `995` | **A** (`x28, x3, x27`) |
| `p48` (`PLACE_OPT=1 PLACE_PHASE=48`) | `c54ccc9df09c` | `1003` | **B** (`x27, x1, x28`) |
| `p0_nopj` (`+ PLIRON_PADJUMP=0`) | `e1a04b577791` | `986` | **A** (`x28, x3, x27`) |
| `p12_nopj` (`+ PLIRON_PADJUMP=0`) | `aa3bc6e262ac` | `995` | **A** (`x28, x3, x27`) |
| `p0_noivsr` (`+ PLIRON_IVSR=0`) | **`023bbd7ae536`** | `1004` | **B** — matches `p0_run1` byte-for-byte |
| `p12_noivsr` (`+ PLIRON_IVSR=0`) | `9cda5ce53cc8` | `1016` | **B** (`x27, x1, x28`) |
| `p0_noa64` (`+ PLIRON_ALIGN64=0`) | `023bbd7ae536` | `1004` | **B** (`ALIGN64` irrelevant) |
| `p12_noa64` (`+ PLIRON_ALIGN64=0`) | `d270dee0da3c` | `995` | **A** (`ALIGN64` irrelevant) |
| `p0_ivsr1` (`+ PLIRON_IVSR=1`) | `e62ddce8f283` | `990` | IVSR-1 (phase-invariant pattern) |
| `p12_ivsr1` (`+ PLIRON_IVSR=1`) | `709310a9a018` | `1007` | IVSR-1 (phase-invariant pattern) |

Note: `p0_noivsr` produces the exact same object SHA-1 (`023bbd7ae536`) as
`p0_run1`, proving `ivsr::pick` rejected `alt` at `phase=0` and accepted it at
`phase=12` (and at both `phase=0` and `phase=12` when `PLIRON_PADJUMP=0`).

## 4. Exact `ivsr::pick` cost trace (`PLIRON_TRACE=pliron::ivsr=debug`)

| config | `cost before [total, once]` | `cost after [total, once]` | `Δ once` | `take` |
|---|---|---|---:|---|
| `p0` (default `PADJUMP=2`, `ALIGNFT=2`) | `[247.51052774830896, 121.92125763341028]` | `[242.5025102961954, 122.56886671671236]` | **`+0.6476`** | **`false`** |
| `p48` (default) | `[247.51052774830896, 121.92125763341028]` | `[242.5025102961954, 122.56886671671236]` | **`+0.6476`** | **`false`** |
| `p12` (default) | `[246.1267207708879, 120.53745065598923]` | `[240.71574773082102, 120.78210415133799]` | **`+0.2447`** | **`true`** |
| `p0`, `PADJUMP=0` | `[246.52777439418423, 120.93850427928555]` | `[241.10301162490214, 121.1693680454191]` | `+0.2309` | `true` |
| `p12`, `PADJUMP=0` | `[246.07053639429796, 120.48126627939928]` | `[240.28594605812395, 120.35230247864092]` | `-0.1290` | `true` |
| `p0`, `PADJUMP=0`, `ALIGNFT=0` | `[245.57719519424427, 119.98792507934559]` | `[239.94035706484283, 120.0067134853598]` | `+0.0188` | `true` |
| `p20`, `PADJUMP=0`, `ALIGNFT=0` | `[245.57719519424427, 119.98792507934559]` | `[239.94035706484283, 120.0067134853598]` | `+0.0188` | `true` |
| `p24`, `PADJUMP=0`, `ALIGNFT=0` | `[245.57719519424427, 119.98792507934559]` | `[239.94035706484283, 120.0067134853598]` | `+0.0188` | `true` |
| `p12`, `PADJUMP=0`, `ALIGNFT=0` | `[244.60749819564808, 119.0182280807494]` | `[238.97066006624664, 119.0370164867636]` | `+0.0188` | `true` |
| **`p0`, `PADJUMP=0`, `LOOPALIGN=1`, `ALIGN64=0`** | **`[245.5181112742721, 119.9288411593734]`** | **`[239.68295253628457, 119.74930895680154]`** | **`-0.1795`** | **`true`** |
| **`p12`, `PADJUMP=0`, `LOOPALIGN=1`, `ALIGN64=0`** | **`[245.5181112742721, 119.9288411593734]`** | **`[239.68295253628457, 119.74930895680154]`** | **`-0.1795`** | **`true`** |

## 5. Exact mechanisms in `vendor/cranelift-codegen/src/machinst/vcode.rs`

1. **`PLIRON_PADJUMP=2` leak (`vcode.rs:4033-4038`)**: `j.emit(...)` emits a
   4-byte `b <block>` jump cover **before** `if cost_nopad { pad_cum +=
   new_offset - buffer.cur_offset(); }`, so the jump's 4 bytes are never added
   to `pad_cum` and are charged to the preceding block. This alone pushed
   `exec_without_attrs`'s `Δ once` from `+0.2447` (`<= 0.5` `COSTNOISE`,
   accepted) to `+0.6476` (`> 0.5`, rejected) at `phase % 16 == 0`.
2. **`PLIRON_ALIGNFT=2` leak (default `2`, `vcode.rs:4019-4025` and
   `vcode.rs:6852-6859`)**: both the hot-fallthrough `pad_starts_jump` path and
   the `skip_jmp` jump-cover path emit `j.emit(...)` **before** updating
   `pad_cum`, leaving the exact same un-subtracted 4-byte leak even when
   `PLIRON_PADJUMP=0`.
   (Side note: `vcode.rs:6852-6859` also computes `buffer.cur_offset() & 15`
   without adding `phase`.)
3. **Residual `LOOPALIGN=16` leak even with `PADJUMP=0` + `ALIGNFT=0`**:
   `p12` sits exactly **`0.96969699859619`** below `p0`/`p20`/`p24` on both
   `before` and `after` and both `total` and `once` (identical to 14 decimal
   places, i.e., a 1-instruction delta in a `<= 1.0`-frequency block). With
   `LOOPALIGN=1`, `ALIGN64=0`, and `PADJUMP=0`, `p0` and `p12` match to the last
   IEEE-754 bit (`[245.5181112742721, 119.9288411593734]`).

## 6. Also audited

- `src/field_order.rs:69`: `std::collections::HashMap<CrateNum, bool>` cache is
  lookup-only (never iterated).
- `pliron-ir-opt/src/types.rs:311,316`: `WIDE_F32` / `WIDE_AVX2` remain
  membership-only (already noted in `docs/determinism.md` R4).
- `vendor/regalloc2/src/fuzzing/domtree.rs:5`: fuzzing helper only.
- **Dolphin critical-edge spill bug**: no history doc for it has landed in
  `docs/history/` yet; this issue lives in `VCode::emit` / `PLIRON_COST_NOPAD` /
  `PLIRON_IVSR=2` and is independent of critical-edge spills.

## 7. Recommended follow-up fix (not applied here)

In `VCode::emit` when `want_cost` is true (`ivsr::pick`'s scratch compile):
1. Do not emit `LOOPALIGN`, `ALIGN64`, `PADJUMP`, or `ALIGNFT` alignment pads
   or jump covers (and treat `phase` as `0`) — directly guaranteeing
   phase- and offset-invariance of `pliron_cost_take()` rather than trying to
   subtract every pad variant after the fact via `pad_cum`.
2. Independently, add a unit/regression test asserting `pliron_cost_take()`
   matches bit-for-bit across `PLIRON_PLACE_PHASE` values (e.g. `0` vs `12`).
3. Note that fixing this will change `ivsr::pick` on `exec_without_attrs` at
   `phase=0` from `take=false` to `take=true` (and potentially other aarch64
   loops), so land it behind its own measurement/gate pass — and re-check
   `rust-html-rewriter`'s 8-copy `PLIRON_PLACE_OPT` paired cycle result since
   `p0`/`p48` were the two copies where `ivsr::pick` flipped.

## 8. Fix, regression test, clean verdict, and gates (`task_a2c7821404cc`)

### 8.1 Fix in `vendor/cranelift-codegen/src/machinst/vcode.rs`

Under `cost_nopad` (`want_cost && cost_nopad_on()`, default on, `PLIRON_COST_NOPAD=0`
retains the legacy behavior):
- Force `phase = 0` before `buffer.set_pliron_phase(phase)`.
- Skip `LOOPALIGN` and `ALIGN64` (`if !cost_nopad && loop_head[block.index()] && !(alignft == 1 && hot_fall)`), keeping `loop_head` itself unchanged so `edge_merge_key` matches real codegen.
- Skip `PADJUMP` and `ALIGNFT=2` hot-fallthrough jump covers (`pad_starts_jump = false`).
- Skip the `skip_jmp` alignment pad and `ALIGNFT=2` jump cover (`if !cost_nopad && skip_jmp.is_some()`).
- Removed the now-dead `pad_cum += ...` increments.

### 8.2 Verification

1. **Regression test (`pliron-clif-opt/tests/cost_phase_invariance.rs`)**:
   - **Pre-fix**: failed (`phase=0` `[138.25, 4.5]` vs `phase=48` `[137.75, 4.0]`).
   - **Post-fix**: passed (`0.02 s`, bit-identical `[total, once]` across `phase = 0, 4, 8, 12, 48`).
2. **Real-world `rust-html-rewriter::exec_without_attrs` (`PLIRON_TRACE=pliron::ivsr=debug`, release dylib)**:
   - `phase=0`:  `[244.56437017458666, 118.97510005968797] -> [238.49773037248815, 118.56408679300512]`, `take = true`
   - `phase=12`: `[244.56437017458666, 118.97510005968797] -> [238.49773037248815, 118.56408679300512]`, `take = true`
   - `phase=48`: `[244.56437017458666, 118.97510005968797] -> [238.49773037248815, 118.56408679300512]`, `take = true`
   - **16/16** fresh `ab-plbase_p*` (`PLACE_OPT=1`) and `ab-plpopt0_p*` (`PLACE_OPT=0`) binaries match identically: `mov x28, x0 | mov x3, x22 | madd x27, x3, x30, x26 | madd x27, x0, x19, x26`.
3. **Unconfounded 8-copy `rust-html-rewriter` placement verdict** (`harness/placement.py heldout rust-html-rewriter --cand popt0:PLIRON_PLACE_OPT=0 --copies 8 --no-exact --rounds 7`, load `15.3` on 14 CPUs):
   - Paired cycles (`popt0` vs default `PLACE_OPT=1`): `-0.442% [-1.185..+2.636]`, `p=0.5703` (`placement`, MDE `2.455%`; median over copies `+0.05%`).
   - Paired instructions: `-0.243% [-0.744..+1.751]`, `p=0.7500` (`placement`, MDE `1.445%`; median `-0.101%`).
   - With `p0`/`p48` no longer polluted by the `ivsr::pick` flip, the earlier `p=0.0156` cycle regression does not reproduce (though host load raised MDE from `0.72%` to `2.46%`).
4. **Dual-platform `harness/gate.py`**:
   - macOS ARM64 (`73fc3e41-dirty`): `160/161` ok (`cost_phase_invariance`, `slotpromlt`, `corpus:std` `3,632 ok / 443 inconclusive / 0 fail`, `corpus:smoke` `3,802 ok / 353 inconclusive / 0 fail`). Single failure was `repro_serde_json`, caused by `d86627b3` landing on `origin/main` while `7a474013` was in flight and expecting `block21 -> block40` adjacency under `PLIRON_PLACE_OPT=0`; pinned `PLIRON_PLACE_OPT=0` in `pliron-clif-opt/tests/repro_serde_json.rs` and confirmed it passes (`0.01 s`).
   - Linux x64 (`big-vps`, `73fc3e41-dirty`): `161/161` passed (`1235.9 s`, `corpus:std` `4,798 ok / 629 inconclusive / 0 fail`, `corpus:smoke` `3,890 ok / 280 inconclusive / 0 fail`).
5. **Invariant documented**: added `R10` ("Decision inputs must capture everything that affects the decision's outcome") and the 4-instance 24 h genus ledger to `docs/determinism.md`, and added the placement-comparison confound warning to `docs/test-harness.md`.
