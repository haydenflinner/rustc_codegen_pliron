# 2026-12-18 — `regex-syntax` MEM re-attribution, `lto_ir` dedup, and `PLIRON_MEMFAST_NOCOLD`

## `regex-syntax` MEM re-attribution (`peak_footprint_mib`)

With `CONSTINTER`, `IRCOMPACT`, `NOCAP_FAST`, and `WASM_LOWCAP=32` all on:

- Post-`ircompact` `ctxmem` across all 16 `regex-syntax` CGUs sums to:
  `ops=67 MB` (194,596 live ops; ~275k arena slots), `use_links=14 MB`
  (424k), `op_kind=8 MB`, `blocks=7 MB`, `op_links=3 MB`. Span pools
  (`operands`, `results`, `succs`, `bargs`, `regions`) are all **`0 MB`
  each per CGU** post-`ircompact` — they are no longer the `regex-syntax`
  gap.
- The 16-CGU lifetime peak (`308 MiB` footprint) occurs at `t=185ms` while
  all 8 inflight CGUs (`cgu.00..03, 12..15`) run IR-opt simultaneously
  (`115 MiB` rustc baseline -> `193 MiB` at 8 pre-inline submits ->
  `308 MiB` post-inline). `PLIRON_IRCOMPACT=0` only moves `fp` `311.2 -> 316.9 MiB`.
- Ablating `PLIRON_LTO_IR=0` exposed a large, unintended overhead:
  - `regex-syntax` 16 CGU: `416.1 -> 398.3 MiB` RSS (`-17.8`), `312.9 -> 293.2 MiB` fp (`-19.7`), `1.40 -> 1.11s`, rlib `12 -> 2.3 MB`.
  - `syn`: `739.9 -> 687.1 MiB` RSS (`-52.8`), `667.6 -> 604.1 MiB` fp (`-63.5`), `3.09 -> 2.77s`, rlib `35 -> 4.9 MB` (vs LLVM `10 MB`).
- With `PLIRON_LTO_IR=0`, the remaining `regex-syntax` gap to LLVM
  (`215.8 MiB` fp) comes from `inline`: `PLIRON_INLINE=0` drops `fp`
  `297.4 -> 231.1 MiB` (`-66.3 MiB`, within `15 MiB` of LLVM), while
  increasing `.text` (`370,940 -> 458,564 B`). `PLIRON_DEADFREE=0` jumps
  `fp` `297.4 -> 373.8 MiB` (`+76.4 MiB`).
- Throttle check (median of 3): `PLIRON_CGU_INFLIGHT=6` cuts `regex-syntax`
  RSS `413.2 -> 390.0 MiB` (`1.23 -> 1.29s`), but regresses `syn` wall
  `2.90 -> 3.51s` (+21%), so `INFLIGHT` stays `8`.
- `PLIRON_ALWAYS_DEADFREE=1` (probe, dropped) was neutral (`regex-syntax`
  `fp 315.1 -> 313.6 MiB`, `syn` `655.7 -> 651.0 MiB`).

## Changes

1. **`lto_ir` dedup (`988d0d57`)**:
   - `src/lto.rs::LtoPayload::encode()`: pre-size a single `Vec<u8>` and
     write via `postcard::to_extend` instead of allocating a temporary
     `postcard::to_allocvec` and extending `MAGIC.to_vec()`.
   - `src/cgupool.rs::finish_pre()`: when `!cfg.fat_lto` and
     `st.lto_payload.is_some()`, move `encoded` straight into
     `st.lto_payload` and return `lto_ir = None` (`lto::fat` falls back to
     reading the embedded object payload).
   - Cuts `regex-syntax`'s `LTO_IR` overhead vs `PLIRON_LTO_IR=0` from
     `-17.8M RSS / -19.7M fp` to `-5.8M RSS / -5.3M fp` (~70% closed), and
     `syn` peak footprint by ~18 MiB (`667 -> 649 MiB`).
   - Verified `harness/gate.py --only lto` green (`4.2s`).

2. **`PLIRON_MEMFAST_NOCOLD` (`8953b7a3` default-off, `89c37027` default-on)**:
   - Ablating `regex-syntax` `.text` (`370,940 B` vs LLVM `280,395 B`)
     showed `PLIRON_MEMFAST=0` was the single largest size lever
     (`-20,056 B`, 22% of the gap to LLVM; `PLIRON_MEMFAST_SMALLFN=0`
     `-7,336 B`, `PLIRON_MEMFAST_SMALL=0` `-14,304 B`, `PLIRON_INLINE_ITER=0`
     `-5,464 B`, `PLIRON_JUMPTHREAD=0` `-4,608 B`).
   - `PLIRON_MEMFAST_NOCOLD` skips `small_copy_or_call` (the 6-block
     runtime-size `memcpy`/`memmove` fast path) in blocks already marked
     cold by `cold_blocks()` (`is_cold(cb)`), emitting the libc call instead.
   - `nm` diff on `kernels` showed only `reserve_rehash` (`-64 B`) and
     `small_sort_general` (`-256 B`) changed.
   - `harness/placement.py kernels "Hash|Sort" --copies 8 --stat min`:
     - `hashmap`: `instructions/op -0.029%`, `cycles/op +0.16%` (own range `[-0.76..+0.84]`) -> placement.
     - `sortw`: `instructions/op -0.007%`, `cycles/op +0.03%` (own range `[-0.41..+1.50]`) -> placement.
   - Both wasm inputs are byte-identical. Off switch: `PLIRON_MEMFAST_NOCOLD=0`.

## Stacked `harness/ctime.py --runs 3` (`89c37027`, release, macOS)

| input | LLVM | pliron | ratio | delta vs `a4e72824` |
|---|---:|---:|---|---|
| `kernels` | 345ms / 149.4M / 29,260 B | 371ms / 190.9M / 37,884 B | 1.075x / 1.278x / 1.295x | **-320 B** |
| `kernels-wasm` | 435ms / 129.4M / 26,827 B | 346ms / 165.8M / 33,125 B | 0.794x / 1.282x / 1.235x | +0 B |
| `regex-syntax` | 1166ms / 291.7M / 224,792 B | 1233ms / 411.3M / 281,776 B | 1.057x / 1.410x / 1.253x | **-1,824 B**, **MEM 1.443x -> 1.410x** |
| `regex-wasm` | 2055ms / 253.9M / 207,914 B | 1660ms / 326.1M / 243,061 B | 0.808x / 1.285x / 1.169x | +0 B, **MEM 1.315x -> 1.285x** |
| `syn` | 2640ms / 598.2M / 1,005,456 B | 2854ms / 701.8M / 820,984 B | 1.081x / 1.173x / 0.817x | **-96 B**, **-15.2M RSS** |
| **geomean** | | | **CMP 0.954x (105) / MEM 1.283x (78) / SIZ 1.139x (88)** | |

## Remaining next levers

1. **MEM (`regex-syntax` `1.410x`)**: `LTO_IR` serialization still holds
   uncompressed postcard (`syn` rlib `35 MB` vs LLVM `10 MB`, `regex-syntax`
   `12 MB` vs `2.3 MB`) and allocates `SerModule` transiently inside
   `encode_module`; streaming or compressing `LTO_IR` would close the
   remaining ~`40 MiB` `syn` / ~`5 MiB` `regex-syntax` `LTO_IR` gap. Beyond
   that, `ops` arena footprint (`~200+ B/slot`, `67 MB` summed on
   `regex-syntax`) and `inline` growth dominate (`PLIRON_INLINE=0` is within
   `15 MiB` of LLVM). On `-Ccodegen-units=1`, native `lower_clif` also shows
   a `+68 MiB` `phaseB` peak (same unbounded `start_jobs` pattern fixed for
   wasm by `PLIRON_WASM_LOWCAP=32`).
2. **SIZ (`kernels` `1.295x`, `regex-syntax` `1.253x`)**: cold/non-loop
   gating of `MEMFAST_SMALLFN` (`-7,336 B`), `PLIRON_INLINE_ITER` (`-5,464 B`),
   and `PLIRON_JUMPTHREAD` (`-4,608 B`) — each needs held-out instruction
   checks because `MEMFAST_SMALLFN=1024` won `protobuf -0.83%` on 2026-11-22.
