# `memcpyopt` dst-marker soundness refinement (`11969548`) & `DROPLIM=256` four-quadrant study (2026-12-26)

## 1. Context

In [`2026-12-26-aarch64-board-verify.md`](2026-12-26-aarch64-board-verify.md), the aarch64 Popular-10 verification caught a **`+29.36M`** regression on `ruzstd` (`273.90M / 0.9390x -> 303.26M / 1.0397x`) caused by soundness commit `11969548` (`memcpyopt: do not cut dst-marker backward scan at partial writers`, which fixed a `syn::pat::parsing::multi_pat_impl` / `cssparser-macros` miscompile). Fresh x86-64 measurement at `f8d3aaf5` confirms the exact same regression was also hiding unmeasured on x86-64 (`zstd`: **`342.14M / 1.0357x`**, **`+16.45M`** worse than our refined fix).

## 2. Soundness analysis & refinement

### Why `11969548` regressed `zstd`
`11969548` stopped cutting `'scan` (the backward walk from consumers `m` / `readers`) at partial writers (`[lo, hi) != [0, n)`), so that an earlier partial writer ahead of `lifetime.start(dst)` (the `syn` shape: `store tmp[4..8]; lifetime.start(dst); store tmp[0..4]; memcpy(dst, tmp, 8)`) would not be hidden behind the later partial writer. However, in a loop like `ruzstd`'s `MatchGenerator::next_sequence` (`Zip<ChunksExact<8>, ChunksExact<8>>`), two partial writers after `lifetime.start(dst)` together cover all of `[0, n)` unconditionally: `'scan` walked past them to `lifetime.start(dst)` and then `'wcheck` wrapped around the loop back-edge and hit the same writers from the previous iteration, falsely dropping `lifetime.start(dst)`.

### Why cutting `'wcheck` at `copy` (`m`) or `lifetime.end(dst)` would be UNSOUND
A tempting shortcut — stopping `'wcheck` at `m` or `lifetime.end(dst)` — is **unsound** on loops without `lifetime.start(tmp)`:

```text
^loop:
  lifetime.start(dst)
  if cond { store tmp[4..8] <- v }   // conditional partial write
  store tmp[0..4] <- v               // unconditional partial write
  memcpy(dst, tmp, 8)                // m
  lifetime.end(dst)
  cond_br ... ^loop else ^exit
```

On an iteration where `cond == false`, `tmp[4..8]` holds the value written on an earlier iteration, carried across `m`, `lifetime.end(dst)`, the loop back-edge, and `lifetime.start(dst)` into the next iteration's `m`. Cutting `'wcheck` at `m` or `lifetime.end(dst)` would miss the prior-iteration `store tmp[4..8]`, preserve `lifetime.start(dst)`, and let `slotmerge` clobber the carried bytes.

### Exact, sound refinement (`pliron-ir-opt/src/memcpyopt.rs`)
We refine the unconditional `dst`-marker guard in `try_forward_sret` using pure LLVM IR byte-level coverage and `tmp`-lifetime semantics (strictly linear `O(|B| * pieces)` via per-bit deduplication):

1. **Atomic byte pieces**: Partition `[0, n)` at all writer `[lo, hi)` endpoints (`bounds`, capped at 64 pieces with a conservative 1-bit fallback when `bounds.len() > 65`), identical to `try_forward_sret`'s own interference scan.
2. **`must_wmask` vs `may_wmask`**:
   - `must_wmask` contains only ops where `direct_tmp_write(ctx, st, src, w)` holds: a `StoreOp` or `llvm.memcpy`/`memmove`/`memset` (which `tmp_flow` already verified has constant byte width and constant-offset GEPs) writing through a direct GEP chain from `src` with **no `BlockArgument` phi merges** and **no `sret` calls** (an `sret` callee may write only part of an `sret` slot, e.g., an enum discriminant leaving payload untouched).
   - `may_wmask` contains every writer in `writers` (including `sret` calls and phi-merged pointer writes) for all pieces it overlaps.
3. **Whole-slot `tmp` lifetime kills (`tmarks`)**: `marks` on `tmp` (`llvm.lifetime.start` / `llvm.lifetime.end`) whose size operand is absent, `< 0`, or `>= n`. Crossing any `tmarks` op renders every byte of `tmp` undef/poison in the original IR, so no earlier write to `tmp` can supply a defined byte past it.
4. **Phase 1 (`'scan`)**: Walk backward from each consumer (`m` with `[0, n)`, each `r` in `readers` with `[ro, rh)`) carrying the bitmask `left` of bytes not yet unconditionally overwritten along the current path, deduplicated per `(block, upto)` via `seen_bits` (each piece bit traverses each block at most once):
   - At `dmarks.contains(&o)`: record `hit_need[o] |= left` and cut.
   - At `tmarks.contains(&o)`: cut (remaining `left` bytes are undef in `tmp`).
   - At `must_wmask.get(&o)`: clear `left &= !k`; cut if `left == 0`.
5. **Phase 2 (`'wcheck`)**: For each hit marker `h` with `need = hit_need[h] != 0`, walk backward from `h`, cutting **only** at `tmarks` (never at `m`, `dmarks`, or other writers). If any op with `(may_wmask[o] & need) != 0` is reached, `h` is a true hit and `dst`'s markers are dropped (or moved if `move_start_marker` applies).

**Proof of soundness**: Suppose a dynamic execution carries a defined byte `b` written to `tmp` by some writer `w` across a `dst` marker `h` into a consumer `c`. Along the suffix from `h` to `c`, `b` cannot be overwritten by any direct `must_wmask` write and cannot cross any whole-slot `tmarks` op (otherwise `b` would be redefined or poisoned before `c`). Therefore `'scan` from `c` reaches `h` with `b`'s piece bit set in `left` (and thus in `hit_need[h]`). Along the prefix from `w` to `h`, `b` cannot cross any whole-slot `tmarks` op (otherwise `tmp` would be poisoned before `h`). Because `'wcheck` cuts only at `tmarks` and checks `may_wmask & need != 0`, `'wcheck` is guaranteed to reach `w`, mark `h` as a true hit, and drop `dst`'s markers.

## 3. Verification & bidirectional regression tests

All 235 `pliron-ir-opt` unit tests pass, and `harness/gate.py` passes **203/203 jobs** (including `unit`, `debuginfo`, `corpus:std`, `corpus:smoke`, `fuzzreg`, `rafuzz`, `wasm_smoke`).

Bidirectional checks on `pliron-ir-opt/src/memcpyopt.rs`:
- `dst_marker_between_early_and_partial_writers_dropped` (the `syn` test from `11969548`): **PASS** with fix; confirmed **FAIL** (`left: 1, right: 0`) under `PLIRON_UNSAFE_MEMCPYOPT_DSTMARK=1`.
- `dst_marker_in_loop_carried_partial_write_dropped` (new adversarial Counterexample #2 test: loop without `lifetime.start(tmp)` conditionally writing `tmp[4..8]`): **PASS** (`n == 0`) with fix; confirmed **FAIL** (`left: 1, right: 0`) under `PLIRON_UNSAFE_MEMCPYOPT_DSTMARK=1`.
- `dst_marker_before_loop_partial_writers_full_cover_kept` (new test for `ruzstd`'s `MatchGenerator::next_sequence` shape): confirmed **FAIL** (`left: 0, right: 1`) on `11969548`; **PASS** (`n == 1`) with fix.
- `dst_marker_in_loop_with_tmp_lifetime_start_kept` (new test for loop-scoped partial write with unwritten padding behind `lifetime.start(tmp)`): confirmed **FAIL** (`left: 0, right: 1`) on `11969548`; **PASS** (`n == 1`) with fix.

## 4. Full Popular-10 exact-callgrind sweeps (both platforms, 10/10 checksums exact)

### aarch64-linux-musl (`bench/popular/irdiff.py --iters 1 --sub`, 1-iter scale)

| crate | LLVM | before (`dc318fd0`) | after (`f8d3aaf5` + fix) | ratio | delta vs LLVM | delta vs before | chk |
|---|---:|---:|---:|---:|---:|---:|:---:|
| `rayon` | 68.66M | 62.43M (`0.9092x`) | **62.43M** | **0.9092x** | -6.23M | 0.00M | OK |
| `image` | 242.02M | 225.42M (`0.9314x`) | **225.60M** | **0.9322x** | -16.42M | +0.18M† | OK |
| `zstd` | 291.70M | 303.26M (`1.0397x`) | **273.90M** | **0.9390x** | **-17.80M** | **-29.36M** | OK |
| `ripgrep` | 561.27M | 553.27M (`0.9857x`) | **553.27M** | **0.9857x** | -8.00M | 0.00M | OK |
| `sha2` (1-iter) | 21.74M | 21.44M (`0.9864x`) | **21.44M** | **0.9864x** | -0.30M | 0.00M | OK |
| `tokio` | 275.05M | 275.48M (`1.0016x`) | **275.46M** | **1.0015x** | +0.41M | -0.02M | OK |
| `arrow` | 139.27M | 143.70M (`1.0318x`) | **140.05M** | **1.0056x** | +0.77M | **-3.65M**† | OK |
| `blake3` (1-iter) | 88.60M | 89.50M (`1.0102x`) | **89.50M** | **1.0102x** | +0.90M | 0.00M | OK |
| `httparse` | 100.40M | 102.02M (`1.0161x`) | **102.02M** | **1.0161x** | +1.62M | 0.00M | OK |
| `csv` | 521.05M | 535.45M (`1.0276x`) | **535.45M** | **1.0276x** | +14.40M | 0.00M | OK |
| **Geomean / Sum** | **2,309.76M** | **0.9931x / 2,311.97M** | **0.9806x / 2,279.12M** | **0.9867x sum** | **-30.64M** | **-32.85M** | **10/10** |

† `arrow` `-3.65M` (`143.70M -> 140.05M`) and `image` `+0.18M` came from `ba6823e3` (`PLIRON_EXIT_OFFPARAM` landed between `dc318fd0` and `f8d3aaf5`; verified `arrow` with `PLIRON_EXIT_OFFPARAM=0` returns `143.70M`). The `memcpyopt` fix itself moves `zstd` `-29.36M` (`1.0397x -> 0.9390x`, exact recovery to the instruction) with zero regressions across the other 9 crates.

### x86-64 (`big-vps`, exact callgrind `2x - 1x`)

Pre-refinement baseline (`f8d3aaf5`) on `zstd`: **`342,139,151`** (`1.0357x`, `+11,783,856`) -> after refinement: **`325,691,380`** (**`0.9859x`**, `-4,663,915`, **`-16,447,771` / `-4.81%` recovery**, moving x86-64 `zstd` strictly below LLVM parity).

| crate | LLVM | x86-64 after (`f8d3aaf5` + fix) | ratio | delta vs LLVM | vs `5bd030fb` board | chk |
|---|---:|---:|---:|---:|---:|:---:|
| `rayon` | 67,034,744 | **65,730,948** | **0.9806x** | -1,303,796 | 0.9835x -> 0.9806x | OK |
| `zstd` | 330,355,295 | **325,691,380** | **0.9859x** | **-4,663,915** | 1.0277x -> 1.0357x (`f8d3aaf5`) -> **0.9859x** | OK |
| `sha2` | 91,137,779 | **90,713,623** | **0.9953x** | -424,156 | 0.9955x -> 0.9953x | OK |
| `ripgrep` | 604,988,771 | **609,398,630** | **1.0073x** | +4,409,859 | 1.0294x -> 1.0073x | OK |
| `httparse` | 125,000,027 | **126,420,019** | **1.0114x** | +1,419,992 | 1.0114x -> 1.0114x | OK |
| `csv` | 483,475,268 | **497,767,223** | **1.0296x** | +14,291,955 | 1.0305x -> 1.0296x | OK |
| `blake3` | 29,077,606 | **30,107,036** | **1.0354x** | +1,029,430 | 1.0355x -> 1.0354x | OK |
| `arrow` | 195,691,488 | **207,823,893** | **1.0620x** | +12,132,405 | 1.0953x -> 1.0620x | OK |
| `tokio` | 251,717,455 | **268,205,063** | **1.0655x** | +16,487,608 | 1.1436x -> 1.0655x | OK |
| `image` | 347,036,288 | **395,923,720** | **1.1409x** | +48,887,432 | 1.1771x -> 1.1409x | OK |
| **Geomean / Sum** | **2,525,514,721** | **2,617,781,535** | **1.0304x gm / 1.0365x sum** | **+92,266,814** | **1.0512x -> 1.0304x (-66.5M)** | **10/10** |

## 5. Four-quadrant `PLIRON_INLINE_DROPLIM=64` vs `256` measurement

Measured at `f8d3aaf5` + refined `memcpyopt` (exact callgrind `2x - 1x`, all checksums OK; delta = `DROPLIM=256 - DROPLIM=64`, negative favors `256`):

| platform | crate | `DROPLIM=64` | `DROPLIM=256` (default) | delta (`256 - 64`) | winner |
|---|---|---:|---:|---:|:---:|
| **aarch64** | `image` | 222.10M (`0.9177x`) | 225.60M (`0.9322x`) | **+3.50M (+1.58%)** | `64` |
| **aarch64** | `tokio` | 278.28M (`1.0117x`) | 275.46M (`1.0015x`) | **-2.82M (-1.01%)** | `256` |
| **x86-64** | `image` | 396.53M (`1.1426x`) | 395.92M (`1.1409x`) | **-0.61M (-0.15%)** | `256` |
| **x86-64** | `tokio` | 273.01M (`1.0846x`) | 268.21M (`1.0655x`) | **-4.81M (-1.76%)** | `256` |
| aarch64 (ctrl) | `zstd` | 273.90M (`0.9390x`) | 273.90M (`0.9390x`) | 0.00M (0.00%) | tie |
| aarch64 (ctrl) | `csv` | 534.98M (`1.0267x`) | 535.45M (`1.0276x`) | +0.47M (+0.09%) | `64` |
| x86-64 (ctrl) | `zstd` | 325.70M (`0.9859x`) | 325.69M (`0.9859x`) | -0.00M (-0.00%) | tie |
| x86-64 (ctrl) | `csv` | 497.97M (`1.0300x`) | 497.77M (`1.0296x`) | -0.20M (-0.04%) | `256` |

**Owner-decision takeaway**: `DROPLIM=256` wins **3 of 4 primary quadrants** (both `tokio` `-4.81M` and `image` `-0.61M` on x86-64, plus `tokio` `-2.82M` on aarch64, `-5.62M` net across the four x86-64 crates with zero x86-64 regressions). The sole cost is aarch64 `image` (`+3.50M`, still `0.9322x` strictly below LLVM). Keeping `PLIRON_INLINE_DROPLIM=256` default-on is clearly net-positive cross-platform.
