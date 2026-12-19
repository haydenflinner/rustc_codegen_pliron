# 2026-12-19 (Round 6) — `concrete_op` removal, `PLIRON_LTO_STREAM`, `PLIRON_PUNROLL_KEXIT_WASM=2`

## Summary

- **Lever 1 (wasm module size `1.271x`)**: attributed `wasmbench.wasm`
  (`123,842 B` vs `97,403 B` LLVM = `+26,439 B`), confirmed `Code`
  (`+18,803 B`) and `Data` (`+4,863 B`, incl. `+774 B` `-Zbuild-std` path
  prefix length) dominate, and landed **`PLIRON_PUNROLL_KEXIT_WASM=2`**
  (`bf9e5162` default-off, `745ba6f6` default-on; wasm-only because native
  `sortw` regressed `+18.6%` insns under `placement.py`):
  `wasmbench.wasm` **`123,842 -> 121,421 B` (`-2,421 B`, `1.271x -> 1.247x`)**,
  `kernels-wasm` **`-927 B` (`-2.80%`)**, `regex-wasm` **`-1,398 B` (`-0.58%`)**,
  `--perturb=8 --best` geomean **`1.001`** (all 16 wasm kernels flat,
  `hmget -0.8%`).
- **Lever 2 (`vendor/pliron` `Operation` layout)**:
  - **Landed `6b59472b`**: removed duplicate `concrete_op` (`24 B`/slot) from
    `Operation`; `ctx.op_kind` already holds it (only 3 callers in the repo:
    `cloning.rs`, `equivalence.rs`, `xclone.rs`). `syn` `ops` **`199 -> 165 MB`
    (`-17.1%`)**, `regex-syntax` `ops` **`67 -> 55 MB` (`-17.9%`)**;
    `pliron-ir-opt` unit tests `118/118` ok.
  - **Scoped next step (`Operation::attributes: OpSpan`)**:
    `PLIRON_ATTR_STATS=1` on `regex-syntax` shows `set 192,369`, `hit 184,672`,
    `miss 7,697`, **`promote 62,137` heap `Vec` spills**, and only **23
    distinct static attribute keys**. Moving `Operation::attributes` from
    `SmallMap<Identifier, AttrInstId, 1>` (`48 B` inline) to `OpSpan` (`8 B`)
    into `Context::op_attr_pool: Vec<(u32, AttrInstId)>` (`8 B`/attr) touches
    ~84 lines in `vendor/pliron/{src,pliron-llvm}/`, 9 lines in
    `pliron-derive/src/`, and ~22 lines outside `vendor/` — completely
    tractable in-tree and estimated at **`~26–39 MB` net on `syn`** and
    **`~9–13 MB` net on `regex-syntax`** plus eliminating all `62k`/`~180k`
    heap spill mallocs.
- **Lever 3 (`SerModule` / `encode_module` streaming)**:
  - Pre-patch `PLIRON_LTO_IR=0` attribution showed `LTO_IR` still cost
    **`+52.4M RSS / +75.3M fp` on `syn`** and **`+11.6M RSS / +10.3M fp` on
    `regex-syntax`** even with `PLIRON_LTO_Z=2` (because `encode_module` built
    the full `SerModule` AST + `postcard::to_allocvec` + `compress_to_vec`'s
    `ir.len()/2` pre-allocation while CGU `Context`s stayed live).
  - **Landed `PLIRON_LTO_STREAM`** (`1349cde0` default-off, `c0f57458`
    default-on): streams `SerFunc` records straight into
    `miniz_oxide::deflate::core::compress_to_output` (`PLIRSTR\0` prefix;
    `decode_module` supports both streaming and legacy payloads).
    - `regex-syntax`: `397.9/294.7 -> 391.7/286.9 MiB` (**`-6.2M RSS / -7.8M fp`**,
      54% of remaining `LTO_IR` gap vs `386.5/281.4 MiB`), wall `1.16 -> 1.19s`,
      rlib `3.37M` unchanged.
    - `syn`: `673.2/600.9 -> 668.8/596.4 MiB` (**`-4.4M RSS / -4.5M fp`** vs
      `LTO_IR=0` `657.9/567.0 MiB`), wall `2.81 -> 2.82s`, rlib `7.50 -> 7.49M`.
    - `gate.py --only lto`: passed (`4.2s`).

## Fresh Per-Input MEM Attribution (`ctxmem`, 16-CGU sums at stage B)

### Before Round 6 (`93db402c`)

| container | `regex-syntax` (MB / entries) | `syn` (MB / entries) |
|---|---:|---:|
| `ops` | **67 MB** / 194,596 | **199 MB** / 465,059 |
| `use_links` | 14 MB / 424,291 | 54 MB / 1,239,995 |
| `blocks` | 7 MB / 44,220 | 42 MB / 111,866 |
| `op_kind` | 8 MB / 274,698 | 36 MB / 799,231 |
| `op_links` | 3 MB / 274,633 | 25 MB / 799,126 |
| `operands` | <1 MB/CGU / 232,330 | 11 MB / 544,546 |
| `results`/`succs`/`bargs`/`regions` | <1 MB/CGU | <1 MB/CGU |
| `LTO_IR` delta vs `LTO_IR=0` | +11.6M RSS / +10.3M fp | +52.4M RSS / +75.3M fp |

### After `concrete_op` removal (`6b59472b`) + `PLIRON_LTO_STREAM` (`c0f57458`)

| container | `regex-syntax` (MB) | `syn` (MB) |
|---|---:|---:|
| `ops` | **55 MB** (`-12 MB`, `-17.9%`) | **165 MB** (`-34 MB`, `-17.1%`) |
| `use_links` | 14 MB | 54 MB |
| `blocks` | 7 MB | 42 MB |
| `op_kind` | 8 MB | 36 MB |
| `op_links` | 3 MB | 25 MB |
| `operands` | <1 MB/CGU | 11 MB |
| `LTO_IR` delta vs `LTO_IR=0` (standalone) | +5.2M RSS / +5.5M fp | +10.9M RSS / +29.4M fp |

Note: `op_kind.len()` shows slot high-water (`274,698` vs `194,596` live on
`regex-syntax` = 29% dead slots; `799,231` vs `465,059` live on `syn` = 42%
dead slots). `syn` `PLIRON_MEM_MARK=1` peaks at `644M` fp at `2809ms`
(`pass nocap`), vs `611M` with `PLIRON_LTO_IR=0`.

## Lever 1: Wasm Module Size Attribution (`wasmbench.wasm`)

`LLVM`: `97,403 B` (`Code 76,529 B`, `Data 8,871 B`).
`pliron` (`93db402c`): `123,842 B` (`Code 95,332 B`, `Data 13,734 B`, **`1.271x`**, `+26,439 B`).

- **Sections**: `Code +18,803 B` (71.1%, `1.246x`), `Data +4,863 B` (18.4%,
  `1.548x` — `+774 B` is `-Zbuild-std` path prefix length, `+4,090 B` is 18 vs
  9 `rustlib` panic locations), `Type +88 B`, `Global +40 B`, `Function +23 B`.
- **Locals decls**: `739 -> 970 B` (`+231 B`, not the gap).
- **Instruction counts** (`36,191 -> 49,104`): `br` `438 -> 1,492` (`3.41x`),
  `block` `1,145 -> 2,135` (`1.86x`), `end` `1,549 -> 2,557` (`1.65x`),
  `local.set` `2,216 -> 4,195` (`1.89x`), `local.get` `9,415 -> 13,117`
  (`1.39x`).
- **Top normalized `Code` regressions**: `k_hmget` `+2,065 B`, `k_sortw`
  `+1,562 B`, `dragon::format_shortest` `+1,533 B`, `<u128 as Debug>::fmt`
  `+1,012 B` (`273 -> 1,285`), `grisu::format_exact_opt` `+981 B`, `ipnsort`
  `+846 B`, `Big32x40::mul_pow2` `+829 B`, `k_parse_only` `+757 B`,
  `small_sort_network` `+741 B`, `grisu::format_shortest_opt` `+717 B`,
  `<u128 as LowerHex>::fmt` `+489 B` (`126 -> 615`).
- **Example (`<u64 as LowerHex>::fmt`)**: `56` lines LLVM (1 rolled loop) vs
  `338` lines pliron (unrolled 16x into nested `block`/`br` pyramid because
  `assert_unchecked(offset < 16)` bounded the loop even with `if remain == 0 {
  break; }`).

### Linked `wasmbench.wasm` Kill-Switch Sweep

| knob | total | delta | ratio | `Code` | `--perturb=8 --best` vs default |
|---|---:|---:|---:|---:|---|
| LLVM | 97,403 B | — | — | 76,529 B | — |
| default (`93db402c`) | 123,842 B | +0 | 1.271x | 95,332 B | 1.000 |
| **`PLIRON_PUNROLL_KEXIT=2`** | **121,421 B** | **-2,421 B** | **1.247x** | **93,047 B** | **1.001** (all 16 flat, `hmget -0.8%`) |
| `PLIRON_PEEL=0` | 118,966 B | -4,876 B | 1.221x | 90,456 B | 1.014 (`parse_only +21.9%`, rejected) |
| `PLIRON_PUNROLL_COUNTED_WASM_NOSTORE=1` | 122,211 B | -1,631 B | 1.255x | 93,701 B | 1.024 (`matmul +30.2%`, `sieve +6.7%`, rejected) |
| `PLIRON_PUNROLL_COUNTED_WASM=0` | 122,749 B | -1,093 B | 1.260x | 94,239 B | 1.019 (`matmul +30.2%`, rejected) |
| `PLIRON_PUNROLL=0` | 113,663 B | -10,179 B | 1.167x | 85,289 B | ceiling (not tested) |
| `PLIRON_JUMPTHREAD=0` | 113,033 B | -10,809 B | 1.160x | 84,627 B | ceiling (not tested) |
| `PLIRON_UNROLL=0` | 122,233 B | -1,609 B | 1.255x | 93,723 B | ceiling (not tested) |
| `PLIRON_WBRIF=0` | 120,962 B | -2,880 B | 1.242x | 92,452 B | ceiling (not tested) |
| `PLIRON_PUNROLL_DWLATCH=0` | 123,913 B | +71 B | 1.272x | 95,403 B | worse |
| `PLIRON_PUNROLL_GROWTH=50` | 123,842 B | +0 B | 1.271x | 95,332 B | no-op |

### Native `placement.py` check for `PLIRON_PUNROLL_KEXIT=2`

`PLIRON_PROFILE=release python3 harness/placement.py kernels all --copies 4 --stat min --cand kexit2:PLIRON_PUNROLL_KEXIT=2` (load 27.8):
- **`sortw`**: instructions/op **`+18.640%`** (`REAL loss`), cycles/op **`+12.38%`** (`REAL loss`).
- `chars_alpha` `+0.006%` insns, `sieve` `+0.021%` insns, `iterw` `+0.20%` cyc.
- Therefore `KEXIT=2` is gated **wasm-only** as **`PLIRON_PUNROLL_KEXIT_WASM=2`**.

## Stacked `harness/ctime.py --runs 3` (`745ba6f6`, release, macOS)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.306 / 148.7 / 29,260 | 0.315 / 188.9 / 37,884 | 1.028 / 1.270 / 1.295 |
| `kernels-wasm` | 0.369 / 129.2 / 26,827 | 0.298 / 165.0 / 32,198 | 0.807 / 1.277 / **1.200** |
| `regex-syntax` | 1.066 / 289.0 / 224,792 | 1.064 / 403.0 / 278,528 | 0.999 / 1.395 / 1.239 |
| `regex-wasm` | 1.867 / 253.8 / 207,914 | 1.492 / 329.6 / 241,663 | 0.799 / **1.299** / **1.162** |
| `syn` | 2.384 / 590.0 / 1,005,456 | 2.681 / 682.6 / 820,984 | 1.124 / 1.157 / 0.817 |
| **geomean** | | | **CMP 0.943 (104) / MEM 1.277 (82) / SIZ 1.128 (91)** |

Including `wasmbench.wasm` (`121,421 / 97,403 = 1.247`): **`SIZ 1.147` (rating `90`, up from `89`)**.

## Verification

- `cargo test -p pliron-ir-opt --lib`: `118 passed; 0 failed` (`6b59472b`).
- `PLIRON_LTO_STREAM=1 PLIRON_PROFILE=release python3 harness/gate.py --only lto`: passed (`4.2s`).
- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm`: passed (`27.9s`, all 6 sysroot legs).
- `PLIRON_PROFILE=release python3 harness/gate.py`: passed **159/159 jobs in 762.2s (`745ba6f6`)**.
