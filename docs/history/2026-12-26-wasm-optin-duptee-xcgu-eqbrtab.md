# Wasm32 Opt-In Transforms: `DUPTEE`, `XCGU_CAP_FLOOR`, `GOTCSE`, `EQBRTAB` (`2026-12-26`)

Follow-up to [`2026-12-26-wasm-waffle-httparse-xcgu.md`](2026-12-26-wasm-waffle-httparse-xcgu.md) (`66ebcf47`). All four transforms are **default-off opt-ins** (`AGENTS.md` Rule 2); `tests/wasm/smoke.sh` passes both default and with all three wasm knobs enabled (`peepdiff` 5 modules / 36 fns / 2,304 trials / `0` diffs), and `pliron-clif-opt/tests/eqbrtab.rs` passes `3/3`.

## 1. Summary Table (`wasm32-unknown-unknown`, warm V8 TurboFan ARM64 + `--perturb=4`)

| Knob | File | Target | Bytecode / Static Effect | Warm TurboFan ARM64 | `--perturb=4` vs LLVM (checksum OK) | Verdict |
|---|---|---|---|---|---|---|
| `PLIRON_WASM_DUPTEE=1` | `vendor/waffle/src/backend/mod.rs` | `ripgrep` | **`-4,263 B`** (`1,933,084 -> 1,928,821 B`); `PikeVM::search_imp`: `6,146 -> 6,058` lines (`local.get` `1,747 -> 1,660`, `set` `837 -> 749`, `tee` `260 -> 348`) | **Identical** (`6,316` insns, `sp_ld=1556`, `sp_st=689`, `mov=939`) | `1.235x -> 1.209x` (`vs_def=1.043x [0.843..1.056]`) | **Keep opt-in** (size-only; V8 already dedups `local.get X; local.get X`) |
| `PLIRON_XCGU_CAP_FLOOR=128` | `src/xcgu.rs` | `zstd` (`cgu=16`) | **`-981 B`** (`214,872 -> 213,891 B`); `fns` `353 -> 329`, `calls` `1,135 -> 1,105`; **0/3** `next_state`/`update_state` out-of-line | *(inlined)* | **`1.143x -> 1.129x`** (`vs_def=0.980x [0.830..1.188]`) | **Keep opt-in** pending native x86-64 exact counts + compile-time check |
| `PLIRON_XCGU_CAP_FLOOR=256` | `src/xcgu.rs` | `zstd` (`cgu=16`) | **`-1,467 B`** (`214,872 -> 213,405 B`); `fns` `353 -> 325`, `calls` `1,100`; **0/3** out-of-line | *(inlined)* | **`1.143x -> 1.103x`** (`vs_def=1.004x [0.877..1.017]`) | **Keep opt-in** pending native x86-64 exact counts + compile-time check |
| `PLIRON_WASM_GOTCSE=1` | `pliron-wasm/src/lib.rs` | `httparse` | `+83 B` (`36,729 -> 36,812 B`); `1051128` (`HEADER_VALUE_MAP`) **`3x -> 1x`** | **Identical** (`1,419` insns, `movz=107`, `movk=38`) | `1.353x -> 1.499x` (`vs_def=1.165x [0.730..1.311]`) | **Keep opt-in** (V8 already GVNs `i32.const 1051128`) |
| `PLIRON_EQBRTAB=1` | `pliron-clif-opt/src/eqtree.rs` | `httparse` | `+114 B` (`36,729 -> 36,843 B`); `br_table` **`0 -> 2`**, `eq` `53 -> 50`, `br_if` `104 -> 100` | `1,419` insns (`beq 90 -> 88`, `mov 92 -> 91`, `b 91 -> 92`) | `1.353x -> 1.666x` (`vs_def=1.231x [0.837..1.317]`) | **Keep opt-in** (native `MIN_CASES=6` untouched) |
| `GOTCSE=1 + EQBRTAB=1` | both | `httparse` | `+197 B` (`36,729 -> 36,926 B`); `br_table=2`, `1051128=1` | `1,419` insns (`beq=88`, `mov=91`, `b=92`) | `1.353x -> 1.398x` (`vs_def=1.046x [0.931..1.235]`) | **Keep opt-in** |

## 2. Notes & Rationale

- **`MIN_CASES = 6` history (`git log -S MIN_CASES pliron-clif-opt/src/eqtree.rs`):** introduced in `89ab1a86` (Nov 22, 2026) solely for native balanced search-tree vs linear-compare breakeven (`LEAF = 3`). `PLIRON_EQBRTAB=1` only activates on `target.cheap_br_table() && !target.opt_size`, requires `span < 16`, and never emits a search tree for `2..=5` cases.
- **Why `DUPTEE` / `GOTCSE` / `EQBRTAB` did not move ARM64:** warm V8 TurboFan already deduplicates adjacent `local.get X; local.get X`, GVNs identical `i32.const` link-time GOT addresses, and lowers tiny 2-3-case `br_table`s back to compare/branch sequences. Eliminating `PikeVM::search_imp`'s `mov 939 vs 408` gap requires reducing the actual `vfail-direct` carried block params upstream in `clif-opt` (not peepholing the emitted wasm edge transfer).
- **Native evaluation status for `PLIRON_XCGU_CAP_FLOOR`:** patched cleanly onto `big-vps` (`/root/pliron-httparse-x64`, `load 4.36`), then reverted cleanly because `cargo` was not on the non-interactive SSH path or under `/root/.cargo/bin` (not found in `PATH`). Native x86-64 exact callgrind counts + compile-time delta remain the sole gate before flipping `PLIRON_XCGU_CAP_FLOOR`.
