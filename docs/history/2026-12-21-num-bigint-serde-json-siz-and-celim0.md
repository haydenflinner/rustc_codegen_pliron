# `num-bigint` & `serde-json` `SIZ` re-measurement at `dbf4b459` and `PLIRON_CELIM_PRE_BCHECK` (2026-12-21)

Build provenance:
- Baseline (`dbf4b459`, `target/release/librustc_codegen_pliron.dylib`): sha256 `b7f43165a59398d0f900a92176e863c19d22c07e3cb8dfbc4907264cbc414cdc` (`Dec 21 01:03:05 2026`, `46,254,944 B`).
- With default-off `PLIRON_CELIM_PRE_BCHECK` (`pipeline.rs:6334-6339`, `target/release/librustc_codegen_pliron.dylib`): sha256 `575d932a723a6688faa28f58b99ef1300daadd515b996f249f35bf1c1b57ccc2`.
- `compress_kernels` item dropped per coordinator confirmation (shorthand for `miniz-oxide` deflate work already covered by `PLIRON_JT_REUSE_PARAM` and `PLIRON_PUNROLL_MAX=2`).

## 1. Exact 14-crate `ctime-v3` re-measurement at `dbf4b459` (vs `6d8557cf`)

| Crate | LLVM B | `6d8557cf` B | `dbf4b459` B | vs LLVM | vs `6d8557cf` | ratio |
|---|---:|---:|---:|---:|---:|---:|
| `kernels` | 29,468 | 37,416 | 36,856 | `+7,388` | `-560` | `1.2507x` |
| `kernels-wasm` | 27,483 | 32,197 | 31,161 | `+3,678` | `-1,036` | `1.1338x` |
| `regex-syntax` | 218,052 | 263,664 | 262,768 | `+44,716` | `-896` | `1.2051x` |
| `regex-wasm` | 207,567 | 241,781 | 241,317 | `+33,750` | `-464` | `1.1626x` |
| `syn` | 1,013,504 | 759,388 | 759,276 | `-254,228` | `-112` | `0.7492x` |
| `aho-corasick` | 120,824 | 161,100 | 160,684 | `+39,860` | `-416` | `1.3299x` |
| `regex-automata` | 503,816 | 689,662 | 684,818 | `+181,002` | `-4,844` | `1.3593x` |
| `gimli` | 60,348 | 52,672 | 52,512 | `-7,836` | `-160` | `0.8702x` |
| `serde-derive` | 1,865,008 | 1,830,064 | 1,829,680 | `-35,328` | `-384` | `0.9811x` |
| `serde-json` | 60,048 | 88,588 | 87,344 | `+27,296` | **`-1,244`** | **`1.4546x`** (#1 worst) |
| `miniz-oxide` | 37,756 | 56,592 | 49,056 | `+11,300` | **`-7,536`** | **`1.2993x`** (was `1.4989x`) |
| `num-bigint` | 121,428 | 171,208 | 170,776 | `+49,348` | **`-432`** | **`1.4064x`** (#2 worst) |
| `unicode-norm` | 3,852 | 4,596 | 4,596 | `+744` | `+0` | `1.1931x` |
| `futures-util` | 3,692 | 4,596 | 4,596 | `+904` | `+0` | `1.2449x` |
| **Total / geomean** | **4,272,846** | **4,393,524** | **4,375,440** | **`+102,594`** | **`-18,084`** | **`1.1706x`** (`v1 1.083x`, `v2 1.112x`) |

- `miniz-oxide` fell `-7,536 B` (`-13.3%`, `1.4989x → 1.2993x`) from `JT_REUSE_PARAM` (`-5,376 B`) + `PUNROLL_MAX=2` (`-2,000 B`) + `MEMFAST_COMPACT` (`-112 B`).
- `serde-json` fell `-1,244 B` (`MEMFAST_COMPACT -620 B` + `PUNROLL_MAX=2 -624 B` exact).
- `num-bigint` fell `-432 B` (`MEMFAST_COMPACT -432 B` exact; `JT_REUSE_PARAM` and `PUNROLL_MAX=2` were `+0 B`).
- Note: single-run `rustc` invocation of `serde-json` produced `87,320 B` vs `87,344 B` inside `ctime-dbf4b459.json`.

## 2. Clean `__text` symbol decomposition (`num-bigint` & `serde-json`)

- **`num-bigint`**: `170,776 B` vs LLVM `121,428 B` (`+49,348 B`, `1.4064x`).
  - Shared `158` syms: `144,148` vs `105,988 B` (**`+38,160 B`, `77.3%` of gap**).
  - `only_pliron`: `46` syms `26,628 B`; `only_llvm`: `36` syms `14,124 B`.
  - Largest shared bloaters: `BigInt::bitxor_assign` (`3,052 vs 820`, `3.72x`), `BigUint::modinv` (`4,880 vs 2,692`, `1.81x`), `BigInt::bitor_assign` (`3,344 vs 1,216`, `2.75x`), `BigUint::pow<u32>` / `pow<usize>` (`2,832 vs 724/732`, `3.9x`), `BigDigits::normalize` (`3,936 vs 1,860`, `2.12x`), `BigInt::set_bit` (`2,320 vs 332`, `6.99x`), `to_radix_le` (`5,840 vs 4,152`, `1.41x`), `BigInt::bitand_assign` (`2,240 vs 844`, `2.65x`), `BigInt::inc` (`1,664 vs 392`) / `dec` (`1,512 vs 248`), `BigInt::from_be_bytes` (`2,272 vs 956`).
- **`serde-json`**: `87,320 B` vs LLVM `60,048 B` (`+27,272 B`, `1.4542x`).
  - Shared `177` syms: `63,800` vs `47,328 B` (**`+16,472 B`, `60.4%` of gap**).
  - `only_pliron`: `44` syms `23,520 B`; `only_llvm`: `42` syms `10,924 B`.
  - Largest shared bloaters: `serde_json::error::make_error` (`3,824 vs 2,296`, `1.67x`), `StrRead::position` (`1,504 vs 16`, `94x` — inlined `position_of_index`), `parse_unicode_escape` (`2,896 vs 1,468`, `1.97x`), `Value::serialize` x2 (`3,904 vs 1,912`, `2.04x`), `deserialize_any` (`3,600 vs 2,400`, `1.50x`), `Number::serialize` x2 (`3,648 vs 1,464`, `2.49x`), `SliceRead::parse_str` (`1,424 vs 716`), `StrRead::parse_str` (`1,264 vs 564`), `SliceRead::parse_str_raw` (`1,264 vs 564`), `Value::Debug::fmt` (`1,072 vs 432`), `SliceRead::ignore_str` (`1,152 vs 580`).

## 3. Kill-switch attribution at `dbf4b459`

| Knob | `num-bigint` (`170,776 B`) | `serde-json` (`87,320 B`) | Top mechanisms |
|---|---:|---:|---|
| `PLIRON_TAILDUP=0` | **`-6,008`** (`99` grew, `14` shrank) | **`-3,964`** (`90` grew, `8` shrank) | Broadly spread: `BigDigits::normalize -336`, `mul_assign -256`, `deserialize_any -320`, `parse_unicode_escape -288` |
| `PLIRON_INLINE=0` | **`-5,584`** | `-184` | Moves large bodies back to calls (`modinv -3,360`, `pow -2,144/-2,288`, `set_bit -2,160`, `inc -1,600`, `dec -1,464`, `make_error -3,664`, `Number::ser -3,520`) |
| `PLIRON_INLINE_GROWTH=320` | `+5,604` | `-3,088` | Confirms growth-cap paradox on `num-bigint` (`normalize +928`, `bitand_assign +768`) |
| `PLIRON_MEMFAST=0` | **`-5,308`** | **`-10,656`** | Non-`SMALLFN` (`sf0 - mf0`): **`num-bigint -3,748 B`** (`to_radix_le -560`, `pow -384 x2`, `mul -336`), **`serde-json -4,724 B`** (`btree::node -624/-400`, `parse_str -272/-208`) |
| `PLIRON_MEMFAST_SMALLFN=0` | `-1,560` | `-5,932` | Non-loop `small_copy_or_call` (`OUTLINE=1`: `-1,404` / `-6,740`, rejected for hot runtime cost) |
| `PLIRON_PUNROLL=0` | **`-4,588`** (`23` grew, `2` shrank) | **`-1,232`** (`3` grew, `0` shrank) | Survives `MAX=2`: `u32 - BigUint -672`, `modinv -352`, `to_str_radix_reversed -352`, `StrRead::position -480`, `position_of_index -480` |
| `PLIRON_JUMPTHREAD=0` | **`-4,544`** | `+516` | `BigDigits::normalize -752`, `u32 - BigUint -704` |
| `PLIRON_BCHECK=0` | **`-4,032`** (`16` grew, `0` shrank) | **`-1,648`** (`3` grew, `1` shrank) | `num-bigint`: 10/17 versionings are `fmt::*` (`+208..+416 B` each); `serde-json`: `make_error -1,056`, `str::replace -576` |
| `PLIRON_ALIGN=0` | `-2,800` | `-976` | Loop alignment padding |
| `PLIRON_SLP=0` | `-2,016` | `-476` | SLP vectorization |
| `PLIRON_SROA=0` | `+4,600` | `+2,196` | Net size win from SROA |

Across all native `ctime-v3` crates, `PLIRON_BCHECK=0` saves `-13,608 B` (`num-bigint -4,032`, `regex-automata -3,760`, `regex-syntax -1,712`, `serde-json -1,672`, `kernels -1,568`, `aho-corasick -536`, `syn -320`). `BCHECK_UBOUND=0` and `BCHECK_DIAMOND=0` were `+0 B`; `BCHECK_MAX_BODY=16` captured `-3,152 B` (84%) of `regex-automata`'s `bcheck` cost while leaving `num-bigint` and `serde-json` at `+0 B`.

## 4. Phase-ordering root cause: `bcheck` runs before `celim` (`PLIRON_CELIM_PRE_BCHECK`, **kept default-off**)

In `num-bigint::BigInt::Display::fmt` (and all 10 `BigInt`/`BigUint` `fmt::{Display, Binary, Octal, LowerHex, UpperHex}::fmt` impls), `slice::reverse` produces:
```
v113 = ushr len, 1
v85  = isub v113, 1
block17(i): brif (icmp ugt v113, i), block19, block18
block19:    v87 = isub v85, i
            v88 = icmp ult v87, v113   // always true!
```
Because `bcheck` (`pipeline.rs:6339`) runs 180 lines **before** `vrp`/`celim` (`pipeline.rs:6515`), `bcheck` does not see that `celim` folds `v88` to `iconst.i8 1`. It emits a 26-instruction `i128` multiply-by-`-1` preheader guard and clones the loop, turning a `240 B` `Display::fmt` into `448 B` (`212` vs `126` CLIF lines, `iconcat=3` vs `0`).

Added default-off `celim0` (`Gate::OptIn("PLIRON_CELIM_PRE_BCHECK")`) immediately before `bcheck` in `pliron-clif-opt/src/pipeline.rs:6334-6339`.

### Measured `PLIRON_CELIM_PRE_BCHECK=1` vs unmodified `dbf4b459`

- **`ctime-v3` 14-crate exact text bytes (`--runs 1`):** **`-10,097 B`** (`4,375,440 → 4,365,343 B`), **`SIZ 1.1706x → 1.1648x`** (`v1 1.083 → 1.075x`, `v2 1.112 → 1.106x`), `MEM 1.135 → 1.129x`, `CMP 1.193 → 1.127x`:
  - `num-bigint`: `170,776 → 166,760 B` (**`-4,016 B`**, `1.4064 → 1.3733x`, **99.6%** of `BCHECK=0`!)
  - `regex-automata`: `684,818 → 682,674 B` (`-2,144 B`)
  - `regex-syntax`: `262,768 → 260,960 B` (`-1,808 B`, 106% of `BCHECK=0`)
  - `aho-corasick`: `160,684 → 159,692 B` (`-992 B`, 185% of `BCHECK=0`)
  - `kernels`: `36,856 → 36,328 B` (`-528 B`)
  - `kernels-wasm`: `31,161 → 30,657 B` (`-504 B`, `1.1338 → 1.1155x`)
  - `syn`: `759,276 → 759,020 B` (`-256 B`)
  - `serde-derive +64`, `serde-json +16`, `miniz-oxide +80`, `gimli/unicode-norm/futures-util +0`.
- **Why kept default-off (`appbench-ext` 5/5 & `heldout` 7/7):**
  - `lz4_roundtrip`, `fft_f64`, `bigint_modpow`, `chacha_arx`: all flat (`1.000x`–`1.001x` ins).
  - **`petgraph_alloc` (10 rounds): regressed `85.4M → 87.3M` insns (`1.138 → 1.159x`, `+2.2%`), `1.075 → 1.219x` wall, `1.064 → 1.182x` cyc.** Full normalized asm diff + `bcheck` trace confirmed `bcheck` does **not** version `petgraph::algo::dijkstra::with_dynamic_goal`; running full `celim0` ahead of `bcheck`/`licm2` perturbed `BinaryHeap::sift_down` branch polarity and register spilling (`ldp`/`stur` inside the loop).
  - `heldout` 7/7 (`pulldown-cmark`, `regex`, `rust-compression`, `rust-json`, `rust-protobuf`, `rust-html-rewriter`, `blind-sig`): mixed/flat (`rust-html-rewriter +1.1%` ins / `-4.3%` wall, `rust-compression 1.000x` ins / `-7.1%` cyc, `regex 1.000x` ins / `+3.0%` cyc).

## 5. Ranked remaining `SIZ` levers for `num-bigint` and `serde-json`

1. **Targeted `slice::reverse` proof inside `bcheck.rs` (skip `(n - 1) - i < n` under `i < n`)** — captures `num-bigint`'s `-4,016 B` (and `BluesteinsAlgorithm::new -624 B`, `drift::sort -76 B`, `regex-syntax`, `kernels`) with **zero** perturbation to `dijkstra::with_dynamic_goal`.
2. **`TAILDUP` size cost** (`num-bigint -6,008 B` across `99` syms, `serde-json -3,964 B` across `90` syms) — biggest remaining CLIF-pass size lever on `num-bigint`.
3. **Non-`SMALLFN` `MEMFAST` loop expansions** (`serde-json -4,724 B`, `num-bigint -3,748 B`).
4. **`PUNROLL` surviving `PUNROLL_MAX=2`** (`num-bigint -4,588 B`, `serde-json -1,232 B` across just `3` symbols: `StrRead::position`, `position_of_index`, `SpecFromIterNested::from_iter`).
5. **Inliner boundary / `BCHECK_MAX_BODY=16` (`regex-automata -3,152 B`) / `serde_json::error::make_error` (`bcheck -1,056 B`)** — cold error-path check versioning in `make_error` and inline cost-model reform (`2026-12-21-inline-cost-model-design.md`).
