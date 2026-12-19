# 2026-12-18 — `PLIRON_CONSTINTER` unblocked and flipped default-on

## Root cause of the wasm `matmul` regression (+13.3%)

`PLIRON_CONSTINTER=1` interns identical live constant undef shells in
`sroa::mk_const`. On `bench/wasm` it reproduced as a +13.3% `[13.2%..13.3%]`
regression on `matmul` (`10.265 -> 11.629 ms`, `--perturb=4`).

Step-by-step CLIF dumps (`PLIRON_CLIF=6matmul6matmul PLIRON_CLIF_STEPS=1`)
isolated the first structural divergence to `indvars2` (called inside `s_licm`
right after `licm (before indvars2)`), not `dgvn`:

- At `step 18` (`licm (before indvars2)`), both the bounds-checked loop
  (`block9`) and the fast loop (`block17`) carry separate `j`, `c_off`, and
  `b_off` params, with `c_ptr = v4 + c_off`, `b_ptr = v2 + b_off`, and latch
  increments `c_off2 = c_off + 8`, `b_off2 = b_off + 8` (where `8` was hoisted
  outside the loop by `licm`).
- On wasm (`amode_scale == false`), `mem_addr_only(..., follow_block_params=true)`
  followed the backedge argument `b_off2` back into `b_off -> b_ptr -> load.f64`,
  so `indvars::run_loop` classified `iv`'s own latch increment `b_off2 = b_off + 8`
  as a `bare` strength-reduction candidate.
- Because `targets` was an `FxHashMap` iterated in hash order of `Value` IDs,
  when `b_off2` ran before `b_ptr = v2 + b_off`, `indvars` turned `b_off2` into a
  shadow block param `np` and aliased `b_off2 -> np`. Then `edge_value` called
  `step_form(func, b_off, body, np)` which returned `None`, falling back to
  `emit_lin` (`v2 + np`) inside the loop body.
- In the baseline this happened in the cold loop (`block9`); with
  `PLIRON_CONSTINTER=1` shifting value numbers it happened in the hot loop
  (`block17`), rebuilding `b_ptr` on every iteration and costing +13.3%.

## Fix (`27961102`)

In `pliron-clif-opt/src/indvars.rs::run_loop`:

1. Collect `self_incs` (`iv`'s own backedge increment instructions matching
   `step_form(func, iv, &body, a)`) and skip them in target collection.
2. Walk `body_vec` and `target_order` in deterministic program layout order
   instead of `FxHashMap` order.
3. Added unit test `indvars::tests::wasm_bare_ptr_keeps_step_form_over_self_inc`
   (verified failing with exit 101 without `self_incs`, passing with it).

Result on `bench/wasm`:

- Both `ci-base-fix` and `ci-on-fix` drop from 177/185 final CLIF lines to an
  identical 175-line `matmul` with stepped pointers and zero `iadd`s in the
  unrolled body.
- Linked wasm bench module: `125,096 -> 124,495 B` (`-601 B`) default;
  `124,918 -> 124,217 B` (`-701 B`) with `PLIRON_CONSTINTER=1`.
- `wasm-objdump` diff (`ci-base-fix` vs `ci-on-fix`): 176/180 functions are
  instruction-identical (including `matmul`, `nbody`, `parse_only`, `hmget`,
  `hashmap`, `tokenize`, `sortw`, `sieve`, `iterw`, `fib`, `eqbug`,
  `contains_rng`, `chars_*`, and `dragon::format_exact`); the 4 differing
  functions are `-154` instructions net (`mul_pow2` `-136`,
  `fallible_with_capacity` `-28`, `format_shortest_opt` `+10`).
- `node bench/wasm/run.mjs --perturb=4` across all 16 kernels: `matmul`
  `-0.2% [-0.2%..0.1%]`, geomean `1.002` (all other kernels flat; `nbody`
  `+0.8%` is placement noise since its body is instruction-identical).

## Default-on flip (`c4b1f9cb`)

Added `"PLIRON_CONSTINTER"` to `DEFAULT_ON` in `pliron-cfg/src/lib.rs` and
passed `PLIRON_CONSTINTER=0` explicitly on the off leg of `t_constinter`.

Measured with `harness/ctime.py --runs 3` (release dylib, macOS, comparing
`27961102` vs `PLIRON_CONSTINTER=1`):

| input | LLVM RSS | base RSS | constinter RSS | ratio |
|---|---:|---:|---:|---|
| kernels | 149.6 MiB | 200.1 MiB | 197.3 MiB | 1.337x -> 1.319x (-2.8) |
| kernels-wasm | 129.1 MiB | 169.4 MiB | 168.0 MiB | 1.312x -> 1.301x (-1.4) |
| regex-syntax | 290.8 MiB | 437.9 MiB | 413.9 MiB | 1.506x -> 1.423x (-24.0) |
| regex-wasm | 253.7 MiB | 372.6 MiB | 349.4 MiB | 1.469x -> 1.377x (-23.3) |
| syn | 595.6 MiB | 784.0 MiB | 726.7 MiB | 1.316x -> 1.220x (-57.3) |
| **geomean** | | | | **1.386x (76) -> 1.326x (80)** |

CMP wall-time geomean improved `0.957x (103) -> 0.923x (106)` (`syn` `-162 ms`,
`regex-wasm` `-124 ms`). SIZ 5-input geomean stayed `1.145x` (`kernels`,
`regex-syntax`, `regex-wasm` `+0 B`, `kernels-wasm` `-48 B`, `syn` `+16 B`).

Verification: `PLIRON_PROFILE=release python3 harness/gate.py` passed 159/159
jobs (including `unit`, `unit:waffle`, `wasm_smoke`, `constinter`, `ircompact`,
`pardet`, `cacheident`, `fuzzreg`, `debuginfo`, `poison:*`, `optin:*`).

## Negative / follow-up measurements

### Opt-in wasm size knobs (against `ci-on-fix.wasm` = 124,217 B)

| knob | bench module | kernels-wasm | regex-wasm | wasm runtime (`--perturb=4`) |
|---|---:|---:|---:|---|
| `PLIRON_WASM_CONSTLOCAL=1` | 122,567 B (-1,650) | 32,897 B (-517) | 243,329 B (-385) | **hmget +2.0% [1.4%..2.2%]**, hashmap +0.7% [0.1%..0.9%], geomean 1.006 (rejected) |
| `PLIRON_WASM_NOREALIGN=1` | 124,016 B (-201) | 33,339 B (-75) | 243,066 B (-648) | not individually timed |
| `PLIRON_WASM_STKORDER=1` | 124,043 B (-174) | 33,200 B (-214) | 243,709 B (-5) | not individually timed |
| all three | 122,192 B (-2,025) | 32,608 B (-806) | 242,676 B (-1,038) | geomean 1.011 (dominated by CONSTLOCAL) |

`PLIRON_WASM_CONSTLOCAL` stays opt-in because keeping hashbrown's group mask
constant in a local at entry hurts `hmget` and `hashmap` under V8.

### Post-`CONSTINTER` memory attribution (`PLIRON_MEM_MARK=1`)

- On `syn`, per-CGU constant shells dropped from ~24k each to 0.5k–2.1k each.
- On `regex-wasm` (single CGU, 349.4 MiB `wait4` peak vs 253.7 MiB LLVM), the
  `Context` after `ircompact` is ~78 MB (`ops=38MB`, `use_links=12MB`,
  `op_kind=8MB`, `blocks=6MB`, `op_links=6MB`, `operands=5MB`). RSS jumps
  `220 -> 273 MiB` (`+53 MiB`) during `wasm-pA` while `start_jobs` queues all
  490 lowered CLIF `FnJob`s before `ctx_slot.release()`, and peaks ~76 MiB
  higher during parallel `phaseB`. Bounding phase-(A) lowering queue depth (or
  releasing function bodies earlier) is the clearest remaining single-CGU MEM
  lever.
