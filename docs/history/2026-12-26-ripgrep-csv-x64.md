# `ripgrep` & `csv` x86-64 Wave 1 (`2026-12-26`)

Measured on `big-vps` (`valgrind-3.27.1` callgrind with `--dump-instr=yes --compress-pos=no --compress-strings=no`, 1-iter delta) at `ffff6053` (including `PLIRON_INLINE_ALWAYS_TF`, `PLIRON_STOREMERGE`, `PLIRON_TLS_IE_BIN`, and `PLIRON_X64_TLS_FS`).

## Baselines at `ffff6053`
- **`ripgrep` x86-64:** LLVM `604,989,619` (`.text 2,270,680 B`), pliron `630,076,259` (`.text 2,715,908 B`, **`1.0415x`, `+25.09M`**).
- **`csv` x86-64:** LLVM `483,476,144` (`.text 422,815 B`), pliron `506,791,378` (`.text 444,912 B`, **`1.0482x`, `+23.32M`**).

## Attribution (self counts, `dump-instr=yes`)

### `ripgrep` (`+25.09M` total)
1. **`PikeVM::search_imp` (`+14.73M` net:** `514.64M -> 550.82M`, minus `-21.45M` `__memcpy_avx_unaligned_erms` LLVM calls out-of-line):
   - **`block1206 -> block1208 -> block362` (`+7.41M`, open — `jumpthread.rs`):** `block1206` passes `0` for `v1865` into zero-inst `block1208(v1865, v23320, v23322): brif v1865, block2230, block362`, emitting `xor esi, esi; test sil, sil; jne` (`2.47M × 3`) on `block1206` and `sete sil; jmp` on `block1209`.
   - **`v2+168` / `v2+72` `SparseSet::len` reload (`+7.58M`, open — `loadfwd.rs` overlap):** `store.i32 [dense+4*i], id` precedes `v1938 = load [v2+168]; v28737 = iadd v1938, 1; store v28737, [v2+168]`. Because `v28737` is live into 20+ successors, `store_x64_add_mem` cannot fold it (`mov 1; add [mem]; mov [mem]` vs LLVM's `inc [mem]` using a register-held `old_len`).
2. **`memchr::count_raw::find_avx2` (`7.33M -> 13.90M`, `+6.57M`, 1.90× LLVM):**
   - **4× 18-insn SWAR `popcnt` inside `block200` 128 B loop (`+3.64M`, closed `-1.80M` by `PLIRON_X64_POPCNT_SSSE3`):** `#[target_feature(enable = "avx2")]` does not enable `+popcnt`, so `do_popcnt $I32` emitted four copies of the 18-insn `0x77777777` SWAR loop (72 insns per 128 B vs LLVM's 30-insn `vpsadbw`/`vpshufb` loop).
   - **Unvectorized scalar prologue/epilogue (`+6.19M`, open — `loopvec.rs`, `neon-arrow` lane):** `20e3a0` (`0.455M × 7`) and `20e5b3` (`0.429M × 7`) stay scalar while LLVM auto-vectorized them (`1adf80`, `vpmovzxbq; vpand; vpaddq`).
3. **`SlimAVX2<4>::find` (`5.99M -> 7.51M`, `+1.52M`, open):** 6 `vmovups ymm, [rsp+0x80..0x120]` Teddy-mask reloads inside the inner loop (`+0.76M`), plus `vmovups; vpcmpeqb; vpmovmskb; cmp -1; je` instead of `vptest; je` (`+0.25M`; `vptest` is not yet in `cranelift-assembler-x64`).
4. **`dfa::search::find_fwd` (`+0.53M`) + `start_state_forward` (`+0.68M`).**

### `csv` (`+23.32M` total)
1. **`csv_core::Reader::read_record` (`207.79M -> 219.76M`, `+11.96M`):**
   - **Duplicate `u8 + u8` (`i32` in `block33` vs `i64` in `block37`, `+6.04M`, closed by `PLIRON_REDUCE_PUSH_ONEUSE=iadd`):** `opts/extends.isle:96` pushed `ireduce.i32` through a live multi-use `iadd.i64`, emitting `movzx r10d, r13b; add r10d, r12d` for the bounds check AND repeating `movzx r10d, r13b; add r10, r12` for the table index.
   - **`movzx; test r12b, 1; je` vs `cmp byte [mem], 0; je` (`+3.02M`, open):** `store notrap v127, v1` (`self.line` at `+0`) sits between `v112 = load.i8 v103+354` and `brif (band v112, 1)`, blocking `x64` memory-color sinking into `test byte [mem], 1`.
   - **`[rsi]` reload + `lea/cmove` (`+3.02M`, open — `loadfwd`/`memoff`):** reloads `self.line` every DFA step (`mov [rsi]; lea +1; cmp 10; cmove; mov [rsi]`) instead of register-hoisted `sete + add`.
2. **Deserialization + validation (`+9.06M` net across `visit_map`/`deserialize_struct`/`deserialize_string`/`validate`/`PhantomData`).**
3. **`csv_core::writer::*` (`+4.00M`: `quote +1.77M`, `terminator +0.77M`, `field +0.76M`, `write_record +0.54M`, `delimiter +0.16M`).**

## Landed Wave 1 Changes (opt-in `ed958ec9`, then default-on)
1. **`PLIRON_X64_POPCNT_SSSE3`** (default on, `=0` off; `vendor/cranelift-codegen/src/isa/x64/{inst,lower}.isle`, `lower/isle.rs`, keyed in `stepcache.rs::VENDOR_KNOBS`): when `has_ssse3()` is true without native `POPCNT`, lowers scalar `do_popcnt` (`$I32` / `$I64`) via Mula's `pshufb` nibble lookup + `psadbw` (9 insns, zero `imul`, VEX `_or_avx` when AVX is active) instead of the 18-insn SWAR sequence.
2. **`PLIRON_REDUCE_PUSH_ONEUSE`** (default `iadd`, `=0` off, `=1` all ops, `=uextadd` `uextend`-operand `Iadd` only; `vendor/cranelift-codegen/src/opts.rs`, keyed in `stepcache.rs::VENDOR_KNOBS`): blocks `opts/extends.isle`'s `ireduce` push through a multi-use `<=64`-bit `iadd` so `egraph` keeps the shared wide `iadd` instead of duplicating an `i32` copy. (`=1` across all ops won `-6.04M` in `csv` and `-235k` in `zstd`, but caused `+1.61M` `mov`/`jmp` noise in `PikeVM`, `+508k` in `arrow`, and `+163k` in `tokio`; scoping to `iadd` preserved 100% of `csv`'s `-6.04M` with zero regressions across all 10 crates.)

Tests: `pliron-clif-opt/tests/x64_rgcsv_wave1.rs` (2 tests, `=0` vs active child checks for both knobs).

## 10-Crate x86-64 Flatness Sweep (`big-vps`, checksums exact)

| Crate | `def` (`ffff6053`) | `POPCNT_SSSE3=1` | `REDUCE_PUSH=1` | `REDUCE_PUSH=iadd` | `both (iadd)` |
|---|---:|---:|---:|---:|---:|
| **`ripgrep`** | 630,076,007 | **628,277,002 (-1.80M)** | 631,689,219 (+1.61M) | 630,076,045 (+0.0k) | **628,276,954 (-1.80M, -1,556 B)** |
| **`csv`** | 506,791,378 | 506,791,378 (0) | **500,752,888 (-6.04M)** | **500,752,888 (-6.04M)** | **500,752,888 (-6.04M, -48 B)** |
| rayon | 79,383,251 | 79,382,774 (-0.5k) | 79,382,777 (-0.5k) | 79,381,987 (-1.3k) | — |
| blake3 | 34,474,019 | 34,474,019 (0) | 34,465,517 (-8.5k) | 34,475,216 (+1.2k) | — |
| zstd | 342,719,434 | 342,719,434 (0) | 342,484,447 (-235.0k) | 341,874,186 (-845.2k) | 342,719,870 (+0.4k, -96 B) |
| image | 511,664,879 | 511,664,879 (0) | 511,720,249 (+55.4k) | 511,664,005 (-0.9k) | — |
| arrow | 214,583,801 | 214,583,801 (0) | 215,091,706 (+507.9k) | 214,583,800 (-0.0k) | — |
| sha2 | 102,735,316 | 102,735,316 (0) | 102,737,463 (+2.1k) | 102,735,315 (-0.0k) | — |
| httparse | 126,900,019 | 126,900,032 (+0.0k) | 126,840,033 (-60.0k) | 126,900,032 (+0.0k) | — |
| tokio | 287,096,995 | 287,096,982 (-0.0k) | 287,259,851 (+162.9k) | 287,096,993 (-0.0k) | — |

Against LLVM baselines (`ripgrep 604.99M`, `csv 483.48M`):
- `ripgrep` x86-64: `1.0415x -> 1.0385x` (`630.08M -> 628.28M`, **`-1.80M`**, `.text -1,556 B`)
- `csv` x86-64: `1.0482x -> 1.0357x` (`506.79M -> 500.75M`, **`-6.04M`**, `.text -48 B`)
