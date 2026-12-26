# Audit: `PLIRON_NARROWEXT` bit 2048 vs AArch64 `get_ext_mode` (2026-12-26)

## Verdict: real latent miscompile (not merely theoretical)

While testing `PLIRON_TAILCC_RET_UEXT` during tokio wave 2, `gate.py` caught
three miscompiles (`tests/narrowlsr`, `tests/narrowext`, `tests/cmp3`). Tracing
them revealed a mismatch between `AArch64ABIMachineSpec::get_ext_mode` and the
three `ArgumentExtension::Uext` readers in `isa/aarch64/lower/isle.rs`.

## The mismatch

`vendor/cranelift-codegen/src/isa/aarch64/abi.rs:1551` defines:

```rust
fn get_ext_mode(
    call_conv: isa::CallConv,
    specified: ir::ArgumentExtension,
    location: ABIArgLocation,
) -> ir::ArgumentExtension {
    if call_conv == isa::CallConv::AppleAarch64 && location == ABIArgLocation::Reg {
        specified
    } else {
        ir::ArgumentExtension::None
    }
}
```

Every ABI extension site in `machinst/abi.rs` (`gen_copy_regs_to_retval` line
2089, `gen_call_args` line 2354, incoming arg setup lines 2004 / 2487) obeys
`get_ext_mode`. So Cranelift **only** emits callee/caller zero-extension when:
1. `call_conv == CallConv::AppleAarch64`, AND
2. the slot is in a register (`ABIArgLocation::Reg`), not on the stack.

For `CallConv::Tail`, `CallConv::SystemV`, and stack-passed arguments/returns
even under `AppleAarch64`, `get_ext_mode` returns `ArgumentExtension::None` —
the callee/caller emits no `uxtb`/`uxth` (confirmed on `tests/narrowext`'s
`sum8`: `function u0:0(i8, i8) -> i8 uext tail` lowered to `add w2, w2, w3; ret`
with no `uxtb`).

However, three sites in `vendor/cranelift-codegen/src/isa/aarch64/lower/isle.rs`
trust `ArgumentExtension::Uext` **unconditionally**, without checking
`call_conv` or register location:

1. `narrow_uext_clean` (line 199, gated by `narrowext_part(2048)`):
   `Call`/`CallIndirect`/`TryCall`/`TryCallIndirect` return slots.
2. `i32_uext_clean` (line 323, gated by `PLIRON_UEXT32_CLEAN`):
   `Call`/`CallIndirect`/`TryCall`/`TryCallIndirect` return slots (note: `make_sig`
   only attaches `uext` to `t.bits() < 32`, so this site is unreachable from
   `pliron-clif-lower` today, though reachable from raw CLIF).
3. `build_clean_blockparams` (line 355, entry params):
   `f.signature.params.get(i)` for entry block parameters.

## Why it has mostly stayed hidden in default builds

- **`CallConv::Tail`:** `PLIRON_TAILCC_NOEXT` (`pliron-clif-lower/src/lower.rs:215`)
  is default-on and strips `ArgExt::Zext`/`Sext` from `Tail` signatures, so
  `Tail` signatures never carry `uext` unless `PLIRON_TAILCC_NOEXT=0` or a pass
  like `PLIRON_TAILCC_RET_UEXT` adds it.
- **`CallConv::SystemV` (Linux `aarch64-unknown-linux-musl`):** `src/type_of.rs:28`
  forwards rustc's `ArgAttributes::arg_ext` directly. For `bool` returns, rustc
  emits `0/1` values in `w0` anyway. For **external C/FFI** or non-`bool`
  `uext`-annotated `SystemV` functions (including any `i8`/`i16` parameter or
  return with `ArgExt::Zext` that undergoes wrapping arithmetic without a final
  mask), **the trust is unsound today** — `SystemV` callers and callees do not
  guarantee zeroed bits 8..31.
- **`CallConv::AppleAarch64` stack arguments (9th+ int param):** `get_ext_mode`
  returns `None` for `ABIArgLocation::Stack`, yet `build_clean_blockparams`
  (line 355) still treats `f.signature.params[i].extension == Uext` as clean.

## Recommended fix (separate commit)

1. Gate `lower/isle.rs:199`, `323`, and `355` on
   `sig.call_conv == CallConv::AppleAarch64` **and** register location (for
   entry params, index within the GPR arg regs; or query `ABIArgSlot::Reg` via
   `get_ext_mode`).
2. Before flipping that on `aarch64-unknown-linux-musl`, measure whether
   tightening `SystemV` costs `uxtb`s on `bool` returns across the 10 popular
   crates (if so, distinguish `bool` / `noundef` 0..=1 guarantees from general
   `u8`/`u16` `Zext` rather than conflating them with `get_ext_mode`).
3. Keep `PLIRON_TAILCC_NOEXT` untouched unless `get_ext_mode` itself is extended
   to honor `Uext` on `CallConv::Tail`.

This audit is filed as documentation only (no code change) so the `httparse`
x86-64 lane stays focused and Linux AArch64 `bool` codegen is not perturbed
without a dedicated A/B sweep.
