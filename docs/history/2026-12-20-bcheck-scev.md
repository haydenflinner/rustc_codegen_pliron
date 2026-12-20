# 2026-12-20 — `PLIRON_BCHECK_SCEV` Wiring, `MAX_BODY` Audit, and Lane State

Follow-up to `docs/history/2026-12-20-affine-iv-spike.md` (`01f13a81`, default-off).

## 1. `PLIRON_BCHECK_SCEV` (`pliron-clif-opt/src/bcheck.rs`)

Wires the existing `crate::scev::analyze` (`LoopScev`) into `bcheck`'s IV discovery
under default-off `PLIRON_BCHECK_SCEV=1`:

- **Fallback `scev_counted`**: invoked when `bcheck`'s primary `{latch, h}`
  single-`iadd` matcher and `ptr_counted` find no counting IV. Covers middle-block
  exit tests that dominate all latches, multi-instruction affine steps, multi-latch
  consistent `+1` steps, and `looprot`-style `p + 1 != bound` exits with constant
  zero entry.
- **Cold-exit fix caught by `bcheck_scev.rs`**: both `scev::analyze`'s `exits` list
  and `bcheck`'s own `bound_test` (`bcheck.rs:1739`) accepted cold `trap` bounds
  checks as the loop's exit test, masking real mid-block exits (`inst11`) behind
  header bounds checks (`inst4`). Under `use_scev`, `bound_test` and `scev_counted`
  skip exits targeting `is_cold` blocks, and `scev_trip_inst` alone seeds `trip_tests`.
- **Soundness guards**: requires unit `+1` step across all latches, `e.d == Some(1)`,
  single invariant `bound` (`k_r == 0`, `k_l ∈ {0, 1}`), exit block `eb == h` or `eb`
  dominating every latch block, `adj >= 0`, and `iv0k == Some(0)` for `NotEqual`.
- **Regression tests**: `pliron-clif-opt/tests/bcheck_scev.rs` (`2/2` pass, including
  `verify_function` on the versioned output and negative undominated-latch test).

## 2. Corpus Verification & `MAX_BODY` Sweep (`big-vps`, `8,897` fns)

### `PLIRON_BCHECK_SCEV=0` vs `=1` (`PLIRON_VERIFY=full`, `--check`)

| Corpus | `SCEV=0` versioned / `no_iv` / wall | `SCEV=1` versioned / `no_iv` / wall | Result |
|---|---:|---:|---|
| `std` (`4,350` fns) | `53` / `675` / `66.50s` | **`76` (`+43.4%`)** / `657` / `63.96s` | `3,912 ok, 438 inconclusive, 0 panics` |
| `smoke` (`4,547` fns) | `43` / `695` / `67.29s` | **`46` (`+7.0%`)** / `685` / `59.65s` | `4,187 ok, 360 inconclusive, 0 panics` |
| **Total (`8,897` fns)** | **`96`** / `1,370` | **`122` (`+27.1%`)** / `1,342` | **0 panics** |

`bcheck` step wall time (`clif-check bench`, `std` `4,350` fns):
`48.1 ms` (`SCEV=0`) → **`57.4 ms` (`SCEV=1`, `+9.3 ms`, `+0.03%` of pipeline time)**.

### `MAX_BODY` Cap Audit (`PLIRON_BCHECK_MAX_BODY`, `SCEV=1`)

| `MAX_BODY` | `std` versioned / `too_big` / `region_big` | `smoke` versioned / `too_big` / `region_big` |
|---:|---:|---:|
| **`48` (default)** | `76` / `326` / `66` | `46` / `733` / `70` |
| `96` | `80` (`+4`) / `160` / `88` | `54` (`+8`) / `401` / `108` |
| `128` | `81` (`+5`) / `129` / `95` | `55` (`+9`) / `308` / `116` |
| `256` | `83` (`+7`) / `64` / `107` | `61` (`+15`) / `165` / `134` |

**Verdict on `MAX_BODY = 48`**: **real code-size/compile-time guard**, not vestigial
caution. Raising it 5.3× (`48 → 256`) only adds `+7` versioned loops on `std` and
`+15` on `smoke` while nearly doubling `region_big` rejections (`136 → 241`). Keep
`MAX_BODY = 48`.

### `appbench-ext` 5/5 A/B (`big-vps` x86-64, release dylib, `instructions:u`)

| Benchmark | `SCEV=0` | `SCEV=1` | Delta |
|---|---:|---:|---:|
| `fft_f64` | 289,418,317 | 289,417,717 | −600 |
| `lz4_roundtrip` | 606,620,447 | 606,620,112 | −335 |
| `petgraph_alloc` | 75,677,530 | 75,885,549 | +208,019 (+0.27%) |
| `bigint_modpow` | 572,511,394 | 572,511,803 | +409 |
| `chacha_arx` | 488,408,384 | 488,409,650 | +1,266 |

Binary size: `2,420,640 B` on both sides.

## 3. Wasm `k_chars_ascii` (`+58.8%`) Investigation Notes

Investigated and isolated with `wasm2wat`, `PLIRON_CLIF=k_chars_ascii`, and
`harness/v8/mcode.sh` (V8 TurboFan ARM64):

- `PLIRON_SGNTEST=0` shaved `wasmbench.wasm` `112,482 → 112,381 B` (`-101 B`) and
  removed `i32.and 128` + two local copies per ASCII byte, but runtime stayed `+58.9%`.
- TurboFan `mcode.sh` shows why: LLVM eliminates the entire 2/3/4-byte UTF-8 decode
  (leaving an 8-insn loop that TurboFan unrolls 4×), while ours keeps the dead UTF-8
  decode (11 insns, two `cmp #0x80`s, not unrolled).
- Initial CLIF shows `NonAsciiCodePoint::new_unchecked(ch)` **already** emits the
  range assume under existing `PLIRON_ASSUME_RANGE`:
  `(v191 - 128) <=u (u32::MAX - 128)` (`trap user2`).
- Tried `PLIRON_ISUB_UGE=1` (`(x - C) <=u (M - C) → x >=u C`) both in `clifpeep::run`
  and in `s_vrp0`: both left `wasmbench.wasm` byte-identical (`112,482 B`), because
  `unreach0` drops the `trap` arm right after `vrp0`, erasing `v191 >= 128` before
  `jumpthread` can thread `c.is_ascii()` (`v230 = icmp ult v431, 128`) back past
  the `block55`/`block25` merge. Experiment reverted.

## 4. Lane Status (2026-12-20, 09:35 EST)

### Landed on `origin/main`
- `ebf9b6e1`, `3e5a9c26`, `e115b2ec`: `PLIRON_ALIGN16_LOCAL`, `PLIRON_VRP_LATCH_RANGE`,
  `PLIRON_X64_FMADDSUB` default-on (`fft_f64` `437.11M → 337.28M`).
- `4edcbd15`, `ab5e2fb4`, `6d66a46d`, `cc4d6646`: `slotprov` loadfwd/DSE +
  `PLIRON_ADDRDIST_INV` default-on (`fft_f64` `337.45M → 299.38M`).
- `9371ff98`, `716cec87`: `PLIRON_SLP_PAIR_INV` default-on (`fft_f64` `299.55M → 291.23M`,
  `1.290x` LLVM; `lz4_roundtrip` `-1.84M`; macOS & x86-64 gates `159/159`).
- `d6103fdc`..`7f4420dc`: wasm `simd128` stack (`tf::SIMD128` `u64` mask, wasm `fcmp`
  shortcut, `PLIRON_VREBUILD_ID` + `PLIRON_VWIDEN_ID` default-on, default-off
  `PLIRON_VSIMD_FMINMAX`) + affine-IV spike report (`docs/history/2026-12-20-affine-iv-spike.md`);
  `wasmsimd.wasm` `16,703 → 14,140 B` (`13,900 B` w/ `VSIMD_FMINMAX=1`), macOS & x86-64 gates `159/159`.

### In-Flight (default-off, awaiting gate push)
- `01f13a81`: `PLIRON_BCHECK_SCEV` default-off (`std` versioned `53 → 76`, `smoke`
  `43 → 46`, `0` panics across `8,897` fns under `PLIRON_VERIFY=full`, `+9.3 ms`).

### Not Started / Queued
- Flip `PLIRON_BCHECK_SCEV` default-on (separate commit after runtime win/neutral
  attribution on `petgraph_alloc` `+0.27%` / held-out slice-indexed benchmarks).
- Wasm `k_chars_ascii` (`+58.8%`): thread `NonAsciiCodePoint` `ch >= 128` + ASCII
  `ch < 128` past `block55`/`block25` (or preserve assume range past `unreach0`),
  plus `!p.target.is_wasm()` on `s_sgntest` (`-101 B`).
- Wasm `PLIRON_VSIMD_FMINMAX` x86-64/aarch64 check & flip (`$ops_float` `192 → 112` lines).
- Wasm `$arch_f32x4`/`$arch_i32x4`/`$arch_shuffle` remaining single `v128.load`
  (SLP packing lanes 2–3 into `i64.store offset=8`, leaving lanes 0–1 scalar).
- `bench_fft` SSE2 `mulpd` commutative operand order (`movdqa %xmm0, %xmm2`) and
  `SpecFromElem::from_elem` zero-alloc (`~20.5M` remaining in `fft_f64`).
- `wasmbench` `[1024, 4096)` Code bloat (`+17,549 B`) / `k_hmget` / `k_matmul_prep`.
