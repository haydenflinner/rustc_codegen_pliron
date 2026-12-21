# `lz4_roundtrip` PATHWIN loop-partial gating + `demanded` `bor`/`ushr(ishl)` simplification

Date: 2026-12-21
Task: `task_61fdb8f7b6f8`

## Root cause of `lz4_roundtrip` (`1.155x` -> `1.127x`)

`lz4_flex::block::decompress_safe::decompress` had 24 copies forwarded by
`PLIRON_MEMCPYOPT_PATHWIN`. Earlier notes assumed those were `sret` returns; in
fact they are local 24-byte `Result<usize, DecompressError>` temporaries
(`v3083`, `v22080`, `v22353`, `v22544`, `v22730`, ...).

Each forwarded `Err` write stores only the 8-byte discriminant into the 24-byte
slot without overwriting bytes `[8..24]`. That forces `sroa` to preserve the
previous iteration's unwritten bytes as loop-carried phis across the hot
decompression loop:

- `PATHWIN=0`: `block63` has 2 loop-header params, `sub sp, #0xc0`, 15 distinct
  stack offsets, 772 pre-panic hot lines, `decompress` = `3,504 B`, `1.117x`
  LLVM instructions.
- `PATHWIN=1`: `block885` (created by `invparam`) has 15 loop-header params (13
  dead-payload `Err` values feeding `block9(tag, payload)`), `sub sp, #0x130`
  (`+112 B`), 7 loop-invariant spills in the prologue, 27 distinct stack
  offsets, 875 pre-panic hot lines (`mov` 81 -> 141, `ldur` 20 -> 61,
  `stur` 26 -> 40, `stp` 20 -> 32), `decompress` = `3,872 B`, `1.151..1.155x`
  LLVM instructions.

## Two clean fixes (default-off first, then flipped)

### 1. `PLIRON_MEMCPYOPT_PW_LOOP` (`pliron-ir-opt/src/memcpyopt.rs`)

Replaces the 4-way probe `PLIRON_MEMCPYOPT_PW_MODE` (`=1..4`). Under
`PLIRON_MEMCPYOPT_PW_LOOP=1`, `PATHWIN` stays enabled for:
- `sret` destinations (`sret_args.contains(&dbase)` — preserves `dsa`
  `step_one`),
- full-coverage writers (`writers_cover(&writers, n)` — union of writer
  ranges covers `[0, n)`, preserving field-by-field struct inits such as
  `cond_copy_in_loop_hidden_*` while blocking partial `Err` writes), and
- partial non-`sret` writes whose writers and copy are all at loop depth 0.

`Dom::loop_depths` is cached lazily once per function inside
`memcpyopt_fn` (`loops: &mut Option<FxHashMap<Ptr<BasicBlock>, u32>>`).
Regression unit test: `memcpyopt::memset_fwd_tests::pw_loop_gates_partial_non_sret_in_loop`.

Probe results for `PW_MODE` (`=4` == `PW_LOOP`):
- `appbench-ext` `lz4_roundtrip`: `1.151..1.155x` -> `1.123..1.127x`
  (`decompress` `3,872 B -> 3,616 B`, `-256 B`).
- `ctime-v3` exact `__text` bytes across 14 crates (`base = 4,238,851 B`):
  - `PATHWIN=0`: `+15,868 B`.
  - `PW_MODE=1..3` (byte-identical): `+5,199 B` (67% of `PATHWIN` kept).
  - `PW_MODE=4` (`PW_LOOP`): `+3,132 B` (**80.3%** of `PATHWIN` kept;
    `regex-wasm +46 B`, `syn +448 B`).
- `STK` (`regex-syntax`): `46,560 B (0.966x)` -> `46,688 B (0.969x)` (`+128 B`).
- `heldout` 8/8 (`PW_MODE=4`, `--no-exact --copies 4 --rounds 5`): 8/8
  placement on both cycles and instructions (0 real losses).
- `kernels` 19/19 (`PW_MODE=4`, `--copies 2`): 18/19 clean; only
  `varint_postcard` regressed (`+2.741%` ins, `+2.60%` cyc — same `+2.37..2.76%`
  shift appeared identically under `PATHWIN=0`, `PW_MODE=1`, and `PW_MODE=4`).

### 2. `PLIRON_DEMANDED_BOR` (`pliron-clif-opt/src/demanded.rs`)

Disassembling `sum_postcard` showed `pw_loop` (and `PATHWIN=0`, `PW_MODE=1`)
emitted an extra `uxth` + `extr` + `lsr #32` every loop iteration from:

```
v7071 = ushr.i64 v6651, 32    ; bits [32..64) known zero
v1737 = uextend.i64 v7075     ; bits [16..64) known zero
v1739 = ishl v1737, 32        ; bits [0..32) and [48..64) known zero
v1742 = bor v7071, v1739
v1842 = ushr v1742, 32        ; == v1737
```

`drop_masks` previously handled only `(x, iconst)` masks. Under
`PLIRON_DEMANDED_BOR=1`, a bounded (`depth = 4`) `known_zero` helper lets
`drop_masks`:
- drop a `bor`/`bxor` arm whose unknown bits have zero overlap with the
  result's demanded bits, and
- collapse `ushr(ishl(y, k), k)` (looking through one `bor` whose other arm is
  zero in the shifted-in range `[k..w)`) to `y` when `y`'s top `k` bits are
  provably zero.

Unit tests in `demanded::bor_tests` (verified with `diffcheck`, 256 trials):
`ushr_bor_ishl_collapses_sum_postcard`, `ushr_bor_ishl_i32_k8`,
`ushr_bor_ishl_i32_k8_preserves_overlapping_arm`, and
`ushr_ishl_keeps_mask_when_top_unknown`.

## Verification with both on (`PLIRON_MEMCPYOPT_PW_LOOP=1 PLIRON_DEMANDED_BOR=1`)

- **`varint_postcard` (`placement.py kernels --copies 2`)**:
  - `base`: `14,523,309` ins/op
  - `pw_loop` alone: `+2.759%` ins REAL loss (`+2.00%` cyc)
  - `dbor` alone: **`-5.395%`** ins REAL win (`-1.09%` cyc)
  - `both`: **`-5.250%`** ins REAL win, **`-2.28%`** cyc REAL win
  - `sum_postcard` shrinks from 298 lines (`base`) / 301 lines (`pw_loop`) to
    293 lines (identical asm for `dbor` and `both`), eliminating the dead
    `orr w9, w30, w4, lsl #16` and `x11` upper-32 pack too.
- **`appbench-ext` `lz4_roundtrip` (`--rounds 5`)**:
  - `base`: `1.155x` ins, `0.983x` wall, `0.999x` cyc
  - `dbor`: `1.155x` ins, `1.016x` wall, `1.005x` cyc
  - `pw_loop`: **`1.127x`** ins, `0.995x` wall, `0.995x` cyc
  - `both`: **`1.127x`** ins, `1.007x` wall, `1.003x` cyc (`decompress` = `3,616 B`)
  - (Note: an earlier 1-round `appbench-ext` run showed a single-sample wall
    blip of `41.9..42.5 ms` on `dbor`/`both` that did not reproduce at
    `--rounds 5` or in 3 consecutive standalone runs `539.1..539.5M` ins,
    `23.9..24.5 ms`.)
- **Corpus replay (`PLIRON_DEMANDED_BOR=1 PLIRON_VERIFY=full --check`)**:
  - `smoke`: 4,155 fns — `3,802 ok`, `353 inconclusive`, 0 mismatch/panic (2.71 s).
  - `std`: 4,075 fns — `3,632 ok`, `443 inconclusive`, 0 mismatch/panic (2.25 s).
- **`heldout` 8/8 (`placement.py --no-exact --copies 4 --rounds 5`, load 11.5–15.2)**:
  - Instructions: **8/8 placement (0 real losses)**, mean `-0.137%`
    (`blake3-scalar +0.153%`, `blind-sig +0.160%`, `pulldown-cmark -0.047%`,
    `regex +0.226%`, `rust-compression -0.007%`, `rust-html-rewriter -1.545%`,
    `rust-json +0.052%`, `rust-protobuf -0.090%`).
  - Cycles: 3 REAL wins (`rust-json -10.55%`, `rust-compression -9.46%`,
    `regex -6.05%`), 4 placement, 1 REAL loss (`blake3-scalar +2.21%`;
    **verified `blake3-scalar` `__TEXT,__text` is byte-identical** for both
    `base == dbor` and `base == both`, so that cycle reading was thermal/load
    drift across sequential batches).
- **`kernels` 19/19 (`placement.py --copies 2`)**:
  - Big wins: `varint_postcard -5.250%` ins / `-2.28%` cyc, `strwork -0.345%`
    ins / `-3.88%` cyc.
  - Other cycle wins: `nbody -2.93%`, `iterw -2.31%`, `chars_ascii -1.40%`,
    `hmget -0.73%`, `eqbug -0.14%`.
  - Small instruction ripples (`<= +0.110%`): `chars_alpha +0.002%`,
    `contains_rng +0.005%`, `matmul +0.010%`, `sortw +0.027%` (`+2.12%` cyc),
    `sieve +0.110%` (cyc placement).

## Separate bugs noted in `demanded.rs` (not changed here)

Discovered during the earlier `lz4` prototype (reverted):
1. `demanded.rs:147`: `Solver::transfer` calls `func.dfg.inst_args(i)` instead
   of `func.dfg.inst_fixed_args(i)` on branches (unlike line 968), forcing
   block-argument operands to `u64::MAX`.
2. `demanded.rs:576-582`: `drop_masks` checks `d & !c == 0` for `Band` but
   misses `d == 0 || (opcode == Band && d & c == 0)` -> `iconst 0`.
