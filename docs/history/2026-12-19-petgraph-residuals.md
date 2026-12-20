# 2026-12-19: `petgraph_alloc` residuals — `PLIRON_RETEST_TRICHOTOMY`, `PLIRON_COLDSTORE_SINK`, and ARM64 `EGSAFE_LIVE`

Follow-up to [`2026-12-19-petgraph-alloc-attribution.md`](2026-12-19-petgraph-alloc-attribution.md) targeting the remaining `petgraph_alloc` residuals on baseline `3012bb14`.

## 1. Root cause and fix: `Ord::cmp` triple/double-`cmp` (`PLIRON_RETEST_TRICHOTOMY`, flipped on)

In final CLIF of `petgraph::algo::dijkstra::with_dynamic_goal`, all four `Ord::cmp` sites (including `BinaryHeap::sift_down`'s pick-child comparison) kept a 3-block cascade:

```clif
brif (icmp.i32 eq a, b), block_eq, block_ne
block_ne: brif (icmp.i32 ult a, b), block_lt, block_gt
block_gt: brif (icmp.i32 ugt a, b), block_gt_real, block_cold_trap
```

`edgeknown::retests()` only checked exact `eq_key` or identical `rel_key`, so `!(a == b) && !(a < b) => a > b` never folded. Even after folding `block_gt` to an unconditional jump, `block_eq` and `block_gt_real` stayed separate blocks in 1 of the 4 sites (`sift_down`'s `block454/455/458`), where `block454` passed `v4394` (`-> v873`) and `block1043` jumped to `block475(v4398)` (`v4398 -> v873`).

Fix (`pliron-clif-opt/src/edgeknown.rs`, commit `09ecc19c`):
- Track a signedness-safe 3-bit `< / == / >` trichotomy mask (`rel_mask`, `swap_mask`, `cmp_key`) in `retests_inner`; mixed signed/unsigned predecessor chains never intersect.
- Remove single-use dead `IntCompare` instructions left behind by folded `brif`s so the block becomes a pure single-`jump` trampoline.
- In `fold_trichotomy_pairs`, look through up to 2 pure single-`jump` trampolines, resolve `BlockArg::Value` aliases via `dfg.resolve_aliases`, move `mc_inst` into the outer block, remove the merged `mid` block, and collapse `brif` to a branchless `select` + `jump` when both arms converge on the same block differing in at most 2 scalar args.
- Unit tests: `edgeknown::tests::trichotomy_folds_ord_cmp_cascade_and_pairs` (covers unsigned cascade, mixed-signedness negative, differing-target negative, signed swapped operands, and aliased `BlockArg` `sift_down` shape converting to `select` + `jump`, all checked with `verify_function`).

Resulting `sift_down` inner step:
- x86-64: `movl 0x8(%r15,%r14,8), %esi; cmpl 0x10(%r15,%r14,8), %esi; cmovbq %rcx, %rbx` (1 fused compare, branchless).
- ARM64: `cmp w11, w12; csel x6, x10, x6, lo` (1 compare, branchless).

### Measured results (5-round interleaved, `PLIRON_STEPCACHE=0`, exact checksum `9618738`)

| Platform | Side | Wall | Insns | vs LLVM | Cycles | vs LLVM |
|---|---|---:|---:|---:|---:|---:|
| x86-64 (`big-vps`, `perf stat`) | LLVM | `9.390 ms` | `60,939,618` | `1.000×` | `39,413,558` | `1.000×` |
| x86-64 | `tri0` | `12.675 ms` | `79,111,136` | `1.298×` | `52,719,312` | `1.338×` |
| x86-64 | **`tri1`** | **`10.896 ms`** | **`77,232,279` (`-1.88M`, `-2.37%`)** | **`1.267×`** | **`45,713,911` (`-7.01M`, `-13.29%`)** | **`1.160×`** |
| ARM64 (macOS, `time -l`) | LLVM | `7.475 ms` | `75,506,112` | `1.000×` | `33,798,973` | `1.000×` |
| ARM64 | `tri0` | `9.592 ms` | `90,247,930` | `1.195×` | `41,003,521` | `1.213×` |
| ARM64 | **`tri1`** | **`8.551 ms`** | **`88,470,109` (`-1.78M`, `-1.97%`)** | **`1.172×`** | **`37,850,599` (`-3.15M`, `-7.69%`)** | **`1.120×`** |

All 5 `appbench-ext` workloads (3-round interleaved, all checksums `OK`, `tri1 / tri0`):

| Workload | x86-64 ins | x86-64 cyc | ARM64 ins | ARM64 cyc |
|---|---:|---:|---:|---:|
| `lz4_roundtrip` | `1.0000` | `0.9165` | `0.9998` | `0.9995` |
| `fft_f64` | `1.0000` | `1.0289` | `1.0000` | `1.0056` |
| `petgraph_alloc` | `0.9751` | `0.8683` | `0.9805` | `0.9217` |
| `bigint_modpow` | `1.0000` | `1.0750` | `0.9995` | `1.0018` |
| `chacha_arx` | `0.9999` | `0.9987` | `1.0005` | `1.0025` |

`std` corpus replay (`4,075` functions, `PLIRON_VERIFY=full --check`): `3,632 ok`, `443 inconclusive`, `0 fail`, `0 panic`.

## 2. Added default-off: `PLIRON_COLDSTORE_SINK` (`11c3c7ce`)

Added `guardsink::cold_stores` (`pliron-clif-opt/src/guardsink.rs`, late step `coldstore` after `retest`) to sink direct `notrap` stores to a local `explicit_slot` into a cold single-predecessor successor block when every read/escape of the slot is dominated by that cold block.

- Unit tests: `cold_store_sinks_into_cold_panic_block`, `cold_store_bails_when_hot_or_outside_touches_slot` (verified with `verify_function`).
- `std` corpus replay (`4,075` functions, `PLIRON_VERIFY=full --check`): `3,632 ok`, `443 inconclusive`, `0 fail`, `0 panic` (both alone and combined with `PLIRON_RETEST_TRICHOTOMY=1`).
- x86-64 `petgraph_alloc` (5-round): moved `movq %r14, 0x110(%rsp)` into `with_dynamic_goal`'s cold panic block (`77.11M -> 76.77M` insns, `-341k`, `-0.44%`; `45.50M -> 45.43M` cycles), while 3-round across all 5 workloads was `0.9999–1.0002` insns and ARM64 was slightly noisy (`+0.45%` insns, did not fire on `toposort`'s `ss45`/`ss48`). Kept **default-off**.

## 3. Open findings / next opportunities

- **ARM64 `PLIRON_EGSAFE_LIVE` (flipped default-on for AArch64 on 2026-12-20)**: `with_dynamic_goal` on ARM64 was skipping `egraph` entirely because `wide128` leaves dead `i128` values in `dfg.values()`, leaving `27` `mul/madd` ops (using hoisted constant registers `x25=2`, `x30=1`, `x20=8`, `x5=12`, `x6=20`). With `PLIRON_EGSAFE_LIVE=1` alone, `with_dynamic_goal` shrinks `680 -> 638` insns (`mul/madd 27 -> 4`), and combined with `PLIRON_RETEST_TRICHOTOMY=1` ARM64 `petgraph_alloc` reaches **`8.023 ms`, `35.75M` cycles (`1.0578×` LLVM cycles, `-12.80%`)** vs `8.551 ms` / `37.85M` cycles (`1.120×`). Full ARM64 evaluation (`bench/appbench-ext`, 5 interleaved rounds, exact `/usr/bin/time -l`, all checksums matched): geomean **`0.9844×` cycles (`−1.56%`)**, `1.0022×` insns (`1.0542×` LLVM cycles) — `fft_f64` `0.9724×`, `petgraph_alloc` `0.9664×`, `bigint_modpow` `0.9847×` (`1.0033×` LLVM), `lz4_roundtrip` `0.9953×`, `chacha_arx` `1.0038×`. Native `pliron-bench` (19 kernels): geomean `0.9871×`, interleaved stability check on top 8 movers flat-to-faster (`Sortw 0.9884×`, `Strwork 0.9887×`, `Fib 0.9931×`, `Varint_postcard 0.9949×`, `Chars_mixed 0.9975×`, `Varint 1.0008×`, `Arrayvec 1.0036×`, `Nbody 1.0080×`). Enabled for AArch64 (alongside x86-64, leaving wasm opt-in) via `pliron_set_aarch64_target` / `pliron_native_knob`; off switch `PLIRON_EGSAFE_LIVE=0`.
- **`toposort` (`with_dfs`) `ss9+16..24` overlap**: `rustc` MIR reuses the 32-byte `panic_fmt` `Arguments` slot `ss9` for `Edges`'s `[u32; 2]` state (`ss9+16..24`), and `ss10+20` uses an overlapping `store.i32x2`. That forces `uload32 ss9+20` / `store ss9+20` on every `Incoming` edge iteration. In addition, `cold_stores` did not yet fire on `toposort`'s `ss45`/`ss48` (`block51 -> block278`, `block59 -> block310`).
- **x86-64 `dijkstra` remaining gap (`77.23M` vs `60.94M`, `1.267×` insns / `1.160×` cycles)**: `sift_down` still reloads `len - 3` from `0x20(%rsp)` (15-GPR regalloc pressure) and `FixedBitSet` emits `shlq; testq` instead of `btq`; `bench_petgraph` graph construction and `with_dfs` (`toposort`) account for the bulk of the remaining `+16.3M` insns.
