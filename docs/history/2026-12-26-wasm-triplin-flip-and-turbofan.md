# Wasm32 `PLIRON_VEC_TRIPLIN_CFG` Flip & Warm TurboFan Gap Findings (`2026-12-26`)

Follow-up to [`2026-12-26-wasm-p0-iabs-and-profiles.md`](2026-12-26-wasm-p0-iabs-and-profiles.md) (`9a3b02f7`).

## 1. `PLIRON_VEC_TRIPLIN_CFG` Sweep & `DEFAULT_ON` Flip

Built with `target/release/librustc_codegen_pliron.dylib` at `9a3b02f7` (`wasm32-unknown-unknown`, `-Zbuild-std=std,panic_abort`, `profile.release.package."*".codegen-units=1`, `tools/pliron-wasm-ld`) and compared `PLIRON_VEC_TRIPLIN_CFG=0` (`tc0`) vs `=1` (`tc1`):

### Byte-Level Impact (SHA256 + `wasm2wat`)

| Crate (mode) | `tc0` B | `tc1` B | Delta | SHA256 | Static SIMD (`tc0 -> tc1`) |
|---|---:|---:|---:|---|---|
| **`image` (`+simd128`)** | `412,484` | `412,913` | `+429 B` | diff | `filter_internal`: `simd 36 -> 91`, `v128.load 16 -> 24`, `v128.store 8 -> 10`, `bitselect 0 -> 10` |
| **`zstd` (`+simd128`)** | `222,636` | `222,804` | `+168 B` | diff | `simd 1,104 -> 1,112`, `v128.load 195 -> 199`, `v128.store 533 -> 537` |
| `sha2` (scalar) | `49,234` | `49,234` | `0 B` | **identical** (`24ebe341d3ec`) | preserved |
| `blake3` (`+simd128`) | `54,688` | `54,688` | `0 B` | **identical** (`706a362d4470`) | unchanged |
| `csv` (`+simd128`) | `167,316` | `167,316` | `0 B` | **identical** (`43841cbf751d`) | unchanged |
| `httparse` (`+simd128`) | `38,314` | `38,314` | `0 B` | **identical** (`2a03bbd6054f`) | unchanged |

### `--perturb=4 --rounds=5` Runtime & V8 CPU Profile (load avg `~89`, all checksums OK)

| Crate (mode) | LLVM ms | `tc0` vs LLVM `[min..max]` | `tc1` vs LLVM `[min..max]` | `tc1/tc0` `[min..max]` |
|---|---:|---|---|---|
| **`image` (`+simd128`)** | `37.5` | `63.2 ms` (`1.610x [1.506..1.846]`) | **`51.0 ms` (`1.431x [1.132..1.890]`)** | **`0.889x [0.752..1.024]`** |
| **`zstd` (`+simd128`)** | `53.9` | `52.1 ms` (`0.964x [0.918..0.968]`) | **`50.0 ms` (`0.957x [0.850..0.979]`)** | `0.993x [0.924..1.066]` |
| `sha2` (scalar) | `8.5` | `7.2 ms` (`0.857x [0.719..1.053]`) | `7.7 ms` (`0.900x [0.788..0.901]`) | bit-identical binary |

V8 CPU profile (`node:inspector`, `k_run(20)` after warmup) confirms the `image +simd128` win is real and not placement noise:
- `llvm`: `total_ticks=391`, `filter_internal=8`, `paeth=46`
- `tc0`: `total_ticks=716`, `filter_internal=87`, `paeth=64`
- **`tc1`**: `total_ticks=598` (**`-16.5%`**), **`filter_internal=18` (`-79%`)**, `paeth=56`

**Verdict:** Flipped `"PLIRON_VEC_TRIPLIN_CFG"` into `DEFAULT_ON` in `pliron-cfg/src/lib.rs` (off switch: `PLIRON_VEC_TRIPLIN_CFG=0`).

## 2. Warm V8 TurboFan ARM64 Codegen Findings (`ripgrep`, `httparse`)

Measured with real Liftoff feedback (`k_run(2) x 4`, `--print-wasm-code`). Note that cold `--no-liftoff --no-wasm-lazy-compilation` was misleading on `httparse` because it speculatively inlined `unreachable_default_msg -> panic -> panic_with_hook` (`3,954` insns, `bl=190`).

| Function | Side | `wat` lines | `local.set/tee` | `get->set` | ARM64 insns | `stack_ld` | `stack_st` | `mov` | `movz`/`movk` | `add` | `cmp` | `b.eq` | `bl` |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **`ripgrep` `PikeVM::search_imp`** | LLVM | `4,625` | `353` | `6` | **`5,466`** | `1,245` | `429` | `408` | `334`/`104` | `412` | `245` | `155` | `209` |
| **`ripgrep` `PikeVM::search_imp`** | pliron | `6,146` | **`1,097`** | **`227`** | **`6,316`** (`+15.6%`) | **`1,556`** (`+25%`) | **`689`** (`+61%`) | **`939`** (`2.30x`) | `268`/`26` | `280` | `351` | `145` | `127` |
| **`httparse` `parse_headers_iter_uninit`** | LLVM | `1,461` | — | — | **`1,774`** | `356` | `205` | `80` | `77`/`13` | `116` | `131` | `44` | `17` |
| **`httparse` `parse_headers_iter_uninit`** | pliron | `1,540` | — | — | **`1,419`** (`-20%`) | `214` | `174` | `92` | **`107`/`38`** | `80` | `153` | **`90`** (`2.05x`) | `19` |

### Key Conclusions
1. **`ripgrep` `PikeVM::search_imp` (`local.set/tee` `1,097` vs `353`, `77` vs `32` locals):**
   - TurboFan absorbs much of the raw WAT gap (`3.11x` `local.set/tee` -> `+15.6%` ARM64 insns), **but does not eliminate it**: `mov` is `2.30x` (`939` vs `408`), `stack_st` is `+61%` (`689` vs `429`), and `stack_ld` is `+25%` (`1,556` vs `1,245`).
   - Direct ARM64 inspection (e.g. `2b18..2b68`) reveals literal 4-cycle parallel-copy register permutations (`mov x16,x22; mov x22,x14; mov x14,x20; mov x20,x15; mov x15,x16; b`) repeated across `br` edges, matching `waffle`'s `local.get 60/66/66; local.set 54/71/68` edge transfers (`vendor/waffle/src/backend/localify.rs`, where `VINTER_BUDGET = 1 << 21` also caps `PLIRON_WCOAL_VAL`).
   - `global.get` (`75` vs `1`) is deliberate: `tools/pliron-wasm-ld/src/lib.rs:1174` keeps high-use large addresses as immutable GOT globals when `uses * (1 + sleb_len(v)) > 8 + uses * 3`.
2. **`httparse` `parse_headers_iter_uninit`:**
   - Warm TurboFan shows pliron is actually **smaller overall** (`1,419` vs `1,774` ARM64 insns, `stack_ld` `214` vs `356`, `add` `80` vs `116`, `ldrb` `66` vs `71`).
   - Missing `i32.load align=1` is **not** a cost bug: `pliron-wasm/src/lib.rs:11576` (`ma()`) uses `align=0` strictly as its `wpeep` volatile sentinel, and warm TurboFan shows no penalty on `ldr`/`add`.
   - The real differences in warm TurboFan are: **`b.eq` `90` vs `44` (`2.05x`, `wat` `eq=53 vs 31`, `br_if=104 vs 83`, `br_table=0 vs 8`)**, **`movz/movk` `107/38` vs `77/13`** (including `1051168` hoisted into 3 duplicate locals `12/13/18`), and **`1x` vs `2x` SWAR `0x7f7f7f7f` loops**.
3. **`zstd` cross-CGU `next_state` rejection (resolved by `codegen-units=1`):**
   - On the original `cgu=16` `target/wasm-pop` build (`1.134x`), `HuffmanDecoder::next_state` (`119` lines), `FSETable::next_state` (`94` lines), and `FSEDecoder::update_state` (`112` lines) were all out-of-line.
   - Under `profile.release.package."*".codegen-units=1` (matching `bench/wasm/run.sh`), **all three inline completely** (disappearing as symbols), cutting size `223,469 -> 222,636 B` (`-833 B`) and flipping `zstd +simd128` from `1.134x` to **`0.964x` vs LLVM** (`0.957x` with `tc1`). Note `codegen-units=1` regressed x86-64 `pulldown-cmark` (`+830k` in `2026-12-26-inliner-precision-audit.md`), so keep it scoped to wasm/std builds rather than global native defaults.
