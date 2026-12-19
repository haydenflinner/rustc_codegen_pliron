# Unwired minimal crash reproducers

Files in this directory are **NOT** wired into `test.sh` or `harness/gate.py`
so `main` stays green while the codegen lane fixes them. Move each into
`tests/` (and add a `test.sh` stanza or corpus test) together with its fix.

## 1. `serde_json_deadconst_xzrfold.clif` — `serde_json-1.0.154` `SIGSEGV` (`rc = -11`)

- **Origin**: `tests/test.rs::test_effectively_string_keys` on `aarch64-apple-darwin`
  (measured at `86364df5`; reproduces identically across `PLIRON_OPT=0`).
- **Faulting site**: `IntoIter<String, Value>::next +84` (`str q21, [x8]`, `far = 0x1`,
  write abort `esr = 0x92000046`).
- **Caller**: `<BTreeMap<Wrapper, i32> as Deserialize>::deserialize::<serde_json::Value>`.
  In `block21 -> block40`, `mov x0, sp` (`v1981 = stack_addr.i64 ss4`) is dropped,
  leaving stale `x0 = 1` from `block19` (`const0 = {1, 0}` via `mov w0, #1; fmov h26, w0`).
  `block40` then passes `x0` as `sret` in `x8` to `IntoIter::next` (the back-edge from
  `block47` correctly emits `mov x0, sp`).
- **Bisect matrix** (`serde_json` `tests/test.rs::test_effectively_string_keys`):
  - **Fixes (`rc = 0`)**: `PLIRON_REMAT=0`, `PLIRON_REMAT_STORE=0`, `PLIRON_DEADCONST=0`, `PLIRON_XZRFOLD=0` (with `PLIRON_REMAT=0`, all 77/77 `tests/test.rs` pass).
  - **Still crashes (`rc = -11`)**: `PLIRON_OPT=0`, `PLIRON_X16_BASECACHE=0`, `PLIRON_X17=0`, `PLIRON_RA2_POSTOPT=0`, `PLIRON_RA2_REGION=0`, `PLIRON_RA2_SPILLHOIST=0`, `PLIRON_RELOADCSE=0`, `PLIRON_SPILLCSE=0`, `PLIRON_RELOADCSE_ANY=0`, `PLIRON_REMATW=0`, `PLIRON_REMAT_SADDR=0`, `PLIRON_PLACEFIX=0`, `PLIRON_VCONST_DEDUP=0`, `PLIRON_MCP=0`.
- **Disassembly diff**:
  - `PLIRON_XZRFOLD=0`: `mov w0, wzr; str x0, [sp, #0x198]; mov x0, sp; b block40` (passes).
  - `PLIRON_DEADCONST=0`: keeps `Inst 22` (`mov x0, sp`), skips `mov x0, sp` after `str xzr, [sp, #0x198]` (passes by luck because `x0` was not clobbered).
  - Default (all on): `PLIRON_DEADCONST` (`vcode.rs:5413-5448`) squashes `Inst 22` (`mov x0, sp`) because `Inst 23-pre` spills to `dead_slots` (`PLIRON_REMAT_STORE`), and `PLIRON_XZRFOLD` (`vcode.rs:2488-2506`) skips `Inst 36` and rewrites `Inst 37-pre #1` to `str xzr`, leaving `Inst 37-pre #2` (`Move { from: stack4, to: p0i }`) unemitted.
- **Regression status**: **longstanding** (`3577fbd8` xzrfold, `9589c9f7` dead_slots, `d87a7bdd` deadconst).

## 2. `tokio_isb_align.rs` — `tokio-1.54.1` `SIGILL` (`rc = -4`)

- **Origin**: `unittests src/lib.rs::runtime::time::tests::change_waker` on
  `aarch64-apple-darwin` (measured at `86364df5`). Also hits `drop_timer`,
  `reset_future`, `single_timer`, and `mpsc::list::Tx::find_block`.
- **Faulting site**: `___pliron_llvm_aarch64_isb` placed at `0x10002742b` (`mod 4 == 3`)
  immediately after a 43-byte inline table (`0x100027400..0x10002742b`) in `__TEXT,__text`.
  Every AArch64 `bl` truncates the low 2 bits to `0x100027428` (`df313731`, `<unknown>`)
  and raises `SIGILL`.
- **Root cause**: `push_stub` in `src/asm.rs:296` emits Mach-O stubs directly into
  `__TEXT,__text,regular,pure_instructions` without `.p2align 2` (unlike lines 267/273).
  Lines 300 (COFF) and 304 (ELF) also omit `.p2align 2`.
- **Regression status**: **longstanding** since `fa55db79` (initial Mach-O support).
- **Note**: stock rustc/LLVM rejects unaligned inline `.byte 0x42` (`fixup not sufficiently aligned`).
