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

## 5. `dsa-bench` + `tests/wasm/run.sh` verification and `DEFAULT_ON` flip (`task_4dde7da7cc75`)

### Setup note

`~/code/dsa` had submodule skew (`host/eval/Cargo.toml` requests `mimas-jit`
feature `async-compile`, absent in `~/code/dsa/mimas` at `f7afac0` but present
in `remotes/fork/master` via `f5c9247`), and `pliron-bench/build.sh` pins
`nightly-2026-10-22`. Without touching `~/code/dsa`, we created `/tmp/dsa-clean`
(symlinks to untouched `~/code/dsa` dirs, `mimas` archived from
`remotes/fork/master` `66fad7b2`, isolated `Cargo.lock` copy) and used a
`/tmp/dsa-cargo-1219.sh` wrapper mapping `+nightly-2026-10-22` to
`+nightly-2026-12-19` and dropping `--locked`.

### `tests/wasm/run.sh` (`PLIRON_INLINE_WASM_LEAF=1`, release dylib at `2153cee0`)

All 4 legs passed in **21 s** with `PLIRON_WASM_AUDIT=panic`:
`wasm OK`, `wasm std OK`, `wasi std OK`, `wasm unknown EH OK`.

### `dsa-bench` (`literate-wasm`, `--no-default-features --features eval,squish,cad`)

| Build | `cargo_secs` | `raw_wasm_bytes` | `pkg_wasm_bytes` |
|---|---:|---:|---:|
| `llvm` | `150 s` | `23,518,237 B` | `22,427,540 B` |
| `pliron` base (`2153cee0`) | `174 s` | `30,161,897 B` | `30,789,503 B` |
| `pliron` + `PLIRON_INLINE_WASM_LEAF=1` | `149 s` (warm host deps) | `30,215,707 B` (**`+0.18%`**) | `30,811,252 B` (**`+0.07%`**) |

Zero fallback crates, zero errors, and **19/19 workloads returned identical
results to LLVM** across every run.

Slot-order-controlled comparison (`bench.mjs`):

| Run | Slot 1 (`--pliron`) | Slot 2 (`--extra`) | Base geomean (19 / 18 clean) | Leaf geomean (19 / 18 clean) |
|---|---|---|---|---|
| 9 rounds (`--pliron=base --extra=leaf`) | `base` | `leaf` | `1.097` / `1.103` | `1.103` / `1.109` |
| 9 rounds (`--pliron=leaf --extra=base`, swapped) | `leaf` | `base` | `1.110` / `1.117` | **`1.097` / `1.102`** |
| 12 rounds (8 mover workloads, `base` then `leaf`) | `base` | `leaf` | `1.117` | **`1.112`** |
| **Symmetric mean (19-workload swapped pair)** | — | — | `1.1035` / `1.110` | **`1.1000` / `1.1055`** (**`-0.35 pp`**) |

Note on `bench.mjs` slot-order bias: in both full 9-round runs, whichever
pliron module sat in slot 1 (`--pliron`) ran faster on `vm_loop` (`1.060..1.065`
vs `1.095..1.111`), `vm_mandelbrot` (`1.090..1.095` vs `1.126..1.148`), and
`vm_physics` (`0.908` vs `0.949..0.964`); in the swapped run `leaf` in slot 1
matched or beat `base` in slot 1 (`1.097` vs `1.097`, clean `1.102` vs `1.103`),
and `leaf` consistently beat `base` on `dims_page`, `checks_page`, `live_page`,
`game_asteroids`, `crdt_sync`, and `vm_fib_rec`.

### Decision

Flipped `PLIRON_INLINE_WASM_LEAF` on in `pliron-cfg/src/lib.rs` (`DEFAULT_ON`;
off switch `PLIRON_INLINE_WASM_LEAF=0`). Post-flip
`python3 harness/gate.py --only unit,wasm_smoke,wasm,corpus:smoke,corpus:std`:
**`gate: passed — 7 jobs in 222.2s`** (`unit` 190.7s, `unit:waffle` 0.5s,
`wasm` 37.3s, `wasm_smoke` 4.6s, `corpus:smoke` 11.5s, `corpus:std` 10.3s). Separately, `Big32x40::mul_pow2` remains 689 lines / 8 loops vs
LLVM's 298 lines / 2 loops.
