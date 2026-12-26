# `memcpy` Inline-Sizing Policy Investigation (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind exact 1-iter deltas, all checksums exact) from `d3283609`, cross-checked against existing `aarch64` held-out (`2026-12-22-memcpy-frontier.md`, `2026-12-26-csv-attrib.md`) and `x86-64` `appbench` (`2026-12-19-round14`, `2026-12-22-memcpy-frontier.md`) records.

## Verdict

**No threshold change flipped.** The current `memcpy` inline-sizing policy is already well-calibrated on both `x86-64` and `aarch64`. The headline `csv` serde (`-6.88M` in `__memcpy_avx_unaligned_erms`), `csv` `Writer::field` (`-3.04M` `aarch64` `memcpy`), and `ripgrep` `PikeVM` (`-21.45M` `__memcpy_avx_unaligned_erms`) deltas are **callgrind flat self-count illusions**: in total executed instructions, our inline `memcpy` pyramid **beats** glibc `__memcpy_avx_unaligned_erms` by **`-4.58M` (`-0.91%`) on `csv`** and **`-11.40M` (`-1.81%`) on `ripgrep`** (and beats musl `memcpy` on `aarch64` held-out by `json -0.91%`, `protobuf -1.51%`, `pulldown -1.52%`, `html -0.32%`).

## Current Policy End-to-End

1. **Constant-size (`pliron-clif-lower/src/lower.rs:13742` `small_mem_cap`):**
   - `aarch64`: `256 B` (matches LLVM-aarch64's exact boundary).
   - `x86-64`: `160 B` (LLVM-x64-linux is `128 B`; `160` captures the `136–160 B` cluster).
   - `wasm`: `128 B` (`memory.copy` bulk-memory op).
   - Emits all loads before stores (scalar chunks when slot-derived so `slotprom` can split fields, else `i8x16`).
2. **Runtime-size (`pliron-clif-lower/src/lower.rs:12640-12800`):**
   - `PLIRON_MEMFAST_SMALL` (`hotloop` with PGO / `loop` without): marks a site `small` when on a CFG cycle **or** in a function with `<= PLIRON_MEMFAST_SMALLFN` (`1024`) IR ops (drop glue excepted via `PLIRON_MEMFAST_NODROP`).
   - `small = true`: `small_copy_or_call_compact` (`PLIRON_MEMFAST_COMPACT`, default on) — `[1,3]`, `[4,7]`, `[8,15]`, `[16,32]` inline, `>32` calls libc.
   - `small = false`: `PLIRON_MEMFAST_BARE` (default on `aarch64`, **off on `x86-64`** unless `PLIRON_MEMFAST_BARE_X64=1`) emits a plain libc call on `aarch64`, and keeps the `[16,32]` diamond in front of libc on `x86-64`.
   - `PLIRON_MEMFAST_NOCOLD` (default on): skips `MEMFAST` in `is_cold` blocks.
   - `PLIRON_MEMFAST_STRIDE` (default on): drops tiers holding no multiple of a known stride.
   - `PLIRON_MEMFAST_LEAF=1` (`copyleaf.rs`): post-pipeline checked outlining of surviving non-loop `small` sites to a frameless `__pliron_copy_leaf` helper (`aarch64` FASTCC only; no `x86-64` FASTCC).

## `x86-64` Crossover Matrix (`csv` & `ripgrep`, exact `callgrind` deltas, checksums exact)

| Variant | `csv` Ir (vs `def`) | `csv` `.text` | `ripgrep` Ir (vs `def`) | `ripgrep` `.text` |
|---|---:|---:|---:|---:|
| `llvm` | `483,476,144` | `422,815` | `604,988,035` | `2,270,680` |
| **`def`** | **`500,752,888`** | **`444,864`** | **`628,276,994`** | **`2,709,276`** |
| `bare_x64` (`BARE_X64=1`) | `500,752,883` (`-5`) | `-64 B` | `628,276,637` (`-357`) | `-5,004 B` |
| `smallfn_max2` (`MAX=2`) | `500,752,888` (`0`) | `0 B` | `628,276,795` (`-199`) | `-6,096 B` |
| `smallmem128` (`SMALLMEM=128`) | `500,752,896` (`+8`) | `0 B` | `628,276,880` (`-114`) | `-14,408 B` |
| `drop8` (`[16,32]` non-loop) | `500,937,130` (`+184,242`) | `-320 B` | `628,276,559` (`-435`) | `-1,700 B` |
| `drop12` (`[8,32]` non-loop) | `502,618,182` (`+1,865,294`) | `-672 B` | `628,276,917` (`-77`) | `-2,608 B` |
| `smallfn0_bare` | `504,043,790` (`+3,290,902`) | `-1,932 B` | `628,263,481` (`-13,513`) | `-24,280 B` |
| `drop15` (`[1,32]` non-loop) | `504,521,860` (`+3,768,972`) | `-1,560 B` | `628,276,492` (`-502`) | `-5,604 B` |
| `drop14` (`[4,32]` non-loop) | `505,002,379` (`+4,249,491`) | `-896 B` | `628,276,825` (`-169`) | `-3,680 B` |
| `smallfn0` (`SMALLFN=0`) | `505,201,148` (`+4,448,260`) | `-1,408 B` | `628,276,896` (`-98`) | `-11,992 B` |
| `memfast0` (`MEMFAST=0`) | `505,330,352` (`+4,577,464`) | `-4,512 B` | `639,677,885` (`+11,400,891`) | `-53,584 B` |
| `small0` (`SMALL=0`) | `506,499,602` (`+5,746,714`) | `-3,092 B` | `634,056,366` (`+5,779,372`) | `-29,540 B` |

Every single dropped runtime-size tier hurts `csv` (`+184k` to `+5.75M`); disabling `MEMFAST` hurts `csv` **`+4.58M (+0.91%)`** and `ripgrep` **`+11.40M (+1.81%)`**.

## 10-Crate `x86-64` Sweep for the Three Candidate Refinements (all checksums exact)

| Crate | `def` Ir | `bare_x64` (`Ir` / `.text`) | `smallfn_max2` (`Ir` / `.text`) | `smallmem128` (`Ir` / `.text`) |
|---|---:|---:|---:|---:|
| `csv` | `500,752,888` | `-5` / `-64 B` | `0` / `0 B` | `+8` / `0 B` |
| `ripgrep` | `628,276,994` | `-357` / `-5,004 B` | `-199` / `-6,096 B` | `-114` / `-14,408 B` |
| `tokio` | `287,096,983` | `0` / `0 B` | `-3,226` / `0 B` | **`+1,796,747 (+0.63%)`** / `-528 B` |
| `httparse` | `126,900,012` | `0` / `0 B` | `0` / `0 B` | `0` / `0 B` |
| `image` | `463,160,657` | `+1,794` / `-1,464 B` | `+375` / `-76 B` | `+495` / `-188 B` |
| `arrow` | `214,583,787` | `0` / **`-14,148 B`** | `+288` / **`-3,384 B`** | `+248` / **`-384,980 B`** |
| `rayon` | `76,759,196` | `+632` / `0 B` | `-631` / `0 B` | `-157` / `-980 B` |
| `blake3` | `30,233,113` | `-1` / `0 B` | `-1,197` / `0 B` | `-1,197` / `0 B` |
| `zstd` | `342,718,627` | **`-380,270 (-0.11%)`** / **`-1,504 B`** | **`-204,617 (-0.06%)`** / **`-3,088 B`** | `-204,585` / `-40 B` |
| `sha2` | `102,735,316` | `0` / `0 B` | `-2` / **`-384 B`** | `0` / `0 B` |
| **Total (10 crates)** | — | **`-378,207` / `-22,184 B`** | **`-209,185` / `-13,028 B`** | **`+1,591,445` / `-401,124 B`** |

Why none were flipped default-on:
- **`PLIRON_SMALLMEM=128`:** regresses **`tokio +1.80M (+0.63%)`** (`160 B` stays; `arrow` `-385 KB` is noted for any future size-only mode).
- **`PLIRON_MEMFAST_SMALLFN_MAX=2`:** despite `-209k Ir / -13.0 KB` on popular crates, **previously rejected on `big-vps` `appbench`** (`docs/history/2026-12-19-round14-lutcorr-trampoline-mfmax-linux-dirt.md`): `serde_json +0.738%` and `hashbrown_100k +0.459%` exact instructions.
- **`PLIRON_MEMFAST_BARE_X64=1`:** wins **`-378.2k Ir` (`zstd -380.3k / -0.11%`) and `-22.2 KB` `.text`** across the 10 popular crates, **but** `2026-12-22-memcpy-frontier.md` logged a mixed `appbench` trade (`toml_roundtrip +0.341%`, `syn_parse +0.154%`, `petgraph_alloc +0.107%`, `bigint_modpow +0.098%` vs `hashbrown_100k -0.626%`, `tiny_skia_2d -0.139%`, `flate2_deflate -0.096%` for `-7.6 KB`). Left opt-in pending an explicit owner decision on whether to align `x86-64` with `aarch64` (`PLIRON_MEMFAST_BARE`).

## Adjacent `deserialize_string` Experiments (Tested & Reverted)

Both passed their `=0` / `=1` regression unit tests on `x86-64` (`big-vps`), then were **reverted** after the 9-crate sweep (`arrow` skipped; all checksums exact):

| Knob | What it did | 9-crate sweep result | Verdict |
|---|---|---|---|
| `PLIRON_VRP_BRIF_NONZERO=1` (`vrp.rs:228`) | Fold bare `brif c, T, F -> jump T` when `Ranges::at` proves `ulo > 0` or `slo > 0 \|\| shi < 0` | `csv 0`, `ripgrep +128 / -92 B`, `zstd +1,510 / +32 B`, `rayon +812`, rest `0/-1` | **Reverted** (flat; `deserialize_string`'s post-alloc zero check did not match this shape) |
| `PLIRON_X64_TEST_SIGNBIT=1` (`inst.isle:4681`) | Lower `(a & (1 << 63)) != 0` via 3 B macro-fused `testq r, r; js` instead of 5 B `btq r, 0x3f; jb` | **`csv +200,973 (+0.04%)`**, `ripgrep +443 / -208 B`, `zstd +1,341 / -80 B`, `image 0 / -20 B`, `tokio -1 / -16 B` | **Reverted** (`+1` insn per `deserialize_string` call on `csv`) |

## What Remains (Real Gaps Outside `memcpy` Policy)

- **`csv` `read_record` (`+5.93M Ir`, `+13.22M Dr`):** `loadfwd.rs` (`neon-burn` lane).
- **`ripgrep` `PikeVM` `SparseSet::len` (`+7.58M`):** `loadfwd.rs` (`neon-burn` lane); `block1206 -> block1208 -> block362` (`-7.57M` threading win vs `+12.26M` `regalloc2` spills; `2026-12-26-ripgrep-csv-x64-wave2.md`).
- **`ripgrep` `count_raw` scalar prologue (`+6.19M`):** `loopvec.rs` (`neon-arrow` lane).
- **`csv_core::writer::*` (`+4.00M` on `x86-64`, `+1.54M` net `Writer::field` on `aarch64`).**
- **Optional owner call:** flipping `PLIRON_MEMFAST_BARE_X64=1` trades `toml_roundtrip +0.34%` / `syn_parse +0.15%` (`appbench`) for `-378.2k Ir` / `-22.2 KB` (10 popular crates) + `hashbrown_100k -0.63%` + `x86-64`/`aarch64` parity.
