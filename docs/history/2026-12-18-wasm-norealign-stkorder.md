# 2026-12-18 — `PLIRON_WASM_NOREALIGN` and `PLIRON_WASM_STKORDER` flipped default-on (`a4e72824`)

## Motivation

`PLIRON_WASM_NOREALIGN` (`strip_realign`, N9 #9) was held opt-in on 2026-11-16
after a `--layouts=3` run showed `parse_only` shifting -10.3% -> -4.4% (with
identical TurboFan code aside from a 4-byte loop shift). `docs/history/2026-11-17-v8-placement.md`
later established `--perturb=8` as the placement-averaged verdict.
`PLIRON_WASM_STKORDER` (`stkorder.rs`) was opt-in and already diffcheck- and
corpus-clean.

## `--perturb=8` V8 benchmarks (vs `base.wasm` = `124,217 B`)

Measured with `node bench/wasm/run.mjs llvm.wasm base.wasm <cand>.wasm --perturb=8`
on release builds (macOS, node v26.12.1):

- **`PLIRON_WASM_NOREALIGN=1`** (`124,016 B`, `-201 B`):
  - `geomean pliron/llvm = 0.945   geomean extra/llvm = 0.945 (16 kernels)`
  - `parse_only`: `295.598 ms (+9.2% [-4.5%..9.8%])` vs `295.300 ms (+9.1% [-4.8%..9.6%])`
  - `tokenize`: `3.765 ms (-32.0% [-33.0%..-31.0%])` vs `3.787 ms (-31.4% [-33.1%..-30.3%])`
  - `strwork`: `15.283 ms (+21.4%)` vs `15.138 ms (+21.1%)`
  - Every single one of the 16 kernels overlaps within noise; the 2026-11-16
    `--layouts=3` delta was pure loop-alignment placement noise.
- **`PLIRON_WASM_STKORDER=1`** (`124,043 B`, `-174 B`):
  - `geomean pliron/llvm = 0.945   geomean extra/llvm = 0.943 (16 kernels)`
  - `hashmap`: `+2.3%` -> `+1.7%`; `hmget`: `-3.6%` -> `-4.2%`; `iterw`: `-22.3%` -> `-22.6%`
  - `parse_only`: `+9.2%` -> `+9.3%`; `sieve`: `+3.7%` -> `+3.3%`; `tokenize`: `-31.8%` -> `-32.0%`

## Stacked `harness/ctime.py --runs 3` (`a4e72824`, release, macOS)

| input | LLVM | pliron | ratio |
|---|---:|---:|---|
| `kernels` | 351ms / 149.7 MiB / 29,260 B | 366ms / 190.3 MiB / 38,204 B | 1.04x / 1.271x / 1.306x |
| `kernels-wasm` | 443ms / 129.4 MiB / 26,827 B | 345ms / 165.2 MiB / 33,125 B | 0.78x / 1.277x / 1.235x (**-289 B**) |
| `regex-syntax` | 1246ms / 284.8 MiB / 224,792 B | 1279ms / 410.9 MiB / 283,600 B | 1.03x / 1.443x / 1.262x |
| `regex-wasm` | 2149ms / 253.6 MiB / 207,914 B | 1707ms / 333.5 MiB / 243,061 B | 0.79x / 1.315x / 1.169x (**-653 B**) |
| `syn` | 3022ms / 587.0 MiB / 1,005,456 B | 3041ms / 717.0 MiB / 821,080 B | 1.01x / 1.222x / 0.817x |

Note: `kernels-wasm` saved exactly `-75 B` (`NOREALIGN`) + `-214 B` (`STKORDER`)
= `-289 B`; `regex-wasm` saved exactly `-648 B` + `-5 B` = `-653 B` (and
`PLIRON_WASM_NOREALIGN` removes ~51 KB on `dsa`). 5-input SIZ geomean improved
`1.145x -> 1.142x`; CMP geomean `0.923x`, MEM geomean `1.304x`.

Off switches: `PLIRON_WASM_NOREALIGN=0`, `PLIRON_WASM_STKORDER=0`.

## Verification

- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm`: passed (29.0s, 2 jobs).
- Full default `PLIRON_PROFILE=release python3 harness/gate.py`: run on `a4e72824`.
