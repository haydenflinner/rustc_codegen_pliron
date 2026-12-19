# 2026-12-18 — `wasmunwindtest` crash root cause and fix (`e6c06e16`)

## Failure

`tests/wasm/unwind` (`PLIRON_PROFILE=release python3 harness/gate.py --only wasm`)
passed `no panic returns ok`, `deep panic caught`, `payload`, and `nested drop+panic`,
printed `thread 'main' (1) panicked at src/main.rs:47:33: inner`, and then trapped with:

```text
RuntimeError: unreachable
    at _RNvCs1b4hlHRvWmW_14wasmunwindtest4main (wasm-function[10]:0xa36)
```

Reproduced identically with `PLIRON_CONSTINTER=0` and
`PLIRON_CONSTINTER=0 PLIRON_INDUCT=0`.

## Root cause

Disassembling `wasm-function[10]` around `0xa36` showed a missing `eh_check` right
after calling `do_call` for `catch_unwind(|| { let r = catch_unwind(|| panic!("inner")); resume_unwind(r.unwrap_err()); })`:

```wasm
 000a34: call 6 <...catch_unwind::do_call...>
 000a36: unreachable
```

Tracking `call fn9(v9)` across `PLIRON_CLIF=wasmunwindtest4main PLIRON_CLIF_STEPS=1`:

- `[0]` initial: `call fn9(v9) | v353 = load.i32 notrap aligned v3 | brif v353, block60, block264`
- `[5]` after `jumpthread`: `call fn9(v9) | v353 = load.i32 notrap aligned v3 | brif v353, block60, block63`
- `[14]` after `loadfwd`: `v353 -> v350 | call fn9(v9) | brif.i32 v353, block60, block63`
- `[27]` after `vrp`: `call fn9(v9) | jump block63`
- `[40]` after `mergechain`: `call fn9(v9) | trap user3`

Why `loadfwd` forwarded the stale `0` flag (`v350`) across `call fn9(v9)`:

1. In `do_call` (`fn9`), `resume_unwind` is followed by `llvm.unreachable`, so
   `pliron-ir-opt/src/nowrite.rs` marks `do_call` as `nowrite = Some(false)`
   ("write-free only on normal return; may write on unwind path").
2. On real EH (`try_call` / DWARF / SEH), `loadfwd::write_free` distinguishes
   `TryCall` (`strict || eh`) from `Call` (`nowrite.contains_key`).
3. On emulated EH (wasm, and COFF with `PLIRON_SEH=0`), `lower.rs` lowers
   `invoke` and may-throw calls to plain Cranelift `Call`s that return normally
   with `__pliron_eh.flag = 1` and unwind-path writes. `lower.rs:9295` still
   inserted `nowrite = Some(false)` into `self.nowrite`, so `loadfwd` treated
   `call fn9(v9)` as write-free and forwarded the prior `__pliron_eh.flag` value.

## Verification

- `PLIRON_LOADFWD=0` alone made `wasmunwindtest` pass (`unwind test done`).
- Fix (`e6c06e16`, unconditional correctness guard in `pliron-clif-lower/src/lower.rs`):
  when `emulated_eh = self.eh_data.is_some() && !self.seh()`, only insert into
  `self.nowrite` when `strict || !maythrow`. Non-EH and real-EH (DWARF/SEH) builds
  are byte-identical (`bench/wasm` stayed `124,217 B`).
- `wasmunwindtest` passes under default flags (`unwind test done`, exit 0).
- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm` passed (26.0s,
  all six sysroot legs including `unk-core`, `unk-std`, `wasi-libc`, `wasi`,
  `eh-unk`, and `eh`).
