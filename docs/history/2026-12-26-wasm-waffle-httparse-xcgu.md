# Wasm32 Attribution: Waffle Edge Copies, `httparse` `br_table`/Consts, `zstd` `xcgu` Cap (`2026-12-26`)

Follow-up to [`2026-12-26-wasm-triplin-flip-and-turbofan.md`](2026-12-26-wasm-triplin-flip-and-turbofan.md) (`0462dc8e`). Investigation only — zero production code changes; no per-crate `codegen-units=1` override adopted.

## 1. Waffle Parallel-Copy Cycle Resolution (`vendor/waffle`)

- **Resolver check (`vendor/waffle/src/backend/mod.rs:467-521`, `WasmBlock::BlockParams`):**
  - Identity transfers (`fl[0] == tl[0]`) are already skipped (`mod.rs:502-504`).
  - Non-identity transfers push all `from` values onto the **wasm operand stack** and pop into `to` locals in reverse order (`mod.rs:512-520`). That uses **0 temp locals** and `N` gets + `N` sets even for arbitrary cycles — already minimal in wasm bytecode.
- **Exact `ripgrep::PikeVM::search_imp` transfer census (`wasm2wat`):**
  - Out of `168` consecutive `local.set` runs (`>=2`, max len `3`), `121` are simple multi-`set` transfers: **`cycles = 0`**, **`chains = 3`** (e.g. `['local.tee 71', 'local.get 70/77', 'local.get 76'] -> [67, 69, 76]`), **`trivial = 118`**, **`dup-src = 57` (`47%`)**.
  - The 4-cycle ARM64 `mov x16,x22; mov x22,x14; mov x14,x20; mov x20,x15; mov x15,x16; b` permutation observed in warm V8 TurboFan is **not** a naive waffle cycle resolver — it is V8 TurboFan's own phi-edge resolution (minimal `N+1` moves using `x16`) triggered by uncoalesced wasm locals (`77` locals vs LLVM's `32`).

## 2. `PikeVM::search_imp` `get->set` Pairs (`227` vs `6`) & `VINTER_BUDGET`

- **`VINTER_BUDGET` did NOT trip.** `PLIRON_WASM_COALSTATS` on `ripgrep` (`regex_automata.de54cd067132e390`):
  - `cgu.09`: `copies=4531`, `noninterf=77`, `merged=3949` (`87.2%`), `lost=11`, `packing=1427`, `other=3015`, `vmoved=2964`, **`vfail-direct=582`**, **`vfail-nocand=0`**, **`vfail-third=0`**.
  - `cgu.15`: `copies=2458`, `noninterf=49`, `merged=2028` (`82.5%`), `lost=3`, `packing=599`, `other=1786`, `vmoved=1323`, **`vfail-direct=428`**, **`vfail-nocand=2`**, **`vfail-third=0`**.
  - Every unmerged copy in `cgu.09` (`3949 + 582 = 4531`) is a **`vfail-direct` overlap** (e.g. sibling block params receiving the same value `local.get 53; local.get 53; local.set 9; local.set 60`, marked pairwise interfering by `localify.rs:869` / `VInter::pair`), **not** a `VINTER_BUDGET = 1 << 21` cutoff.
- **Classification of all `227` `get->set` pairs in `PikeVM::search_imp`:**
  - `before_set = 155`, `before_br = 30`, `before_brif = 22` (**`207/227` = `91.2%` are edge/block-param transfers**), `other = 20` (fallthrough transfers right before `loop`/`end`).
  - `locals written = 79` (`once = 40`), `read = 83` (`once = 22`), `total local.set = 837`.
- **Actionable lever (not yet implemented):** reducing `dup-src` sibling params in `clif-opt` (or emitting `local.get 53; local.tee 9; local.set 60` in `wpeep` to shave the repeated `local.get`), and investigating why `582` `vfail-direct` pairs stay uncoalesced in `cgu.09` vs LLVM's `6` `get->set` pairs (e.g. multi-block live ranges / redundant carried params on `PikeVM` joins).

## 3. `httparse` `br_table` (`0` vs `8`) & Duplicate `1051168` Consts

- **All 8 LLVM `br_table`s in `parse_headers_iter_uninit`:**
  - `4x` 4-entry `b - 10` (`\n`, `\r`, else).
  - `4x` 14-entry `b & 255` (`\0`, `\n`, `\r`, else).
- **`PLIRON_SWITCH_GCC=0` did NOT recover them** (`1,533` lines, `br_table=0`, `eq=57`, `br_if=104` vs default `eq=53`).
  - Root cause: `eqtree` requires `MIN_CASES = 6` (`pliron-clif-opt/src/eqtree.rs:36`), and `brchain` skips `cheap_br_table()` targets (`pipeline.rs:6379`). Neither `clif-opt` nor `pliron-wasm` folds 2-3-case `icmp eq` chains into wasm `br_table`s.
- **Duplicate `1051168` (`HEADER_VALUE_MAP`):**
  - Emitted `3x` at function entry (`lines 25, 27, 44`) into locals `12` (1 use, line `646`), `13` (1 use, line `1136`), and `18` (1 use, line `763`).
  - Root cause: `pliron-wasm`'s `sym_got` (`pliron-wasm/src/lib.rs:11815`) emits a fresh `O::GlobalGet` per `symbol_value`, `vendor/waffle/src/passes/` never CSEs `GlobalGet`, and `pliron-wasm-ld` replaces `GOT.mem` globals with `i32.const` only **after** `waffle` runs. (Note `tools/pliron-wasm-ld/src/addroff.rs` already has opt-in `PLIRON_WASM_ADDROFF=1`, kept off after a prior `chars_mixed` `+1.0%` regression.)

## 4. `zstd` Cross-CGU `next_state` / `update_state` Root Cause (`src/xcgu.rs`)

- **Not a `copyable()` or `linkage` rejection.** `PLIRON_STATS_XCGU=next_state` on `zstd` (`cgu=16`, default):
  - `FSETable::next_state`: **`copyable=true`, `size=7`** — evicted by **`["cap: 36 + 4 > 32"]`** in `cgu.02` and **`["cap: 73 + 4 > 69"]`** in `cgu.03` (`!tiny` because one of its 3 deps exceeded `tiny_max = 8`).
  - `HuffmanDecoder::next_state`: **`copyable=true`, `size=40`** — evicted by **`["cap: 106 + 1 > 102"]`** in `cgu.14` (already emitted with `linkage=Some(Local)` in `cgu.07` and `cgu.12`).
- **Root cause:** `src/xcgu.rs:1083` caps copies at **`cap = cgu.items().len()`** in arbitrary admission order (`src/xcgu.rs:1357`), which starves tiny hot helpers in small CGUs (`32..102` items under `cgu=16`).
- **Counterfactuals on `zstd` scalar (`cgu=16`, no `codegen-units=1` override; `--perturb=4`, noisy load, all checksums OK):**

| Variant | Size | Delta vs `def` | Median ms | Ratio vs LLVM `[min..max]` | `next_state` / `update_state` |
|---|---:|---:|---:|---|---|
| `llvm` | `190,118 B` | — | `118.6` | `1.000x` | inlined |
| `def` (`cap = ours.len()`) | `215,480 B` | — | `140.1` | `1.225x [1.117..1.399]` | **3 out-of-line** (`119`/`94`/`112` lines) |
| `PLIRON_XCGU_USEORDER=1` | `214,939 B` | `-541 B` | `130.7` | `1.154x [0.917..1.187]` | **3 out-of-line** |
| **`PLIRON_XCGU_CAP=100000`** | **`213,405 B`** | **`-2,075 B`** | **`127.9`** | `1.213x [0.878..1.338]` | **0 out-of-line (all 3 inlined)** |

- **Observation recorded (no per-crate `cgu=1` override adopted):** raising `xcgu`'s cap (or adding a size-floor / small-CGU floor to `cap = ours.len()` in `src/xcgu.rs:1083`, validated against compile-time and native x86-64 exact counts) addresses this generally across all crates rather than overriding `codegen-units`.
