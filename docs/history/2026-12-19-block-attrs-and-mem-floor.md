# 2026-12-19 (Round 8) — Boxed `BasicBlock::attributes`, dead-slot / `UseLinks` / `NodeLinks` attribution, and the MEM floor

## Summary

- **Landed `f2e4b1fb`** — `pliron: box BasicBlock::attributes only when non-empty (48 -> 8 B/slot)`:
  - Replaced inline `AttributeDict` (`48 B`) on `BasicBlock` with
    `Option<Box<AttributeDict>>` (`8 B`, allocates only when a block has
    attributes). Only ~11 call sites outside `basic_block.rs`.
  - **`pliron-ir-opt` tests**: `163/163` passed.
  - **`syn`**: `blocks` **`42 -> 30 MB` (`-28.6%`)**, `fp` **`579.0 -> 546.6 MiB` (`-32.4 MiB`)**.
  - **`regex-syntax`**: `blocks` **`7 -> 3 MB` (`-57.1%`)**, `fp` **`273.0 -> 269.7 MiB`**.
  - **`ctime.py --runs 3`**: **`MEM 1.230 -> 1.220x` (rating `86`, up `+10 pts` from Round 1's `76`)**,
    **`CMP 0.959` (`103`)**, all 5 outputs **100% byte-identical**.
- **Dead `ops` slots (41.8% / `334,172` on `syn`, 29.2% / `80,102` on `regex-syntax`)**:
  - `PLIRON_CONSTINTER` already runs at creation time (`pliron-ir-opt/src/sroa.rs:1158`).
  - `PLIRON_INLINE=0` still has **45.6% dead slots** (`sub 388,552 -> pub 219,144`, `hw 402,954`,
    `dead 183,810`) on `syn`: `~170k` come from `earlydead-free` erasing unused CGU-private
    copies right after `submit`, and the other `~164k` under default `INLINE` come from
    `inline` + `sroa`/`instcombine`/`dce` churn (recycled into `SlotMap`'s free list, which
    cannot shrink without global `Ptr<Operation>`/`Value` compaction).
  - `PLIRON_INLINE_CLEAN=1` cuts `hw` (`-7..9%`), RSS (`-8..-10 MiB`), and wall
    (`-0.07..-0.16s`), **but grows `.text` on 4/5 inputs** (`kernels +1,424 B`,
    `kernels-wasm +255 B`, `regex-syntax +2,228 B`, `regex-wasm +4,874 B`, `syn -1,168 B`),
    because pre-inline cleanup shrinks callees under `DEFAULT_LIMIT=320`; stays default-off.
- **`UseLinks` (`54 MB` `syn`) and `NodeLinks` (`25 MB` `syn`)**:
  - `UseSlot` = **`24 B` exact** (`user_op` 8 B + `use_uid` 8 B + `prev`/`next` 8 B).
    `syn` `1,239,995` slots = `29.8 MB` live high-water vs `54 MB` cap (`1.81x`
    `reserve_ir`/doubling slack). SoA (`gen: u32`) saves only `4 B`/slot (~`5 MB` summed,
    ~`2.5 MB` RSS).
  - `NodeLinks<Operation>` = **`24 B` exact** (`slotmap::KeyData` has a `NonZeroU32` niche,
    so `Option<Ptr<T>>` is `8 B`). `syn` `799,126` slots = `19.2 MB` live high-water vs
    `25 MB` cap (`1.30x` slack).
  - Neither is dominated by struct bloat; `mem_report` overstates untouched `reserve_ir`
    virtual pages (`src/context.rs:96`).

## Dead-Slot & Inliner Probes (`PLIRON_MEM_MARK=1`, release)

| input / knob | wall | RSS | fp | `sub` ops | `pub` ops | `hw` ops | dead (%) | `ops` MB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `regex-syntax` default | 2.07s | 372.0M | 268.9M | 140,615 | 194,596 | 274,698 | 80,102 (29.2%) | 35M |
| `regex-syntax` `DEADFREE=0` | 2.19s | 421.2M | 320.3M | 140,615 | 440,876 | 531,988 | 91,112 (17.1%) | 58M |
| `regex-syntax` `INLINE_CLEAN=1` | 2.00s | 362.4M | 264.0M | 140,615 | 179,597 | 250,945 | 71,348 (28.4%) | 35M |
| `regex-syntax` `REPART=0` | 2.71s | 395.5M | 292.5M | 163,244 | 217,174 | 317,723 | 100,549 (31.6%) | 38M |
| `regex-syntax` `INLINE=0` | 4.12s | 352.1M | 247.0M | 140,615 | 117,813 | 143,099 | 25,286 (17.7%) | 31M |
| `syn` default | 6.21s | 635.1M | 562.7M | 388,552 | 465,059 | 799,231 | 334,172 (41.8%) | 114M |
| `syn` `DEADFREE=0` | 6.35s | 835.3M | 732.4M | 388,552 | 937,617 | 1,513,298 | 575,681 (38.0%) | 194M |
| `syn` `INLINE_CLEAN=1` | 6.05s | 626.9M | 554.5M | 388,552 | 441,796 | 742,506 | 300,710 (40.5%) | 108M |
| `syn` `REPART=0` | 6.97s | 694.0M | 621.7M | 521,475 | 542,318 | 1,010,977 | 468,659 (46.4%) | 118M |
| `syn` `INLINE=0` | 8.92s | 536.5M | 449.2M | 388,552 | 219,144 | 402,954 | 183,810 (45.6%) | 103M |

## Stacked `harness/ctime.py --runs 3` (`f2e4b1fb`, release, macOS)

| input | LLVM (s / MiB / B) | pliron (s / MiB / B) | ratio (CMP / MEM / SIZ) |
|---|---|---|---|
| `kernels` | 0.309 / 148.9 / 29,260 | 0.335 / 186.8 / 37,884 | 1.083 / 1.255 / 1.295 |
| `kernels-wasm` | 0.406 / 129.3 / 26,827 | 0.336 / 161.9 / 32,198 | 0.827 / 1.252 / 1.200 |
| `regex-syntax` | 1.105 / 289.1 / 224,792 | 1.122 / 382.5 / 278,528 | 1.015 / **1.323** / 1.239 |
| `regex-wasm` | 1.899 / 253.6 / 207,914 | 1.541 / 309.5 / 241,663 | 0.811 / **1.221** / 1.162 |
| `syn` | 2.369 / 602.9 / 1,005,456 | 2.605 / 643.0 / 820,984 | 1.100 / **1.066** / 0.817 |
| **geomean** | | | **CMP 0.959 (103) / MEM 1.220 (86) / SIZ 1.128 (91)** |

Including `wasmbench.wasm` (`121,421 / 97,403 = 1.247`): **`SIZ 1.147` (rating `90`)**.

## What the MEM Floor Looks Like

Across Rounds 6–8 (`93db402c -> f2e4b1fb`), summed 16-CGU `ctxmem` capacity on `syn` fell
**`367 MB -> 238 MB` (`-129 MB`, `-35.1%`)** (`ops 199 -> 114 MB`, `blocks 42 -> 30 MB`,
`op_kind 36 -> 4 MB`). Remaining gap to LLVM:
- **`syn`**: `643M` vs `603M` (**`1.066x`**, `+40M`; baseline rustc front-end before CGU 00 is
  `193M`, `INLINE=0` is `536M`) — effectively at parity.
- **`regex-syntax`**: `383M` vs `289M` (**`1.323x`**, `+94M`; baseline rustc front-end before
  CGU 00 is `115M`, `INLINE=0` is `352M`, and ALL 16 CGUs' `ctxmem` combined sum to only
  `55 MB`: `ops=35M`, `use_links=14M`, `blocks=3M`, `op_links=3M`, `op_kind/operands/attrs<1M`/CGU).
- The remaining `~94 MiB` on `regex-syntax` is therefore architectural (8 in-flight CGU
  `Context`s + Cranelift/regalloc2 per-worker working set + `inline` expansion + `LTO_IR`),
  not a single bloated IR struct.

## Wasm `-Zbuild-std` Path Prefix & Cold Panic Paths

- `+774 B` in `wasmbench.wasm` `Data` is a build-system artifact: `bench/wasm/run.sh` rebuilds
  std via `-Zbuild-std=std,panic_abort` without `--remap-path-prefix`, embedding 91-byte
  `/Users/wow/.rustup/.../lib/rustlib/src/rust/` instead of prebuilt std's 48-byte
  `/rustc/1a2c4797ef2570bd76ca5dee34449169bc7dc457/` (×18 occurrences).
- The 6 extra `library/*.rs` panic paths (`str/mod.rs`, `escape.rs`, `fmt/mod.rs`,
  `fmt/num.rs`, `ptr/mut_ptr.rs`, `quicksort.rs`) pull in `slice_error_fail_rt` (`1,700 B`),
  `escape_debug_ext` (`1,172 B`), and `Range<u32>::fmt` (`1,429 B`) plus `~3.5 KB` of `Data`.
  No IR-level `&str`/char-boundary panic removal was attempted here (high miscompile risk for
  a single fixture).

## Verification

- `cargo test -p pliron-ir-opt --tests`: `163 passed; 0 failed` (`f2e4b1fb`).
- `PLIRON_PROFILE=release python3 harness/gate.py --only wasm`: passed (`23.6s`, all 6 sysroot legs, `f2e4b1fb`).
- `PLIRON_PROFILE=release python3 harness/gate.py`: passed **159/159 jobs in 892.8s (`f2e4b1fb`)**.
