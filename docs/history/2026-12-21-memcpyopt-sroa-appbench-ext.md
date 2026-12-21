# 2026-12-21 — `PATHWIN`, `BIGTMP`, and Early-`sroa` Attribution on `appbench-ext`

Follow-up to [`2026-12-21-inline-divergence-exhaustion.md`](2026-12-21-inline-divergence-exhaustion.md).

Measured on macOS ARM64 (`590cd699` release dylib) across `bench/appbench-ext` (5 workloads), `harness/ctime.py` (`ctime-v3`, 14 crates, `PLIRON_STEPCACHE=0`, `--runs 1`), `bench/heldout/ab.py` (8 programs), `harness/frames.py` (`regex-syntax`), and `harness/placement.py kernels all --copies 2`.

## 1. Verdict Summary

| Item | Decision | Evidence |
|---|---|---|
| (1) `PLIRON_MEMCPYOPT_PATHWIN` on `lz4` | **Keep default-on** | Huge net win (`ctime-v3 -15,451 B`, `SIZ 1.1412 -> 1.1369x`, `regex-wasm -3,273 B`, `syn -4,664 B`, `regex-automata -4,748 B`; dsa interpreter `vm_* 1.17..1.56x -> 0.96..1.06x`; `heldout` `PATHWIN=0` is worse on cycles across `regex +2.3%`, `rust-json +1.7%`, `rust-html-rewriter +2.3%`, `blake3 +1.3%`). The `lz4_roundtrip` `+3.7 pp` cost is a single-function regalloc2 spill cascade in `lz4_flex::block::decompress_safe::decompress` triggered by forwarding 24 cold `Err(DecompressError)` `sret` copies (`v459`: `43 -> 19`). |
| (2) `PLIRON_MEMCPYOPT_BIGTMP` on `petgraph` | **Keep default-on (innocent)** | `0` size-changed symbols between `base` and `bigtmp0` (`__text = 749,488 B` both), 1 dead frame diff (`BigInt::from_biguint`), 8-round `petgraph_alloc 1.128x` vs `1.127x` (earlier 2-round `1.125 -> 1.095` was `RandomState` noise), `ctime-v3 +64 B` while saving `4 KiB` frames in `driftsort_main` (`STK 1.264 -> 1.097`). |
| (3) Early `sroa` (`SIMP=1, PARTS=2`) | **Ship `PLIRON_SROA_NO_PINCOPY_GAP` default-on; leave `SIMP` default-off for decision** | `NO_PINCOPY_GAP` eliminates 100% of `fft_f64`'s `+6.2 pp` regression (`1.122 -> 1.060x`), and **alone** cuts `ctime-v3 -14,661 B` (`CMP 1.131 -> 1.092x`, `SIZ 1.1369 -> 1.1348x`), `heldout __text -5,184 B` (6/8 shrank), `STK` flat (`46,480 -> 46,496 B`), `kernels` 19/19 clean. Combined with `SIMP=1, PARTS=2` (`p2n`): `appbench-ext` drops to **`ins 1.055x (-2.7 pp)` / `cyc 1.015x (-1.0 pp)`** (`lz4 1.118`, `fft 1.060`, `petg 1.105`, `bigi 0.984`, `chac 1.012`), `heldout` geomean `ins 0.9994x / cyc 0.9888x / wall 0.971x`, at the cost of `ctime-v3 +7,850 B` / `CMP +8.1 pp` / `MEM +1.8 pp`. |

## 2. Item (1): `PATHWIN` on `lz4_flex::block::decompress_safe::decompress`

8-round `appbench-ext`:
- `base` (`PATHWIN=1`): `__text = 749,488 B`, `lz4_roundtrip` `wall 0.998x / ins 1.155x / cyc 0.999x` (`geomean 1.029 / 1.082 / 1.025`).
- `pathwin0` (`PATHWIN=0`): `__text = 749,232 B` (`-256 B`), `lz4_roundtrip` `wall 0.994x / ins 1.118x / cyc 0.994x` (`geomean 1.028 / 1.075 / 1.027`).

Exact binary diff (`base -> pathwin0`):
- `lz4_flex::block::decompress_safe::decompress`: `3,872 -> 3,504 B` (`-368 B`, **`968 -> 876` insns, `-92`**).
  - Frame: `sub sp, sp, #0x130 -> #0xc0` (`spills 200 -> 88 B`, `-112 B`).
  - Opcodes: `mov 178 -> 120 (-58)`, `ldur 66 -> 21 (-45)`, `stp 34 -> 22 (-12)`, `ldp 10 -> 22 (+12)`.
  - Cause: under `PATHWIN=1`, regalloc2 kicks loop variables out of callee-saved registers into caller-saved registers across all 4 `bl memcpy`/`memmove` sites (`stp/stur` saving 7–8 regs into `[sp, #0x80..0xb8]` vs 2–3 regs under `PATHWIN=0`) and reloads `x1 = [sp, #0xd8]` at 15 `Err(...)` exits.
- `appbench_ext::bench_lz4`: `1,232 -> 1,184 B` (`-48 B`, `spills 32 -> 8 B`).

IR diff at `==== memcpyopt` in `decompress`:
- `PATHWIN=1` has `19` `llvm.memcpy`s of size `v459`; `PATHWIN=0` has `43` (`+24` cold `Err(DecompressError)` `sret` copies). Every other `memcpy` size is 100% identical.

`ctime-v3` (14 crates, `base = 4,250,913 B`, `SIZ 1.1369x`):
- `pathwin0`: `4,266,364 B` (`+15,451 B`, `SIZ 1.1412x`): `syn +4,664`, `regex-automata +4,748`, `regex-wasm +3,273`, `regex-syntax +1,328`, `aho-corasick +752`, `serde-derive +640`, `kernels-wasm +190`, `serde-json -208`, `num-bigint -64`.

## 3. Item (2): `BIGTMP` on `petgraph`

8-round `appbench-ext`:
- `base`: `__text = 749,488 B`, `petgraph_alloc` `wall 1.077x / ins 1.128x / cyc 1.062x`.
- `bigtmp0`: `__text = 749,488 B` (`+0 B`), `petgraph_alloc` `wall 1.072x / ins 1.127x / cyc 1.052x`.
- Symbol diff: **`0` size-changed symbols**. Frame diff: only 1 function (`BigInt::from_biguint`: `slots 0 -> 24`, dead in `bigint_modpow`).
- `ctime-v3`: `4,250,849 B` (`-64 B`, `SIZ 1.1369x`, `regex-automata -64 B` only).

## 4. Item (3): Early `sroa` (`PLIRON_INLINE_SIMP=1 PLIRON_SIMP_PARTS=2`) & `PLIRON_SROA_NO_PINCOPY_GAP`

### Why `bigint_modpow` drops `1.060 -> 0.989x` (`-7.1 pp`, below LLVM)
`samply` puts `85.7%` (`base`) / `91.1%` (`simp_p2`) of self time in `num_bigint::biguint::monty::montgomery`. Its second `umulh` inner loop shrinks from **13 to 11 instructions/iteration** (`-15.4%`):
- `base` (13 insns): `add x14, x23, x0; ldr x16, [x14], #8; ldr x15, [x8, x0]; mul; umulh; adds; adc; adds; adc; str x16, [x8, x0]; add x0, x0, #8; cmp x14, x12; b.lo loop`.
- `simp_p2` (11 insns): `ldr x17, [x15, x6]; ldr x8, [x6]; mul; umulh; adds; adc; adds; adc; str x17, [x6], #8; sub x9, x9, #1; cbnz x9, loop`.

### Why `fft_f64` spikes `1.060 -> 1.122x` (`+6.2 pp`, `wall 1.083 -> 1.195x`)
`samply` isolates the entire regression to `<NeonF64Butterfly16<f64> as Fft<f64>>::process_with_scratch` (`10.3% -> 24.2%` self, `180 -> 244` insns, **`+64` exact**):
- Opcode diff: **`mov.d 4 -> 52 (+48)`, `dup.2d 1 -> 17 (+16)`** — zero other opcode diffs.
- Each of 16 `str q16, [x1, #off]` becomes `mov.d x0, v16[0]; dup.2d v20, x0; mov.d x0, v16[1]; mov.d v20[1], x0; str q20, [x1, #off]`.
- IR root cause in `NeonF64Butterfly16::perform_fft_contiguous`:
  - `v4781` is an `80 B` slot with `typed = [i64 @ 0]` and a `64 B` payload at offset `+8..+72` that is both copied in (`llvm.memcpy(v4781+8, v4779, 64)`) and **pinned** (`Kind::Pin`, handed by pointer to a closure).
  - `sroa::split`'s `gaps` loop (`sroa.rs:1105-1122`) blindly sliced that pinned `64 B` copy gap into `8 × i64` scalar loads/stores (`4 -> 32` `i64` loads in `perform_fft_contiguous`, `+34` `i64` + `+16` `v2f64` loads at `srcfwd2` in `process_with_scratch`), severing `<2 x f64>` vectors through GPR `i64` bounces for zero promotion benefit.

### Fix: `PLIRON_SROA_NO_PINCOPY_GAP`
In `pliron-ir-opt/src/sroa.rs`, when `has_copy && !gaps.is_empty()` and any gap slice overlaps a `Kind::Pin` range, refuse the split (`Err("pinned copy gap")`).

Note: an initial `KEEP_UNTYPED_COPY` probe (`typed.is_empty()`) missed `v4781` because `v4781` has `typed = [i64 @ 0]`; `NO_PINCOPY_GAP` hits the exact mechanism and was removed in favor of it.

### Measurements

`appbench-ext` 5/5 (5r; `base`/`npc` also verified at 8r):

| Variant | `wall` | `ins` | `cyc` | `lz4` | `fft` | `petg` | `bigi` | `chac` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `base` (8r) | 1.029 | 1.082 | 1.025 | 1.155 | 1.060 | 1.128 | 1.060 | 1.012 |
| `npc` (5r) | 1.035 | 1.083 | 1.027 | 1.155 | 1.060 | 1.130 | 1.062 | 1.012 |
| `simp_p2` (5r) | 1.051 | 1.068 | 1.040 | 1.118 | 1.122 | 1.107 | 0.989 | 1.012 |
| **`simp_p2_npc`** (5r) | 1.033 | **1.055** | **1.015** | **1.118** | **1.060** | **1.105** | **0.984** | 1.012 |
| **`simp_p2_npc_t150`** (5r) | **1.026** | **1.055** | **1.017** | **1.118** | **1.060** | **1.106** | **0.984** | 1.012 |

`ctime-v3` (14 crates, `PLIRON_STEPCACHE=0`, `--runs 1`):

| Variant | Total B | Δ vs `base` | `CMP` | `MEM` | `SIZ` |
|---|---:|---:|---:|---:|---:|
| `base` | 4,250,913 | `+0` | 1.131 | 1.117 | 1.1369 |
| **`npc`** | **4,236,252** | **`-14,661`** | **1.092** | 1.119 | **1.1348** |
| `simp_p2_npc` | 4,258,763 | `+7,850` | 1.212 | 1.135 | 1.1375 |
| `simp_p2_npc_t150` | 4,208,907 | `-42,006` | 1.148 | 1.107 | 1.1330 |

`npc` per-crate highlights: `syn -11,124`, `serde-derive -2,240`, `regex-syntax -1,088`, `serde-json -672`, `regex-automata -120`, `num-bigint +332`, `regex-wasm +123`.

`heldout` 8/8 (5r, exact `__text` deltas vs `base`):

| Program | `npc` ins / cyc / Δ`__text` | `p2n` ins / cyc / Δ`__text` |
|---|---|---|
| `pulldown-cmark` | `0.999 / 0.944 / -1,536 B` | `1.015 / 0.934 / +2,752 B` |
| `regex` | `1.001 / 0.950 / -960 B` | `1.013 / 0.987 / -2,496 B` |
| `rust-json` | `0.999 / 1.005 / -1,792 B` | `0.998 / 1.012 / +9,088 B` |
| `rust-html-rewriter` | `0.969 / 0.970 / -192 B` | `0.974 / 0.967 / +384 B` |
| `rust-protobuf` | `1.001 / 0.974 / +0 B` | `0.993 / 0.986 / -1,024 B` |
| `rust-compression` | `1.005 / 1.013 / -192 B` | `1.003 / 1.013 / +6,976 B` |
| `blake3-scalar` | `1.002 / 1.037 / +192 B` | `1.001 / 1.008 / +0 B` |
| `blind-sig` | `1.001 / 0.996 / -704 B` | `1.000 / 1.006 / -8,768 B` |
| **total / geomean** | **`-5,184 B`** | `ins 0.9994 / cyc 0.9888 / wall 0.971 / +6,912 B` |

`p2n150` and `p2n160` regressed `rust-compression` (`+5.6%` / `+5.1%` ins) and `pulldown-cmark` (`+2.6%` / `+2.2%` ins).

`npc` checks:
- `harness/frames.py` (`regex-syntax` `STK`): `46,480 B (0.964x LLVM) -> 46,496 B (0.965x LLVM)`.
- `harness/placement.py kernels all --copies 2`: 19/19 clean (max ins delta `+0.031%`).

## 5. Open Decision

`PLIRON_INLINE_SIMP=1 PLIRON_SIMP_PARTS=2` (with `NO_PINCOPY_GAP=1` now default-on) captures **`appbench-ext ins 1.082 -> 1.055x (-2.7 pp)` / `cyc 1.025 -> 1.015x (-1.0 pp)`** and `heldout ins 0.9994x / cyc 0.9888x / wall 0.971x`, but costs **`ctime-v3 CMP 1.131 -> 1.212x (+8.1 pp)`**, `MEM 1.117 -> 1.135x (+1.8 pp)`, and `+7,850 B` (`+0.06 pp SIZ`). Left default-off pending coordinator call on the compile-time tradeoff (or isolating a narrower `sroa::run_fn` trigger for `montgomery`'s `umulh #2` loop without running `sroa` inside `inline` on every function).
