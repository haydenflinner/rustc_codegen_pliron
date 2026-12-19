# 2026-12-19 (Round 9) — `PLIRON_FNPOOL_CAP=6`, `PLIRON_CONSTLOAD_UNIFORM`, std path remap, and full-board parity card

## Summary

Full-board `harness/parity.py` on `ea8282cd` (macOS `aarch64-apple-darwin`,
release dylib, `COR 100` carried from 2026-12-08 20/20 `crates.py`):

- **Overall `101`** (up from `100` on `93db402c`, `98` on 2026-12-08):
  - **`SPD 107`** (`0.911`: native `0.898`, wasm `0.925`)
  - **`CMP 103`** (`0.963`, 5 inputs)
  - **`MEM 89`** (`1.169`, peak RSS, 5 inputs — **+13 pts from Round 1's `76`**)
  - **`SIZ 91`** (`1.130`, 5 inputs + wasmbench **`1.136`**, `110,686` vs `97,403 B` — **+12 pts from Round 1's `79`**)
  - **`STK 102`** (`0.976`, 339 shared fns, `48,112` vs `49,312 B`)
  - **`COR 100`** (`1.000`, carried from 2026-12-08)

## Landed Changes

- **`80351cff`** — `pliron: add PLIRON_FNPOOL_CAP, PLIRON_CONSTLOAD_UNIFORM (off), and wasm std path remap`
  - `pliron-clif-lower/src/lower.rs`: `default_par()` caps `available_parallelism()` by `PLIRON_FNPOOL_CAP` when `PLIRON_PAR` is unset (`=0` disables).
  - `pliron-ir-opt/src/constload.rs`: `PLIRON_CONSTLOAD_UNIFORM` folds non-volatile `i8` loads from `inbounds` (possibly dynamic) GEPs into immutable globals with no relocations whose bytes are all identical (`uniform_byte`).
  - `pliron-ir-opt/tests/constload_uniform.rs`: unit test verifying positive fold and negative skips (non-`inbounds`, volatile, mixed-byte, mutable); confirmed fails with `PLIRON_CONSTLOAD_UNIFORM=0`.
  - `bench/wasm/run.sh`: added `--remap-path-prefix=$SYSROOT/lib/rustlib/src/rust=/rustc/$RUSTC_HASH` to match rustup prebuilt std's bootstrap remap (same rationale as the existing `codegen-units-std = 1`).
- **`ea8282cd`** — `pliron: enable PLIRON_CONSTLOAD_UNIFORM and PLIRON_FNPOOL_CAP=6 by default`
  - `DEFAULT_ON`: `"PLIRON_CONSTLOAD_UNIFORM"` (`=0` off).
  - `DEFAULT_VALUES`: `("PLIRON_FNPOOL_CAP", "6")` (`=0` disables; `PLIRON_PAR=N` overrides).
- **`harness/parity.py`**: fixed pre-existing `NameError: rows` typo on line 260 (`crows`).

## 1. `PLIRON_CGU_INFLIGHT` Tradeoff Curve (`ctime.py --runs 3`)

Lowering `INFLIGHT`/`ACAP` below `8` **strictly loses** on the weighted card (`15*CMP + 10*MEM`):

| `INFLIGHT`=`ACAP` | raw `CMP` | raw `MEM` | pooled `CMP` (rt) | pooled `MEM` (rt) | norm `15C+10M` (Δ vs `8`) | `regex-syntax` RSS | `syn` RSS |
|---:|---:|---:|---:|---:|---:|---:|---:|
| **`8` (default)** | `0.959` | `1.205` | `0.954` (`103.4`) | `1.218` (`85.8`) | **`2408.2` (`+0.0`)** | `386.4M` | `628.3M` |
| `6` | `0.991` | `1.207` | `0.987` (`100.9`) | `1.200` (`86.8`) | `2384.5` (`-23.7`) | `367.2M` | `595.0M` |
| `4` | `1.058` | `1.160` | `1.060` (`95.8`) | `1.162` (`89.2`) | `2355.2` (`-53.0`) | `349.4M` | `540.0M` |
| `2` | `1.203` | `1.164` | `1.220` (`85.6`) | `1.160` (`89.3`) | `2224.1` (`-184.1`) | `322.3M` | `509.4M` |

`INFLIGHT=8` stays default. Single-CGU crates (`kernels`, `kernels-wasm`, `regex-wasm`) do not move under `INFLIGHT`.

## 2. Native Phase-(B) Queue & `PLIRON_FASTCC` & Cranelift/regalloc2 Working Set

- Native `lower_clif` (`start_jobs` in `pliron-clif-lower/src/lower.rs:1933`) has **no** `PLIRON_WASM_LOWCAP`-style queue depth bound, and `PLIRON_FASTCC` (default-on on aarch64) parks optimized CLIF `ir::Function`s until `fastcc_compile` runs callee-first.
- `PLIRON_FASTCC=0` is **not** a memory win: `regex-syntax` 16-CGU `fp 274.4 -> 284.0M`, `syn` 16-CGU `fp 557.3 -> 566.8M`, `regex-syntax -Ccodegen-units=1 fp 279.6 -> 291.0M`.
- **`PLIRON_MEM_MARK=1` during emit** isolated the real emit-phase term: `fn_pool()` (`pliron-clif-lower/src/lower.rs:1011`) spawns `available_parallelism()` (`14` on this Mac) dedicated workers on top of the 8 CGU threads, each holding a persistent `cranelift_codegen::Context` + regalloc2 scratch buffer (`~1.3–3.3 MiB/worker`) for the whole compile:
  - `regex-syntax -Ccodegen-units=1`: `PAR=14` `fp=318.3M` (`wall=1.98s`), `PAR=6` `fp=268.6M` (`-49.7M`, `2.11s`), `PAR=4` `fp=263.3M` (`-55.0M`, `2.25s`), `PAR=1` `fp=253.9M` (`0 MiB` above IR-opt peak `253M`!).
  - `syn -Ccodegen-units=1`: `PAR=14` `fp=504.9M` (`4.67s`), `PAR=6` `fp=497.6M` (`5.07s`), `PAR=4` `fp=489.7M` (`5.32s`), `PAR=1` `fp=472.2M` (`-43.4M` vs earlier `515.6M` run).
- Unlike `INFLIGHT`, capping `fn_pool` (`PLIRON_PAR=8/6/4/2`) lowers peak RSS on **all five** inputs — including single-CGU crates:

| `PLIRON_PAR` | `kernels` | `k-wasm` | `regex-syntax` | `r-wasm` | `syn` | `MEM` geomean | `CMP` geomean (`r3`) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| `14` (old default) | `185.7M` | `162.5M` | `386.4M` | `309.4M` | `628.3M` | `1.205` (`86.6`) | `0.959` (`103.0`) |
| `8` | `181.2M` | `151.6M` | `380.4M` | `304.2M` | `619.6M` | `1.175` (`88.4`) | `0.966` (`102.5`) |
| **`6` (`FNPOOL_CAP=6`)** | `177.6M` | `151.3M` | `377.0M` | `299.0M` | `617.3M` | **`1.164` (`89.1`)** | **`0.971` (`102.1`)** |
| `4` | `178.7M` | `147.8M` | `371.0M` | `295.5M` | `608.7M` | `1.153` (`89.7`) | `0.983` (`101.2`) |
| `2` (`r5`) | `178.8M` | `144.1M` | `365.4M` | `294.2M` | `603.7M` | `1.142` (`90.4`) | `r-wasm` `+11..17%` |

(`r5` `PLIRON_PAR=6` suffered an external CPU spike, but its raw ratio stayed `0.969` and RSS stayed `1.161–1.176`.) `PLIRON_FNPOOL_CAP=6` wins both raw (`+11.3`) and pooled (`+1.5`) weighted score on `r3`, and should help even more on higher-core Linux hosts (`big-vps`).

## 3. Wasm `wasmbench.wasm` Cold Panic Paths & `--remap-path-prefix`

- Caller inspection via `wasm-objdump -d` traced the entire extra panic cluster in `wasmbench.wasm` to **one** site in `core::fmt::Formatter::write_formatted_parts` (`library/core/src/fmt/mod.rs:2053`): `&ZEROES[..nzeroes]` loads a byte from the 64-byte all-`'0'` (`0x30`) constant global `ZEROES` and checks `(byte as i8) >= -64` (`is_char_boundary`), keeping `slice_error_fail` -> `slice_error_fail_rt` -> `Range<u32>::Debug::fmt`, `char::escape_debug_ext`, `Range<u32>::index`, and `~3.5 KB` of panic strings live.
- Results on `wasmbench.wasm` (`LLVM = 97,403 B`, `Code 76,529`, `Data 8,871`, `Func 159`, `slice_err=0`):
  - baseline: `121,421 B` (`1.247x`, `Code 93,047`, `Data 13,598`, `Func 182`, `slice_err=1`)
  - `--remap-path-prefix` alone: `120,677 B` (`1.239x`, `-744 B`, `Data 12,854`)
  - `PLIRON_CONSTLOAD_UNIFORM=1` alone: **`111,342 B` (`-10,079 B`, `-8.3%`)**
  - combined (`ea8282cd`): **`110,686 B` (`1.136x`, `-10,735 B` / `-8.8%`!)** (`Code 87,250 [-5,797 B]`, `Data 9,542 [-4,056 B]`, `Func 171 [-11 fns]`, **`slice_err=0`**).
- Wasm runtime (`node bench/wasm/run.mjs --perturb=8 --best`): geomean **`0.944 -> 0.942`** across all 16 kernels (no regressions).

## Final Full-Board `harness/parity.py` (`ea8282cd`, release)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.348 / 149.8 / 29,260 | 0.341 / 177.3 / 37,884 | 0.979 / 1.184 / 1.295 |
| `kernels-wasm` | 0.378 / 129.2 / 26,827 | 0.323 / 152.8 / 32,198 | 0.855 / 1.182 / 1.200 |
| `regex-syntax` | 1.025 / 284.2 / 224,792 | 1.072 / 372.5 / 278,528 | 1.046 / 1.310 / 1.239 |
| `regex-wasm` | 1.850 / 253.5 / 207,914 | 1.514 / 300.6 / 241,663 | 0.818 / 1.186 / 1.162 |
| `syn` | 2.360 / 608.4 / 1,005,456 | 2.723 / 609.7 / 820,984 | 1.153 / 1.002 / 0.817 |
| **geomean** | | | **CMP 0.963 (103) / MEM 1.169 (89) / SIZ 1.130 (91)** |

## Verification

- `cargo test -p pliron-ir-opt --tests`: passed (including `constload_uniform`; confirmed fails with `PLIRON_CONSTLOAD_UNIFORM=0`).
- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm`: passed (`29.7s`, `ea8282cd`).
- `PLIRON_PROFILE=release python3 harness/gate.py`: passed **159/159 jobs in 763.3s (`ea8282cd`)**.
- `python3 harness/parity.py`: full 4-leg sweep completed (fixed `rows` -> `crows` typo in `harness/parity.py:260` to write `summary.md`/`summary.json`).

## Remaining Floor Verdict

With `syn` at **`1.002x`**, `kernels`/`kernels-wasm`/`regex-wasm` at **`1.182–1.186x`**, and `MEM 89` (`+13 pts` today), the macOS `MEM` axis is at the practical architectural floor (`regex-syntax 1.310x` is dominated by 8 parallel CGU `Context`s + baseline rustc front-end `114M` + 6 shared Cranelift/regalloc2 workers). Next highest-value focus: **x86-64 verification on `big-vps`** (especially confirming `PLIRON_FNPOOL_CAP=6`, `OpSpan`, boxed `BasicBlock::attributes`, and `CONSTLOAD_UNIFORM` move x64 `MEM 63 -> ~85+` and `SIZ 86 -> ~90+`), and remaining native `SIZ` (`kernels 1.295x`, `regex-syntax 1.239x`).
