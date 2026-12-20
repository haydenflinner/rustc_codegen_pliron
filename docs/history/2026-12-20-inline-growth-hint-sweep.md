# 2026-12-20: `PLIRON_INLINE_GROWTH` / `PLIRON_INLINE_HINT` Full Sweep (`33047b53`)

Follow-up to `docs/history/2026-12-20-bigint-selectors-siz.md`, evaluating `GROWTH=640`, `GROWTH=320`, `HINT=2`, and combinations across all 14 `ctime-v3` sizes (incl. wasm), `appbench-ext` (5 workloads), and `heldout` (8 apps, non-PGO) on macOS `aarch64` (`fast` dylib).

**Verdict: NO default flip landed.** Each global budget change has a real speed or size regression; the two targeted structural fixes (`combinator_shape_parts` inside loops and `call_once::vtable` shims) are the cleaner next step.

## 1. `ctime-v3` Machine-Code Size (14/14 inputs, ratio vs default `GROWTH=1280, HINT=4`)

| Input | LLVM (B) | `def` (B) | `def/L` | `G640` | `G320` | `H2` | `G640+H2` | `G320+H2` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `kernels` | `34,833` | `53,309` | `1.530×` | **`0.969×`** | `1.024×` | `1.000×` | `0.969×` | `1.024×` |
| `kernels-wasm` | `27,483` | `32,457` | `1.181×` | `1.000×` | `1.000×` | `0.987×` | `0.987×` | `0.987×` |
| `regex-syntax` | `272,668` | `352,509` | `1.293×` | **`0.985×`** | `0.997×` | `0.999×` | `0.988×` | `0.997×` |
| `regex-wasm` | `207,567` | `244,647` | `1.179×` | `1.000×` | `1.000×` | **`1.069×`** | **`1.069×`** | **`1.069×`** |
| `syn` | `1,310,528` | `999,610` | `0.763×` | `0.987×` | **`0.969×`** | `0.999×` | `0.987×` | `0.969×` |
| `aho-corasick` | `150,416` | `214,891` | `1.429×` | `0.995×` | `0.995×` | `0.991×` | `0.995×` | `0.995×` |
| `regex-automata` | `631,908` | `905,347` | `1.433×` | `0.990×` | **`0.971×`** | `0.998×` | `0.985×` | `0.971×` |
| `gimli` | `102,457` | `108,675` | `1.061×` | `1.000×` | `0.990×` | `1.000×` | `1.000×` | `0.990×` |
| `serde-derive` | `2,441,216` | `2,555,904` | `1.047×` | `0.994×` | `1.000×` | `0.994×` | — | — |
| `serde-json` | `81,051` | `123,120` | `1.519×` | **`1.060×`** | `1.022×` | `1.004×` | — | — |
| `miniz-oxide` | `43,360` | `68,147` | `1.572×` | **`0.906×`** | `0.960×` | `0.938×` | `0.906×` | `0.960×` |
| `num-bigint` | `152,087` | `235,209` | `1.547×` | **`0.970×`** | `0.984×` | `0.968×` | `0.972×` | `0.984×` |
| `unicode-norm` | `157,104` | `158,524` | `1.009×` | `1.000×` | `1.000×` | `1.000×` | `1.000×` | `1.000×` |
| `futures-util` | `5,996` | `8,108` | `1.352×` | `1.000×` | `1.000×` | `1.000×` | `1.000×` | `1.000×` |
| **Geomean (12ex-serde)** | — | — | `1.2540×` | **`0.9832×`** | `0.9907×` | `0.9954×` | `0.9875×` | `0.9951×` |

- **Wasm note:** `G640` and `G320` are **`1.000×`** on both `kernels-wasm` and `regex-wasm` (wasm uses `wasm_growth`, not native `GROWTH`). `H2` jumped `regex-wasm` **`+6.9%`** (`+16,802 B`) because wasm defaults `PLIRON_INLINE_HINT=0`, so setting the env var *enabled* hints on wasm.
- **`serde-json` `+6.0%` (`+7,348 B`) under `G640`:** `82%` (`+6,032 B`, `848 → 6,880 B`) comes from a single `Map<String, Value>::deserialize::visit_map` symbol.

## 2. Runtime Speed (`appbench-ext` 5-app & `heldout` 8-app non-PGO)

### `appbench-ext` (5 rounds, vs LLVM)

| Config | `wall` | `ins` | `cyc` | Key deltas |
|---|---:|---:|---:|---|
| `def` | `1.066×` | `1.111×` | `1.059×` | `lz4 1.250×`, `fft 1.071×`, `petgraph 1.174×`, `bigint 1.065×`, `chacha 1.012×` |
| `G640` | `1.072×` | `1.112×` | `1.059×` | flat (`lz4 1.253×`, `petgraph 1.181×`, `bigint 1.063×`) |
| `G320` | `1.068×` | **`1.135×`** | `1.065×` | **rejected:** `bigint +6.9%` ins (`1.138×`), `petgraph +4.0%` ins (`1.221×`) |
| `H2` | `1.073×` | `1.111×` | `1.062×` | `bigint +2.3%` cyc |

### `heldout` (8 apps, non-PGO, 5 rounds, ratio vs `def`; retired insns are the firm metric)

| Config | `ins` | `cyc` | `wall` | Notable ins regressions |
|---|---:|---:|---:|---|
| `G640` | **`1.0061×`** | `1.0056×` | `0.9774×`* | `rust-html-rewriter +2.4%`, `regex +1.2%`, `pulldown-cmark +0.5%` |
| `H2` | **`1.0036×`** | `1.0069×` | `0.9600×`* | `rust-protobuf +2.3%`, `rust-html-rewriter +0.8%` (other 6 apps `0.999–1.001×`) |
| `G640+H2` | `1.0056×` | `1.0101×` | `0.9405×`* | `rust-protobuf +1.9%`, `regex +1.4%`, `pulldown-cmark +0.6%` |

\*Wall ratios dropped monotonically with side order (`blake3 3.536 → 3.066 ms`) due to thermal/frequency shift during the sweep; rely on retired instructions and cycles.

## 3. Structural Next Steps (Instead of Global Budget Tweaks)

1. **In-loop dense-call `#[inline]` shaping (`inline.rs:261–263`):** `combinator_shape_parts` skips dense-call dispatchers (`nwarm_ops < nwarm * 160`) when `in_loop` is true, allowing `BigUint::pow` to inline `Mul::mul` (`n=995`, `27` calls, `warm=21/965`, `t=1700`) and `MulAssign` (`n=603`, `18` calls, `warm=14/582`, `t=1740`).
2. **Cold / address-taken `FnOnce::call_once::vtable` shims (`selectors_vm`):** because vtable slots are address-taken, these shims survive `inline-always` (`cgupool.rs:1858`) and then absorb up to `growth=1280` ops in the general pass (`OnTagNameExpr::compile_expr` + two `call_once::vtable` shims: `24 + 72 + 76 = 172 B` in LLVM vs `2,336 + 2,368 + 2,352 = 7,056 B` in pliron).
