# 2026-12-20: Constant 1-byte `.rodata` load & `memcmp` folding (`PLIRON_CONST_BYTE`)

## Attribution

In `rust-html-rewriter` (`selectors::parser::parse_attribute_flags` and
`cssparser::nth::parse_nth`), 1-byte constant string comparisons (`"i"`,
`"s"`, `"n"`) survived to final aarch64 assembly as `.rodata` loads instead
of LLVM's `cmp wN, #0x69` / `cmp wN, #0x73`:

```asm
; pliron (baseline, a10afe65)
ldrb w1, [x30]
adrp x0, 0x1000b1000
add  x0, x0, #0x11c       ; 0x69 ('i')
ldrb w3, [x0]
mov  w2, #0x1
cmp  w1, w3
b.eq ...
adrp x0, 0x1000b1000
add  x0, x0, #0x11d       ; 0x73 ('s')
ldrb w0, [x0]
cmp  w1, w0
b.ne ...

; llvm
cmp  w8, #0x69
b.eq ...
cmp  w8, #0x73
b.ne ...
```

A minimal 3-function reproducer (`eq_bytes_i_s`, `eq_i_s`, `eq_ci_i_s`)
isolated two separate guards responsible for both forms:

1. **`pliron-clif-lower/src/lower.rs::const_tables`** excluded 1-byte
   immutable globals (`!(2..=4096).contains(&size)` — lowered from 16 to 2
   when `memcmpk` learned `starts_with(b"\xFF\xFE")`, never to 1). Because
   `eq_ignore_ascii_case("i")` lowers as a loop whose byte pointer is a
   block param initialized to the global symbol, `pliron-ir-opt::constload`
   cannot see the load at IR time. `s_clif_constload` (`fold_const_loads`)
   already handles `load.i8`/`uload8`/`sload8`, so excluding size-1 globals
   from `Pipe::const_tables` blocked both `eq_ci_i_s` and post-`memcmpk`
   folding in `clif_constload2`.
2. **`pliron-clif-opt/src/memcmpk.rs::run_with` and `expand`** skipped
   `const_tables` folding when `n == 1` (`if fold && n > 1`), emitting
   `uload8(a); uload8(b); isub` for `eq_i_s`, `parse_attribute_flags`, and
   `parse_nth`.

`bytescan.rs:88` slices `bytes.get(off..off.checked_add(256)?)` and
`stepcache.rs:546` hashes `const_tables` bytes directly, so lowering the
minimum size to 1 is safe for all existing consumers.

## Change (default-off)

Added opt-in `PLIRON_CONST_BYTE=1` covering both sites:
- `pliron-clif-lower/src/lower.rs::const_tables`: `min_size = 1` when enabled.
- `pliron-clif-opt/src/memcmpk.rs`: fold 1-byte `const_tables` operands in
  `expand` (`iconst.i32` zero-extended from `u8`) when `PLIRON_CONST_BYTE=1`
  and `PLIRON_MEMCMPK_CONST!=0` on little-endian targets.
- Regression test: `pliron-clif-opt/tests/memcmpk_const_byte.rs` (verifies
  unsigned `0xff -> 255` RHS folding, `'i' -> 105` LHS folding, empty-table
  preservation, and `fold_const_loads` on a 1-byte `load.i8`).

## Measurements (macOS aarch64, release dylib)

### Reproducer (`eq_i_s`, `eq_ci_i_s`, `eq_bytes_i_s`)
- `eq_i_s`: `108 -> 52 B` (`-51.9%`), instruction-identical to `eq_bytes_i_s`
  (`cmp w10, #0x69`, `cmp w10, #0x73`).
- `eq_ci_i_s`: `124 -> 68 B` (`-45.2%`), both `to_ascii_lowercase` chains on
  `'i'` and `'s'` fold out completely into `cmp w13, #0x69` and
  `cmp w13, #0x73`.

### `rust-html-rewriter`
- `parse_attribute_flags`: `576 -> 544 B` (`-32 B`), matches LLVM
  (`cmp w2, #0x69`, `cmp w2, #0x73`).
- 6 symbols changed, `-128 B` total (`__text` rounded to `999,424 B` on both):
  - `OnTagNameExpr::compile`: `1,232 -> 1,184 B` (`-48 B`)
  - `parse_nth`: `3,232 -> 3,184 B` (`-48 B`)
  - `parse_attribute_flags`: `576 -> 544 B` (`-32 B`)
  - `consume_unquoted_url_internal`: `1,536 -> 1,504 B` (`-32 B`)
  - `TextDecoder::feed_text`: `1,600 -> 1,584 B` (`-16 B`)
  - `consume_until_end_of_block`: `480 -> 528 B` (`+48 B`; identical 124-line
    disassembly, alignment shift)
- `bench/heldout/ab.py` (7 rounds): `wall 4.988 -> 4.846 ms (0.971x)`,
  `ins 112.37M -> 108.38M (0.965x)`, `cyc 23.97M -> 23.67M (0.987x)`
  (within the macOS `/usr/bin/time -l` noise floor; 5-round check gave
  `0.977x / 0.983x / 0.973x`).

### `ctime-v3` (14 crates, exact machine-code bytes, `--runs 1 --no-interleave`)
- Total: `4,389,739 -> 4,389,419 B` (`-320 B`, `SIZ 1.1897 -> 1.1895`).
- Non-zero crates:
  - `syn`: `753,660 -> 753,468 B` (`-192 B`)
  - `serde-json`: `89,264 -> 89,088 B` (`-176 B`, `-0.20%`)
  - `regex-syntax`: `262,880 -> 262,864 B` (`-16 B`)
  - `regex-automata`: `688,994 -> 689,058 B` (`+64 B` in 16-CGU rlib; in
    single-CGU obj only 2 symbols change for `+0 B` net:
    `interpolate_string_into0` `-16 B` / `697 -> 694` lines,
    `small_sort_general_with_scratch` `+16 B` constant-pool alignment with
    identical 352-line disassembly).
- All other 10 crates: `+0 B`.

## Status

Flipped into `DEFAULT_ON` (`pliron-cfg/src/lib.rs`; `PLIRON_CONST_BYTE=0`
disables). Verdict reasoning: although the total byte delta is small
(`-320 B` across `4.39 MB` of `ctime-v3`, `-128 B` on `rust-html-rewriter`),
the change is strictly closer to correct codegen — a 1-byte constant
`.rodata` load is never better than `cmp`-immediate on any supported target
(no downside case exists), it removes real dynamic loads on paths that
execute them, and `parse_attribute_flags` now matches LLVM exactly. This is
residual elimination, closing one named item permanently.

Dual-platform gates:
- macOS aarch64: `gate.py` passed (`159/159` jobs in `827.3s`).
- `big-vps` x86-64: `gate.py` `160/161` (`1715.7s`); sole failure was
  `fuzzreg` `seed1276` `compile-timeout` under concurrent `polars_core`/`lina`
  wasm load. Standalone rerun compiled in `14.7s` and matched stock rustc
  (`hash: 13973626511912071725`).
