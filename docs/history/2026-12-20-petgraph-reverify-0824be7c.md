# `petgraph_alloc` re-verification at `0824be7c` (`2026-12-20`)

Follow-up to [`2026-12-20-petgraph-arm64-attribution.md`](2026-12-20-petgraph-arm64-attribution.md)
Section 5. Re-measured on macOS ARM64 at `0824be7c` (post `PLIRON_PLACE_OPT`,
`PLIRON_IVSCALE`, and `PLIRON_LOCAL_STORE_DSE`).

## 1. Baseline at `0824be7c`

`bench/appbench-ext/run.py --offline --rounds 5` (macOS ARM64):

| Workload | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` |
|---|---:|---:|---:|---:|---:|
| `lz4_roundtrip` | `24.88` | `24.48` | `0.984x` | `1.145x` | `0.975x` |
| `fft_f64` | `27.48` | `29.58` | `1.076x` | `1.062x` | `1.075x` |
| `petgraph_alloc` | `7.29` | `8.16` | `1.119x` | `1.139x` | `1.064x` |
| `bigint_modpow` | `20.63` | `20.63` | `1.000x` | `1.063x` | `1.015x` |
| `chacha_arx` | `29.31` | `29.39` | `1.003x` | `1.012x` | `0.988x` |
| **GEOMEAN (5)** | — | — | **`1.035x`** | **`1.083x`** | **`1.023x`** |

15-round `petgraph_alloc` at `0824be7c`: `7.41` / `7.83 ms` (**`1.057x` wall /
`1.138x` ins / `1.063x` cyc**). `petgraph_alloc` did not collapse below
`1.05x` ins, so we stayed on `petgraph_alloc` residuals.

## 2. Status of Section 5 items at `0824be7c`

Static sizes at `0824be7c`:
- `dijkstra::with_dynamic_goal`: `608` insns (`39 stur`, `47 ldur`) vs LLVM `480` (`8 stur`, `3 ldur`).
- `toposort`: `510` insns (`36 stur`, `35 ldur`) vs LLVM `with_dfs` `359` (`4 stur`, `16 ldur`) (down from `536`).
- `bench_petgraph`: `380` insns (`22 stur`, `17 ldur`).

Item-by-item check:
- **Already fixed:**
  - `toposort` `mov w15, w23` (`ldur w27, [x30]; ldur w22, [x30, #0xc]` feeds `cmp x22, x10` directly).
  - `toposort` `ldur x8, [sp, #0x80]` before cold cycle exit.
  - `toposort` `PLACE_MERGE` jump over `Incoming` (now falls through into `stack.push` on `b.hs`).
- **At parity with LLVM (earlier misattribution):**
  - `dijkstra`'s two `visited` reloads (`[sp, #0x60]` len, `[sp, #0x50]` ptr) sit at the `pop` site, not the edge loop — LLVM also reloads both (`ldr x9, [sp, #0x48]`, `ldr x12, [sp, #0x38]`).
- **Surviving / newly identified residuals:**
  1. `toposort` `visited` scan loop: duplicate `cmp x22, x21; csel x4, x4, x22, lo` immediately after `cmp x22, x21; b.hs exit`.
  2. `bench_petgraph` `add_node` (`10005f260..10005f26c`): double `[sp, #0x70]` reload (`ldur w21, [sp, #0x70]; cmn w21, #1; b.eq panic; ldur x24, [sp, #0x70]`).
  3. `dijkstra::with_dynamic_goal` `hashbrown` probe loop (`10005dc80..10005dc98`): unconditional `stur x2, [sp, #0xe0]` inside the probe loop (`ldur x2, [sp, #0xe0]` in match exit/continuation paths; `x2` is overwritten by the inner match loop, not the probe loop itself).
  4. `toposort` edge loop (`10005e5e8`): `mov x30, #0x14` rematerialized inside the `Outgoing` loop while `x28` already holds `#0x14` (from `10005e580`, used in `Incoming` at `10005e5a8`).
  5. `dijkstra::sift_down`: 15 vs LLVM 13 insns (unshared `lsl #3` pairs + `csel`). `PLIRON_ADDRDIST=1` tested in 10r: neutral (`1.098x` wall / `1.139x` ins / `1.061x` cyc).
  6. `bench_petgraph` `add_edge`: un-hoisted loop constants (`#0xc`, `#0x14`, `#0x64`, `#0x190`, `0x51eb851f`) and `mov x7, xzr; cbz x7` (`IndexTwice` discriminant).

## 3. Fixes implemented (`0474c604`, default-off first)

1. **`PLIRON_EDGESEL_CMP`** (`pliron-clif-opt/src/edgesel.rs`, test `tests/edgesel_cmp.rs`):
   walks up to 4 single-predecessor `brif` hops collecting canonicalized scalar
   `IntCC` facts and folds implied `select` / `brif` ops inside the existing
   `edgesel` step (no new pipeline step, no extra CFG build).
2. **`PLIRON_WIDEN_LOAD_PAIR`** (`pliron-clif-opt/src/loadfwd.rs`, pipeline step
   `widenpair`, test `tests/widen_load_pair.rs`): widens a plain `notrap`
   little-endian `load.i32` / `uload32` followed by a plain `notrap`
   little-endian `load.i64` at the exact same address into one `load.i64` +
   `ireduce.i32` (same block, or sole-predecessor `brif` target on an in-bounds
   `stack_addr`).

### Static disassembly impact (`appbench-ext`, macOS ARM64)

- **`PLIRON_EDGESEL_CMP=1`**: **16 functions changed, net `-50` non-nop static insns (`-512 B` padded)**:
  - `BigInt::sub` (2 impls): `-10` and `-6` non-nop insns
  - `GoodThomasAlgorithm::reindex_output`: `-8` non-nop insns
  - `biguint_shl2`: `-8` non-nop insns
  - `bench_lz4`: `-6` non-nop insns
  - `BigInt::add`: `-5` non-nop insns
  - `div_three_halves_by_two`: `-4` non-nop insns
  - `BigUint::cmp`: `-3` non-nop insns (`b -1`, `cmp -1`, `csel -1`; `nop -11`)
  - `compress_into_sink_with_dict`: `-2` non-nop insns
  - `sub_sign`: `-2` non-nop insns
  - `toposort`: eliminated `cmp x22, x21; csel x4, x4, x22, lo` in `visited` scan loop (regalloc shifted `ldur +1`, `stur +1`, `mov +2`, `b +1`, net `+3` static insns).
- **`PLIRON_WIDEN_LOAD_PAIR=1`**: **1 function changed, net `-1` non-nop static insn (`0 B` padded)**:
  - `bench_petgraph`: removed `ldur x24, [sp, #0x70]` in `add_node` (`ldur -1`, `nop +1`).

### Direct 20-round interleaved A/B (macOS ARM64, no LLVM contention)

| Workload | `def` (ms / ins / cyc) | `PLIRON_EDGESEL_CMP=1` | `PLIRON_WIDEN_LOAD_PAIR=1` |
|---|---|---|---|
| `petgraph_alloc` | `8.09 / 85.29M / 36.27M` | `0.9850x / 0.9995x (-39k) / 0.9961x (-143k)` | `0.9783x / 1.0003x (+25k) / 0.9913x (-314k)` |
| `lz4_roundtrip` | `25.22 / 548.01M / 96.25M` | `0.9943x / 1.0003x / 1.0018x` | `1.0058x / 1.0003x / 1.0007x` |
| `fft_f64` | `29.85 / 568.16M / 114.23M` | `1.0415x / 1.0000x / 1.0012x` (wall jitter) | `1.0072x / 0.9998x / 0.9992x` |
| `bigint_modpow` | `20.71 / 536.73M / 81.34M` | `1.0025x / 1.0000x (-23k) / 1.0017x` | `0.9973x / 0.9996x / 0.9996x` |
| `chacha_arx` | `28.90 / 441.54M / 110.68M` | `0.9985x / 1.0001x / 1.0019x` | `1.0013x / 1.0002x / 1.0008x` |

### `big-vps` `std` corpus replay (`PLIRON_VERIFY=full`, 5,427 fns)

- Default: `4,798 ok, 629 inconclusive, 0 bad, 0 panic` (`36.65s`).
- `PLIRON_EDGESEL_CMP=1`: `4,798 ok, 629 inconclusive, 0 bad, 0 panic` (`29.08s`).
- `PLIRON_WIDEN_LOAD_PAIR=1`: `4,798 ok, 629 inconclusive, 0 bad, 0 panic` (`32.27s`).

*(Note: `are-we-fast-yet` held-out checkout is absent on this host.)*

## 4. Verdicts

- **`PLIRON_EDGESEL_CMP` → FLIPPED `DEFAULT_ON`** (`=0` off switch retained):
  real general win across `appbench-ext` (`-50` non-nop insns / `-512 B` across
  16 functions), zero extra pipeline step or CFG build, neutral-to-positive
  in 20r interleaved A/B, and clean `std` corpus replay.
- **`PLIRON_WIDEN_LOAD_PAIR` → KEEP DEFAULT-OFF** (opt-in `=1`): hits only
  1 site across `appbench-ext` (`bench_petgraph`, `-1` non-nop insn, `0 B`
  padded) while adding a separate pipeline step with its own CFG build.

## 5. Next highest-value `petgraph_alloc` item

`dijkstra::with_dynamic_goal` `hashbrown` probe loop `stur x2, [sp, #0xe0]`
(`10005dc90`): sinking the spill out of the probe loop onto the match-exit
path (or keeping `x2` callee-saved across the inner match loop) avoids an
unconditional store on every probe step.
