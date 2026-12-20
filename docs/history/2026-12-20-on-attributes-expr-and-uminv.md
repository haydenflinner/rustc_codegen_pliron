# `OnAttributesExpr` duplication attribution + `PLIRON_LOOPVEC_BAND1_ALLTRUE`

Date: 2026-12-20
Base: `dafb3cbe` (following `PLIRON_INLINE_SWITCHSHAPE` flip)

## 1. `OnAttributesExpr::compile_expr` attribution (`32,896 B` vs LLVM `9,460 B`)

Measured on `rust-html-rewriter` (macOS aarch64, `target/fast` at `dafb3cbe`):

- **LLVM:** `47` `OnAttributesExpr` symbols, **`9,460 B` total** (`25` unique mnemonic hashes)
- **PLIRON:** `67` `OnAttributesExpr` symbols, **`32,896 B` total** (`42` unique mnemonic hashes; **`+23,436 B`, `3.48×`**)

### Correction to prior notes

The `40 cmeq.16b, 10 movi.16b` sequence noted in
[`2026-12-20-selectors-vm-residual.md`](2026-12-20-selectors-vm-residual.md)
is **not** `eq_ignore_ascii_case` and **not** `AttributeMatcher::find()`.
Disassembly of `compiles1_0s_0Bd_` (`0x100042104..0x100042174`) shows:

```asm
movi.16b v1, #0x20   ; ' '
movi.16b v2, #0xa    ; '\n'
movi.16b v3, #0xd    ; '\r'
movi.16b v4, #0x9    ; '\t'
movi.16b v5, #0xc    ; '\x0c'
```

It is **`loopvec` (unroll=4) vectorizing `is_attr_whitespace(b)`** inside
`class.split(|&b| is_attr_whitespace(b))` (`lol_html-2.7.0/src/selectors_vm/attribute_matcher.rs:13-15,133`),
used by `has_class` / `matches_splitted_by_whitespace`. (`CaseSensitivity::eq`
remains an out-of-line `bl` call in `compiles1_0s_0Bd_`.) Total `cmeq.16b`
across all 67 `OnAttributesExpr` symbols: **`240`** (`6 × 40`).

### Answering (a) / (b) / (c)

- **(a) Monomorphization producing byte-identical machine code for ICF? NO.**
  The 4 copies of `compiles1_0s_0` have 4 **distinct** mnemonic hashes
  (`667b624bb4`, `63352ba6cf`, `886f8d5d86`, `ee2a8660e8`), because `!f`
  inverts the return value and the `call_once::vtable` shims take ownership
  and call `drop_glue<AttrExprOperands>` (`bl=11`). LLVM does not fold them
  either; an ICF pass would not recover this gap.
- **(b) Vectorizer firing inside each instantiation? YES.** `loopvec` expands
  `is_attr_whitespace` (`40 cmeq.16b`, `10 movi.16b`) inside every copy of
  `compiles1_0s_0` (plus `find()` remains scalar inside each copy).
- **(c) Small-function inline-then-duplicate across wrappers/vtables? YES —
  primary multiplier.** Because `inline` runs before `loopvec`, it sees each
  closure body `f` as small IR and clones it into all 3 wrappers even though
  `f` is address-taken (`Box::new(f)` → survives out-of-line):

| Symbol (`compiles1_0s_0`) | LLVM | PLIRON | Delta |
|---|---:|---:|---:|
| Closure body `f` (`compiles1_0s_0Bd_`) | `444 B` (`110` insns) | `1,648 B` (`411` insns, `40 cmeq`) | `+1,204 B` |
| Negation wrapper `!f` (`compile_expr...`) | **`24 B`** (`5` insns: `bl f; eor w0, #1; ret`) | **`1,632 B`** (`405` insns, `40 cmeq`) | **`+1,608 B`** |
| `vtable::call_once` (`f`) | `172–352 B` | `1,584 B` (`396` insns, `bl=11`) | `~+1,232 B` |
| `vtable::call_once` (`!f`) | `172–352 B` | `1,584 B` (`394` insns, `bl=11`) | `~+1,232 B` |
| **Total (1 of 7 closures)** | **`~1,000 B`** | **`6,448 B`** | **`+5,448 B` (`6.4×`)** |

The same 4× duplication repeats on the non-whitespace closures:
- `compiles1_0s3_0`: `1,072 + 1,072 + 1,072 + 1,088 = 4,304 B` (vs LLVM `~1,264 B`, `3.4×`)
- `compiles1_0s0_0`: `944 + 928 + 944 + 928 = 3,744 B` (vs LLVM `~976 B`, `3.8×`)
- `compiles_00`: `944 + 944 + 976 + 976 = 3,840 B` (vs LLVM `~952 B`, `4.0×`)
- `compiles1_0s2_0`: `624 × 4 = 2,496 B` (vs LLVM `~672 B`, `3.7×`)
- `compiles1_0s1_0`: `608 + 624 + 688 + 688 = 2,608 B` (vs LLVM `~524 B`, `5.0×`)
- `compiles1_00`: `528 + 528 + 448 + 448 = 1,952 B` (vs LLVM `~764 B`, `2.6×`)

### Deferred fix shape

No ICF pass needed. The right fix is in `pliron-ir-opt/src/inline.rs`:
1. Do not clone a non-trivial **address-taken** closure `f` into thin
   negation wrappers (`!f`: match LLVM's `24 B` `bl f; eor w0, #1; ret`) or
   `FnOnce::call_once::vtable` shims — estimated **`~15–18 KB`** on
   `OnAttributesExpr` alone, and general across Rust's boxed-closure idiom.
2. Separately evaluate whether `loopvec` unroll=4 on 5-byte `is_attr_whitespace`
   splits (short HTML class attributes) is worth its code-size cost.

## 2. Default-off fix: `PLIRON_LOOPVEC_BAND1_ALLTRUE=1` (`uminv.16b`)

`vendor/cranelift-codegen/src/isa/aarch64/lower.isle:534` already lowers
`vall_true` to `uminv bn, vm.16b` (and x86-64 `lower.isle:6155` lowers it to
`pcmpeq` + `pmovmskb`/`ptest`; wasm uses `i8x16.all_true`). `loopvec.rs:5020-5055`
was still emitting a 4-step `shuffle`+`band` (`ext.16b`+`and.16b`) tree for
`post_mask == Some(1)` `band` reductions.

Implemented behind default-off **`PLIRON_LOOPVEC_BAND1_ALLTRUE=1`** in
`pliron-clif-opt/src/loopvec.rs`: for any 128-bit `Opcode::Band` reduction with
`post_mask == Some(1)`, emit `vall_true(band(v, splat(1)))` (`uextend` if
`r.aty != i8`), which is exact-equal to `((acc0 & v[0] & ...) & 1)` for all
lane values (including non-bool values like `0b10` & `0b01`).

- Integration test: `pliron-clif-opt/tests/loopvec_band1_alltrue.rs`
  (verifies `VallTrue >= 1`, `Shuffle == 0`, and `diffcheck` OK).
- Standalone `eq_ci` (`a.eq_ignore_ascii_case(b)`, macOS arm64, `target/fast`):
  - Before (`=0`): `123` instructions, two 8-instruction `ext.16b`+`and.16b` trees
  - After (`=1`): **`115` instructions (`-8` insns / `-32 B`)**, zero `ext.16b`,
    two `and.16b` + `uminv.16b` pairs sharing hoisted `movi.16b #0x1`
