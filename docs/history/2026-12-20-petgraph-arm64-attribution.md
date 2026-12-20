# `petgraph_alloc` ARM64 attribution (`b4dae1e8`, `2026-12-20`)

Follow-up to [`2026-12-19-petgraph-residuals.md`](2026-12-19-petgraph-residuals.md)
(after `PLIRON_WIDE128_NARROW`, `PLIRON_XCGU_LEAF=256`,
`PLIRON_RETEST_TRICHOTOMY`, and ARM64 `PLIRON_EGSAFE_LIVE` all landed).
Measured on macOS ARM64 (`b4dae1e8`, 5 interleaved rounds, exact checksum
`9618738`):

- `petgraph_alloc`: `10.04 ms` vs `11.24 ms` (**`1.120x` wall / `1.192x` ins /
  `1.085x` cyc**; single-run `75,598,031` vs `89,429,505` insns, **`+13.83M`**;
  `32,984,198` vs `34,842,429` cyc, **`+1.86M`**).

## 1. Per-function `samply` breakdown (150× repeat loop in `/tmp/pgprof`)

`llvm`: `1,437` samples (`1,437 ms`); `pliron`: `1,617` samples (`1,617 ms`,
`1.125x`). Over 92% of both binaries lives in 4 functions:

| Function | LLVM samples (%) | pliron samples (%) | Δ samples | Share of `+180` ms gap |
|---|---:|---:|---:|---:|
| `dijkstra::with_dynamic_goal` | `779` (`54.2%`) | `863` (`53.4%`) | **`+84`** (`+10.8%`) | `46.7%` |
| `with_dfs` / `toposort_closure` | `333` (`23.2%`) | `397` (`24.6%`) | **`+64`** (`+19.2%`) | `35.6%` |
| `bench_petgraph` (in `main` on LLVM) | `123` (`8.6%`) | `172` (`10.6%`) | **`+49`** (`+39.8%`) | `27.2%` |
| `RawTable::reserve_rehash` | `65` (`4.5%`) | `62` (`3.8%`) | `−3` (`−4.6%`) | `0%` (parity) |
| **Total (4 functions)** | `1,300` (`90.5%`) | `1,494` (`92.4%`) | **`+194`** | `~100%` |

*(Static code sizes: `with_dynamic_goal` `621` vs `480` insns, `toposort_closure`
`538` vs `with_dfs` `359` + `Dfs::next` `100` = `459` insns, `bench_petgraph`
`387` insns. `RawTable::reserve_rehash` and `foldhash` `eor; umulh; mul; eor`
are already at parity.)*

## 2. Exact instruction-level gap classification

### A. `FixedBitSet` bit test: `lsl #1 + and + cbz/cbnz` vs LLVM's `lsr + tbz/tbnz`
- `dijkstra` (`0x55f88–0x55f94`): `lsl x17, x5, x27; and x17, x17, x15; cbz x17, ...`
  vs LLVM `0x32340–0x32344`: `lsr x13, x13, x19; tbnz w13, #0, ...`.
- `toposort` (`0x56d04–0x56d10`): `lsl x14, x30, x24; and x13, x14, x13; cbnz x13, ...`
  vs LLVM `0x445a0–0x445a4`: `lsr x8, x8, x20; tbnz w8, #0, ...`.
- Costs `+1` instruction on every `FixedBitSet` check **and** pins a register
  (`x5`/`x30 = 1`) across the loop.
- **CLIF shape** (`block573`): `ishl.i64 1, v1234; band v1236, v1237; icmp ne/eq ..., 0; brif`.
- **Clean general fix (candidate #1)**: `PLIRON_TBZ_SHL1=1` in
  `vendor/cranelift-codegen/src/isa/aarch64/lower.isle` (`(lsr x, b)` + `tbz`/`tbnz #0`;
  bit-identical for all `b` because both `ishl` and `lsr` mask shift counts
  identically on `i32`/`i64`).

### B. Loop-invariant `v3436 * 8` (`v4075`/`v4077`) passed as a `block33` param (`89` smp, **5.5%!**)
- In `dijkstra`'s hottest PC (`0x55f90–0x55f9c`):
  - `0x55f90: lsl x15, x24, #3`
  - `0x55f98: ldur x28, [sp, #0xc8]` (**`89` samples — #3 PC in binary!**)
  - `0x55f9c: stur x15, [sp, #0xc8]`
- In CLIF (`block33(v4410, v4411, v4412)`): `v4075 = imul.i64 v3436, 8` and
  `v4077 = imul.i64 v3436, 8` are two identical copies of the same loop-invariant
  expression in different predecessor blocks (`block573` and `block65`), preventing
  `invparam` from removing `v4412`.

### C. Redundant `uextend.i64` (`mov w, w`) of `uload32` results (`128` + `23` smp)
- `toposort 0x56c80`: `mov w5, w23` (**`128` samples — #1 PC in binary!**)
  zero-extends `w23` produced by `ldur w23, [x2]` at `0x56c90`.
- `toposort 0x56cec`: `mov w10, w24` zero-extends `w24` from `ldur w24, [x2, #0xc]`.
- `dijkstra 0x55f50`: `mov w10, w19` (`23` samples) zero-extends `w19` from
  `ldur w19, [x13]` at `0x55f64`.
- On AArch64, `ldr w`/`ldur w` always zero-extends into the 64-bit register.

### D. Edge-loop spill reloads, unconditional jumps, and block layout
- `toposort`: **`20` insns/visited-edge vs LLVM's `14` (`+43%`)** — reloads
  `[sp, #0x80]` (`9` smp) and `[sp, #0xb0]` (`14` smp) before exiting branches
  (dead on the hot visited edge), and jumps over the `0x56cac` `Incoming` block
  (`0x56ca8: b 0x56ce8`).
- `dijkstra`:
  - `0x55ff0`: `stur x2, [sp, #0xe0]` inside the `hashbrown` probe loop (`16` smp).
  - `0x55ff8`: `b 0x56030` jumps over a single `nop` (`60` smp, `3.7%`).
  - `0x55d78`: `b 0x55d84` jumps over a 2-insn cold block after `sift_down` (`72` smp, `4.5%`).
  - `0x55d48–0x55d54` (`sift_down`): un-shared `lsl` before `ldr w` (vs LLVM's
    `add x11, x8, x12, lsl #3; ldr w15, [x11]; ldr w11, [x11, #8]` + `cinc`).
  - `visited.ptr`/`visited.len` reloaded from `[sp, #0x50]`/`[sp, #0x60]` every
    edge (vs LLVM keeping them in `x9`/`x10`).

### E. `bench_petgraph` graph construction (`172` vs `123` smp, **`+39.8%`**)
- Re-materialized `mul` constants inside loops (`#12`, `#20`, `#100`, `#400`)
  plus `mov w15, w30; mov w0, w6; mul x0, x15, x0` in `% 100`.
- `IndexTwice` discriminant `x7` (`mov x7, xzr; b; cbz x7; cmp x7, #1; b.ne`).
- Redundant reload of `[sp, #0x70]` in `add_node` (`ldur w21, [sp, #0x70]` then
  `ldur x24, [sp, #0x70]`).

## 3. Ranked next fixes

1. **`PLIRON_TBZ_SHL1=1`** (default-off AArch64 ISLE rule in `lower.isle` +
   `lower/isle.rs`): folds `(icmp eq/ne (band x, (ishl 1, b)), 0)` →
   `(tbz/tbnz (lsr x, b), #0)`, cutting 1 insn + 1 GPR on every `FixedBitSet`
   test in `dijkstra`/`toposort` (and every dynamic bit test).
2. **`indvars::edge_value` unchanged-`iv` backedge (`PLIRON_INDUCT_SELF_EDGE=1`)**:
   inspection of `dijkstra.clif` showed the root cause was NOT `invparam`:
   when a backedge passed `iv` (`v3436`) unchanged (`step == 0`), `step_form`
   returned `None`, so `edge_value` fell through to `emit_lin` and emitted
   `v4035 = imul.i64 v3436, 8` inside `block573`. A second `indvars` round
   (`indvars2`) then saw `v4035` in the loop body and duplicated `v4029` into a
   second shadow param `v4069` (emitting `v4075 = imul.i64 v3436, 8` +
   `ldur/stur [sp, #0xc8]`). Returning `np` on backedges where `arg == iv`
   eliminates both the in-loop multiply and the shadow param cascade.
3. **AArch64 `uextend.i64` of loop-carried `uload32`**: eliminate `mov w5, w23`
   (`toposort 0x56c80`, `128` samples) and `mov w10, w19` (`dijkstra 0x55f50`).
4. **Block placement** (`55ff8` jump over `nop`, `55d78`, `56ca8`) and
   `sift_down` shared-base `ldr w` + `cinc`.

## 4. Implemented default-off fixes and results

All three fixes landed default-off per Rule 2 (each with a standalone
regression test in `pliron-clif-opt/tests/`):

- **`PLIRON_TBZ_SHL1=1`** (`vendor/cranelift-codegen/src/isa/aarch64/{lower.isle,lower/isle.rs}`,
  test `pliron-clif-opt/tests/tbz_shl1.rs`): single-direct-use guard
  (`value_single_direct_use`) plus `BandShl1` pure matcher + impure `do_shift`
  emitter lowering `brif ((x & (1 << b)) ==/!= 0)` on `i32`/`i64` to
  `lsr x, b; tbz/tbnz #0`.
- **`PLIRON_INDUCT_SELF_EDGE=1`** (`pliron-clif-opt/src/indvars.rs`,
  test `pliron-clif-opt/tests/induct_self_edge.rs`): in `edge_value`, when
  `resolve_aliases(arg) == iv` and `e.inst` is inside the loop `body`, return
  `np` directly instead of calling `emit_lin`.
- **`PLIRON_UEXT32_CLEAN=1`** (`vendor/cranelift-codegen/src/isa/aarch64/{lower.isle,lower/isle.rs}`,
  test `pliron-clif-opt/tests/uext32_clean.rs`): extends coinductive
  `build_clean_blockparams` to `i32` (`i32_uext_clean`, excluding `ireduce.i32`)
  and skips `mov w, w` for `uextend.i64` of clean `i32` values.

### Disassembly verification (`target/appbench-ext/pliron/release/appbench-ext`)

- **`dijkstra::with_dynamic_goal` hot edge loop**: **18 → 15 insns (−16.7%)**
  - `mov w3, w21` removed (`UEXT32_CLEAN`)
  - `stur x17, [sp, #0xf8]` removed
  - `lsl x10, x1, x19; and x8, x10, x8; cbnz x8` → `lsr x5, x5, x19; tbnz w5, #0` (`TBZ_SHL1`)
  - `lsl x13, x24, #3; mov x28, x7; mov x7, x13` and `ldur/stur [sp, #0xc8]` removed (`INDUCT_SELF_EDGE`)
  - `tbz #0` count in `with_dynamic_goal`: `2 → 4`.
- **`toposort` hot edge loop**: **20 → 18 insns (−10.0%)**
  - `mov w10, w24` before `cmp x10, x11` removed (`UEXT32_CLEAN`)
  - `lsl+and+cbnz` → `lsr+tbnz #0` (`TBZ_SHL1`)
  - `mov w30, w23` at the loop header remains (entry edge is not yet proven clean).

### Interleaved benchmark results (macOS ARM64, checksum `9618738` OK)

Back-to-back 15-round runs on the same `target/release` dylib (`backend_path.py`
keys `eeef4f78a6dbf48d` vs `ac1a5da5327ae748`):

| Config | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` |
|---|---:|---:|---:|---:|---:|
| Default (all 3 off) | `10.05` | `10.97` | `1.092x` | `1.175x` | `1.083x` |
| All 3 on (`TBZ_SHL1`, `INDUCT_SELF_EDGE`, `UEXT32_CLEAN`) | `9.99` | `10.79` | **`1.080x`** | **`1.158x`** | **`1.067x`** |

Note: `petgraph::algo::dijkstra` uses `foldhash::fast::RandomState` (seeded
per process), so small single-run jitter across binaries is expected (an
earlier 5-round baseline read `1.193x`). Over 15 interleaved rounds the
combined gain is **`−1.7%` retired instructions, `−1.6%` cycles, `−1.2%` wall**
with exact checksum parity.

5-workload `bench/appbench-ext/run.py --rounds 5 --offline` with all 3 on:

| Workload | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` | `chk` |
|---|---:|---:|---:|---:|---:|---|
| `lz4_roundtrip` | `34.12` | `36.88` | `1.081x` | `1.247x` | `1.082x` | OK |
| `fft_f64` | `37.17` | `40.36` | `1.086x` | `1.063x` | `1.077x` | OK |
| `petgraph_alloc` | `10.07` | `10.82` | `1.074x` | `1.159x` | `1.078x` | OK |
| `bigint_modpow` | `27.84` | `27.99` | `1.005x` | `1.060x` | `1.004x` | OK |
| `chacha_arx` | `40.40` | `39.89` | `0.987x` | `1.012x` | `0.987x` | OK |
| **GEOMEAN (5)** | — | — | **`1.046x`** | **`1.105x`** | **`1.045x`** | — |

### Remaining follow-ups
- Flip each knob on in separate commits after `corpus:std`/x64/wasm soak.
- Trace the entry edge keeping `mov w30, w23` in `toposort`.
- Block placement (`55ff8` jump over `nop`, `55d78`, `56ca8`) and `sift_down`
  shared-base `ldr w` + `cinc`.

## 5. Combined flip round and residual `1.147x` attribution

Flipped `PLIRON_TBZ_SHL1`, `PLIRON_INDUCT_SELF_EDGE`, and `PLIRON_UEXT32_CLEAN`
on by default (`pliron-cfg/src/lib.rs` `DEFAULT_ON`, `!= Ok("0")` in
`lower/isle.rs` and `indvars.rs`; each retains its `=0` off switch).

### 15-round `petgraph_alloc` (flipped default vs all 3 `=0`, checksum `9618738` OK)

| Config | `L_ms` | `P_ms` | `wall` | `ins` | `cyc` |
|---|---:|---:|---:|---:|---:|
| All 3 off (`=0`) | `9.94` | `10.97` | `1.104x` | `1.164x` | `1.082x` |
| **New default (all 3 on)** | `9.90` | `10.78` | **`1.089x`** | **`1.147x`** | **`1.076x`** |

5-workload `bench/appbench-ext/run.py --rounds 5 --offline` (new default):
`lz4_roundtrip 1.078x wall / 1.247x ins`, `fft_f64 1.092x / 1.063x`,
`petgraph_alloc 1.064x / 1.145x`, `bigint_modpow 1.010x / 1.063x`,
`chacha_arx 0.992x / 1.012x` (**GEOMEAN (5): `1.046x` wall / `1.103x` ins / `1.045x` cyc**, all checksums OK).
`with_dynamic_goal` static size dropped `621 → 592` insns (`−29` insns; LLVM `480`).

### Side-by-side hot loops: where the remaining `1.147x` actually lives

1. **`dijkstra::with_dynamic_goal` hot edge loop (15 vs LLVM 13 insns)**:
   LLVM (`100032314..100032344`) and pliron (`10005dfd0..10005e008`) are now
   **instruction-for-instruction identical** (both emit `mov w, #0x14` inside
   the loop) except for two stack reloads in pliron:
   `ldur x5, [sp, #0x60]` (`visited.len`) and `ldur x5, [sp, #0x50]`
   (`visited.ptr`).
2. **`dijkstra::sift_down` inner loop (15 vs LLVM 13 insns)**:
   LLVM (`1000321a4..1000321d4`) factors `add x11, x8, x12, lsl #3; ldr w15,
   [x11]; ldr w11, [x11, #8]; cmp; cinc x11, x12, hs`. Because AArch64 `ldr w`
   scaled-register addressing only supports `lsl #2` (not `lsl #3`), pliron
   (`10005ddc0..10005ddf8`) emits two `lsl #3` + `ldr w` pairs plus
   `add x7, x10, #2` and `csel` (+2 insns/sift step).
3. **`toposort` / `with_dfs` hot edge loop (18 vs LLVM 14 insns, +28.6%)**:
   pliron (`10005ec5c..10005ece8`) vs LLVM `with_dfs` (`100042814..10004284c`):
   - `10005ec5c: mov w15, w23` still present (entry edge not yet proven clean
     by `i32_uext_clean`).
   - `10005ec78: ldur x8, [sp, #0x80]` reloaded before the cold cycle exit.
   - `10005ec80: mov x2, x26; b 0x10005eccc` jumps over the `Incoming` block.
   Static size: `toposort` `536` insns (inlined `Dfs::next`) vs LLVM `359 + 100 = 459`.
4. **`bench_petgraph` graph construction (`10.6%` of runtime, `+39.8%`)**:
   `add_node` (`10005f5e0..10005f5ec`) reloads the same slot twice
   (`ldur w21, [sp, #0x70]` then `ldur x24, [sp, #0x70]`), plus un-hoisted
   `mul` constants in `add_edge`.

### Placement verdict on `55ff8` / `55d78` / `56ca8`

- **`55ff8` / `55d78` (`10005dc88: b +8` over `nop`, `10005ddb0: b +16` over 3
  `nop`s)**: these are `PLIRON_LOOPALIGN` 16-byte loop-header alignment pads,
  not `PLACE_PIN`/`PLACE_ROT` bugs.
- **`56ca8` (`toposort` `10005ec84: b 0x10005eccc` over `Incoming`)**: real
  static-placement interaction with **`PLIRON_PLACE_MERGE`**
  (`vendor/cranelift-codegen/src/machinst/placement.rs:1074`). Both `Outgoing`
  and `Incoming` fall into the same `visited`-check merge block; because
  `Incoming` contains a small `cmn w20, #-1; b.ne` skip loop, static
  `loops[l].factor` scores `Incoming` hotter than `Outgoing`, so `PLACE_MERGE`
  swaps `Incoming` into the fallthrough slot and forces every `Outgoing` edge
  to take an unconditional `b` over it. PGO (`PLACE_PIN`/`PLACE_ROT`) already
  fixes this directly with measured counts; static `PLACE_MERGE` would need a
  loop-free/entry-direction tie-break rather than hand-rolled rotation.

### Verification

- Local macOS ARM64 `harness/gate.py`: passed **161/161 jobs in 840.3s**
  (`corpus:smoke`, `corpus:std`, `fuzzreg`, `rafuzz`, `unit`, `debuginfo`,
  all stanzas including `wasm_smoke`).
- Linux x86-64 `harness/gate.py` (`big-vps`, on `be3445d4` + flip diff):
  passed **161/161 jobs in 830.0s** (`corpus:std` 4,798 ok / 0 new failures,
  `fuzzreg`, `rafuzz`, `unit`, all stanzas including `wasm_smoke`).
- Heldout 8-app byte-watch: not run locally (`are-we-fast-yet` sibling checkout
  absent on this host and on `big-vps`); `appbench-ext` 5-workload checksums
  all OK on macOS ARM64 and `petgraph_alloc` checksum OK on x64 (`1.098x` wall,
  no `perf` in default PATH on `big-vps`).

### Bottom line

`dijkstra`'s hot edge loop is essentially at parity with LLVM (15 vs 13 insns,
only 2 `visited` reloads apart), and `reserve_rehash`/`foldhash`/`malloc` are
already at parity. The remaining `1.147x` lives mainly in `toposort` (+4
insns/edge from `mov w15, w23`, `ldur x8`, and `PLACE_MERGE` favoring the
looping `Incoming` block), `dijkstra`'s 2 `visited` reloads + `sift_down`'s
2 unshared `lsl #3` pairs, and `bench_petgraph`'s `add_node`/`add_edge` churn.
