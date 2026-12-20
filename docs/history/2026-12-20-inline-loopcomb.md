# 2026-12-20: `PLIRON_INLINE_LOOPCOMB` Win and `VTABLE_SHIM` False Lead (`36abbcaa`)

Follow-up to `docs/history/2026-12-20-inline-growth-hint-sweep.md`, testing the two targeted structural fixes instead of global `GROWTH`/`HINT` changes.

## 1. `PLIRON_INLINE_LOOPCOMB` (landed default-on)

`combinator_shape_parts` (`pliron-ir-opt/src/inline.rs:261–263`, from `f7c4ce3d`) exempted all `in_loop` callsites so sparse-call hot loop helpers (`hash_one`, `rehash_in_place`, `transfer`) keep the full `#[inline]` multiplier. However, dense warm-call dispatchers with high fan-out (`num-bigint` `Mul::mul`: `nwarm=21, nwarm_ops=965`, `MulAssign`: `nwarm=14, nwarm_ops=582`) also bypassed the combinator hint band inside `BigUint::pow`'s loop.

`PLIRON_INLINE_LOOPCOMB` tightens (rather than inverts) the predicate: `in_loop && nwarm >= 12 && nwarm_ops < nwarm * 160` drops the hint multiplier to `hint.min(2)` and caps `FOLD_USE`/`MEM_USE` credits, leaving smaller loop helpers (`nwarm < 12`) and sparse compute loops (`>= 160 ops/call`) untouched.

### Measurements (macOS `aarch64`, `fast` dylib)

- **`ctime-v3` (14/14 inputs):** geomean **`0.99726×` (`−24,044 B` total)**
  - `num-bigint`: `235,209 → 228,093 B` (**`−7,116 B`, `0.9697×`**, beating `G640`'s `−6,980 B`)
  - `serde-derive`: `2,555,904 → 2,539,520 B` (**`−16,384 B`, `0.9936×`**)
  - `regex-syntax`: `352,509 → 351,597 B` (`−912 B`, `0.9974×`)
  - `serde-json`, `kernels`, `kernels-wasm`, `regex-wasm`, `syn`, `gimli`, `miniz-oxide`, `unicode-norm`, `futures-util`: **`+0 B` (`1.0000×`)**
  - `aho-corasick`: `+272 B` (`1.0013×`); `regex-automata`: `+96 B` (`1.0001×`)
- **`appbench-ext` (5/5 OK, 5 rounds vs LLVM):**
  - `def`: `wall 1.060×`, `ins 1.111×`, `cyc 1.052×` (`bigint_modpow 1.062×` ins / `1.010×` cyc)
  - `LOOPCOMB=1`: `wall 1.063×`, **`ins 1.111×`**, `cyc 1.057×` (**`bigint_modpow 1.065×` ins / `1.009×` cyc** — avoids `G320`'s `+6.9%` ins regression completely)
- **`heldout` (8/8 non-PGO, 5 rounds vs `def`):**
  - geomean: **`ins 1.0002×`** (`0.998×–1.004×` on all 8 apps), `wall 0.9700×`, `cyc 1.0044×`
- **`rust-html-rewriter` `.text`:** `total +64 B`, `selectors_vm +32 B`.

## 2. `PLIRON_INLINE_VTABLE_SHIM` (rejected & reverted)

Skipping general inlining into tiny (`size <= 64`) `Fn*::call*::vtable` shims **grew** code size:
- `ctime-v3` (14/14): geomean `1.00065×` (`+1,524 B`: `kernels +420 B`, `regex-automata +1,104 B`, all others `+0 B`).
- `rust-html-rewriter`: `selectors_vm +2,000 B` (`166,080 → 168,080 B`), `total +3,328 B`.
- **Why:** `nm` diff showed the shim shrank (`call_once6vtable 2,368 → 48 B`) only by reviving the separate `call_once` function (`0 → 2,368 B`, net **`+48 B` per shim**). The real bloat in `OnTagNameExpr::compile_expr` is the callee body *inside* `call_once`, not the vtable thunk itself.

## 3. Wasm Knob Note (for `mem-siz` queue)

Wasm uses `wasm_growth` (not native `PLIRON_INLINE_GROWTH`) and defaults `PLIRON_INLINE_HINT=0`. Native `G640`/`G320` are `1.000×` on both `kernels-wasm` and `regex-wasm`, while passing `PLIRON_INLINE_HINT=2` *enabled* hints on wasm and regressed `regex-wasm` `+6.9%` (`+16,802 B`).
