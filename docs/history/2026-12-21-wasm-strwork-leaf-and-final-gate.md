# Wasm `strwork`: `PLIRON_INLINE_WASM_LEAF` (default-off) and final gate

Date: 2026-12-21
Task: `task_1288c0a8bdff`

## 1. Premise correction: none of the three `strwork` helpers are loop-free

Inspecting the wasm2wat output of `bench/wasm` (`base_head.wasm` at `70e9a5f1`):

| Callee | pliron WAT | Loops | Outgoing calls | `n` | `nwarm` | Distinct callers | Rejected by |
|---|---:|---:|---|---:|---:|---:|---|
| `dragon::div_2pow10` | 445 lines | 3 | 2 cold panic | 188 | 0 | 1 | `WASM_COLD=160` |
| `Big32x40::add` | 318 lines | 2 | 2 cold panic | 299 | 0 | 2 | `WASM_COLD=160` |
| `Big32x40::mul_pow2` | 689 lines | 8 | 4 cold panic | 159 | 0 | 3 | `LOOPY=100` (x10) |

What all three actually share is **`ci.nwarm == 0`** (only cold/noreturn panic
callees) and a small distinct-caller count (`1..=3`), vs
`dlmalloc::insert_large_chunk` (5 callers) and `dlmalloc::unlink_large_chunk`
(6 callers).

## 2. Default-off `PLIRON_INLINE_WASM_LEAF` (`pliron-ir-opt/src/inline.rs`)

When `small && hot > 1` (wasm `-O` only; native and `-Os`/`-Oz` unchanged),
`PLIRON_INLINE_WASM_LEAF=1` raises `cold` from `limit.min(160)` to
`limit.min(max)` and exempts the callee from `loopy` when `wasm_leaf_ok(...)`
holds:

- `ci.nwarm == 0` (zero warm calls),
- `ci.n <= PLIRON_INLINE_WASM_LEAF_MAX` (default `320`), and
- `adj.caller_fns(cs) <= PLIRON_INLINE_WASM_LEAF_CALLERS` (default `3`; `0` = unbounded).

Helper: `wasm_leaf_ok`; unit test:
`coldkeep_tests::wasm_leaf_waiver_checks_warm_size_and_callers`.

Kept **default-off** (not flipped in `DEFAULT_ON`): `~/code/dsa/pliron-bench`
and `harness/gate.py --only wasm` have not yet been run with
`PLIRON_INLINE_WASM_LEAF=1`.

## 3. Measurements (release dylib at `70e9a5f1` + `inline.rs`)

### Wasm `bench/wasm` (16 kernels, LLVM `98,561 B`)

| Variant | File size | `strwork` (`--layouts=3`) | `strwork` (`--perturb=4`) | `sieve` (`--layouts=3`) | `sieve` (`--perturb=4`) | 16-kernel geomean |
|---|---:|---:|---:|---:|---:|---:|
| `base_head` | `107,865 B` | `+11.8% [10.5..12.9%]` | `+16.3% [12.3..16.8%]` (`13.773ms`) | `-5.7% [-5.8..-5.5%]` | `-6.0% [-7.1..-5.7%]` | `0.913` |
| `PLIRON_INLINE_WASM_LEAF=1` (no caller cap) | `114,217 B` (`+6,352 B`) | `+5.2% [3.3..5.6%]` | `+6.4% [4.3..7.1%]` (`12.853ms`) | `-5.6% [-5.6..+1.6%]` | `-6.1% [-6.6..-5.6%]` | `0.910` |
| `PLIRON_INLINE_WASM_LEAF=1`, `MAX=200` (no caller cap) | `115,508 B` (`+7,643 B`) | `+6.7% [6.1..6.9%]` | — | `-5.8% [-6.1..-5.6%]` | — | — |
| `PLIRON_INLINE_WASM_LEAF=1`, `CALLERS=3` (default) | **`110,701 B` (`+2,836 B`)** | **`+6.5% [5.7..8.3%]`** | **`+9.9% [5.9..11.8%]` (`12.880ms`)** | **`-5.3% [-5.7..-5.1%]`** | — | **`0.911`** |

Per-function code diff (`base_head` -> `CALLERS=3`): `83,655 B (168 fns) ->
87,031 B (161 fns)` (`+3,376 B`), down from `91,396 B` (`+7,741 B`) without
the caller cap (which duplicated `dlmalloc::{insert,unlink}_large_chunk` into
`malloc`, `prepend_alloc`, `dispose_chunk`, `free`, `add_segment`, and
`realloc`). `sieve` code was byte-identical across variants.

`base_head` confirms `PLIRON_PUNROLL_BASEINV` (flipped on in `70e9a5f1`):
`contains_rng` is `+0.3% [0.3..0.7%]` (`3.492ms` vs LLVM `3.479ms`), 16-kernel
geomean `0.913..0.916`.

### `regex-syntax` wasm (`-O -Ccodegen-units=1 --emit=obj`)

| Variant | obj size | code section | compile wall |
|---|---:|---:|---:|
| `base` | `465,187 B` | `239,140 B` | `1.78s` |
| `PLIRON_INLINE_WASM_LEAF=1` (no caller cap) | `456,223 B` | `238,146 B` | `1.40s` |
| `PLIRON_INLINE_WASM_LEAF=1`, `CALLERS=3` | **`459,384 B`** (`-5,803 B`) | **`238,480 B`** (`-660 B`) | **`1.21s`** |

## 4. Final gate and corpus confirmation

Ran `python3 harness/gate.py` on `70e9a5f1` + `pliron-ir-opt/src/inline.rs`
(`PLIRON_INLINE_WASM_LEAF` default-off):

- **`gate: passed — 162 jobs in 809.5s`**
  - `unit`: ok (`208.2s`, includes `wasm_leaf_waiver_checks_warm_size_and_callers`)
  - `unit:waffle`: ok (`0.5s`)
  - `wasm_smoke`: ok (`2.7s`); `optin:wasm_smoke`: ok (`1.3s`)
  - `debuginfo`: ok (`724.1s`)
  - `fuzzreg`: ok (`20.2s`); `rafuzz`: ok (`39.2s`)
  - `corpus:smoke`: `4,155` fns in `10.25s` — `3,802 ok`, `353 inconclusive`, 0 mismatch/panic (`PLIRON_VERIFY=full --check`)
  - `corpus:std`: `4,075` fns in `9.01s` — `3,632 ok`, `443 inconclusive`, 0 mismatch/panic (`PLIRON_VERIFY=full --check`)
  - All `test.sh`, `poison:*`, and `optin:*` stanzas: ok.

Note: `target/corpus/` contains `smoke` and `std` (no `clcg` corpus present
locally). `origin/main` advanced by two docs-only commits (`adfbaf76`,
`2c407582`) during the gate run.

## 5. Follow-up to flip `PLIRON_INLINE_WASM_LEAF`

Before adding `PLIRON_INLINE_WASM_LEAF` to `DEFAULT_ON`: run
`~/code/dsa/pliron-bench` (size + workloads) and `harness/gate.py --only wasm`
with `PLIRON_INLINE_WASM_LEAF=1`. Separately, `Big32x40::mul_pow2` remains
689 lines / 8 loops vs LLVM's 298 lines / 2 loops.
