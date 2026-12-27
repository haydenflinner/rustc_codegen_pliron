# 2026-12-27: Exact Idle-Pass Early-Exits (Batches 1–3)

Implementation of all three approved batches from
[`2026-12-27-idle-pass-audit.md`](2026-12-27-idle-pass-audit.md). Every batch was
validated with an **interleaved same-session dylib A/B** (`prev.dylib` vs `new.dylib`,
`PLIRON_STEPCACHE=0 PLIRON_CGUCACHE=0`) across all 14 `ctime-v3` inputs (`.o` members
compared by SHA-256; `--emit=obj` for `serde-derive`).

## Per-Batch Summary (`ctime-v3`, Release, `sc0`)

| batch | commit | passes | `before` | `after` | **delta** | **`%`** | improved | byte-eq |
|---|---|---|---:|---:|---:|---:|:---:|:---:|
| Batch 1 | `1c004ab4` | `rangefold0`, `demand`, `uninitcopy`/`0`, `slotconst` | 546.297G | 545.184G | **-1.114G** | **-0.20%** | 12/14 | **14/14** |
| Batch 2 | `f31c5631` | `unroll`, `scopedfwd`, `slp` | 544.700G | 542.210G | **-2.490G** | **-0.46%** | 12/14 | **14/14** |
| Batch 3 | *(this commit)* | `loopvec`, `dse`, `loadfwd`, `vrp` | 541.600G | 541.250G | **-0.350G** | **-0.06%** | 10/14 | **14/14** |
| **Sum** | — | — | — | — | **-3.954G** | **-0.72%** | — | **42/42** |

*(Session start `546.297G` → end `541.250G`, `-5.047G` / `-0.92%` end-to-end; the
`-3.954G` sum is the strictly controlled interleaved A/B attribution.)*

## Exact Changes & Per-Crate Tables

### Batch 1 (`1c004ab4`, `-1.114G` / `-0.20%`, 14/14 byte-identical)
- **`rangefold0` (`rangefold.rs`)**: O(blocks) terminator-only proof checking `r1`
  `half_bound -> half_bound` (same resolved value, `hi > lo`) or `offset_test ->
  offset_test` (`x1 == x2 && w1 == w2 && k1 != k2`) before `func.clone()`, plus early
  return when `!r2`.
- **`demand` (`demand.rs`)**: collects qualifying `bxor(x, k)` (`0 < k < all`) before
  allocating the full-function `users` map.
- **`uninitcopy` / `uninitcopy0` (`uninitcopy.rs`)**: scans for at least one plain
  `notrap` `store(load(ss+off, w), dst)` pair (`ss` in `tracked`, `dst` not derived
  from `ss`) before `Uses::new`, escape analysis, and the forward may-write fixpoint.
- **`slotconst` (`slotconst.rs`, `pipeline.rs`)**: `sized_stack_slots.is_empty()` guard
  plus `.needs(shape::SLOT | shape::STORE | shape::LOAD)`.

| input | `b0` | `b1` | delta | `%` | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 7.928G | 7.905G | -0.024G | -0.30% | Y |
| `kernels-wasm` | 4.953G | 4.963G | +0.010G | +0.20% | Y |
| `regex-syntax` | 53.374G | 53.184G | -0.190G | -0.36% | Y |
| `regex-wasm` | 30.367G | 30.288G | -0.080G | -0.26% | Y |
| `syn` | 131.349G | 131.097G | -0.251G | -0.19% | Y |
| `aho-corasick` | 30.521G | 30.474G | -0.047G | -0.16% | Y |
| `regex-automata` | 133.831G | 133.522G | -0.309G | -0.23% | Y |
| `gimli` | 17.156G | 17.123G | -0.033G | -0.19% | Y |
| `serde-derive` | 66.309G | 66.223G | -0.086G | -0.13% | Y |
| `serde-json` | 15.933G | 15.883G | -0.051G | -0.32% | Y |
| `miniz-oxide` | 11.174G | 11.152G | -0.022G | -0.19% | Y |
| `num-bigint` | 32.119G | 32.083G | -0.035G | -0.11% | Y |
| `unicode-norm` | 3.379G | 3.377G | -0.002G | -0.06% | Y |
| `futures-util` | 7.905G | 7.911G | +0.006G | +0.08% | Y |

### Batch 2 (`f31c5631`, `-2.490G` / `-0.46%`, 14/14 byte-identical)
- **`unroll` / `unroll2` / `unroll3` (`unroll.rs`)**: filters `run_round` to natural
  loop headers (dominating a reachable predecessor) before calling `candidate`, and
  checks `pure_only` (`Call` / `BlackBox` reject) right after `body` collection —
  before `outside`, `entry`, `defs`, and `Uses::new`.
- **`scopedfwd` (`loadfwd.rs`)**: extends `ldst_of` with `any_clobber` when `probing`
  and exits early on `!has_load || !has_clobber`, and bails immediately after
  `ScopedNa::build` when `sc.reg.is_empty()` (skipping the entire availability fixpoint).
- **`slp` / `slp2` (`slp.rs`)**: gates `run_acc` on `shape::LOOPS` and skips `cfg_dt`,
  `PosMap`, `TakenMap`, and `try_block` when no block has `>= 2` scalar `notrap`
  `Opcode::Store`s (`1|2|4|8` bytes).

| input | `b1` | `b2` | delta | `%` | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 7.894G | 7.819G | -0.076G | -0.96% | Y |
| `kernels-wasm` | 4.882G | 4.933G | +0.051G | +1.05% | Y |
| `regex-syntax` | 52.976G | 52.615G | -0.361G | -0.68% | Y |
| `regex-wasm` | 30.160G | 30.021G | -0.139G | -0.46% | Y |
| `syn` | 130.942G | 130.287G | -0.655G | -0.50% | Y |
| `aho-corasick` | 30.539G | 30.366G | -0.173G | -0.57% | Y |
| `regex-automata` | 133.537G | 132.940G | -0.597G | -0.45% | Y |
| `gimli` | 17.157G | 17.099G | -0.057G | -0.33% | Y |
| `serde-derive` | 66.189G | 65.949G | -0.239G | -0.36% | Y |
| `serde-json` | 15.880G | 15.832G | -0.048G | -0.30% | Y |
| `miniz-oxide` | 11.166G | 11.106G | -0.060G | -0.54% | Y |
| `num-bigint` | 32.102G | 31.967G | -0.134G | -0.42% | Y |
| `unicode-norm` | 3.369G | 3.365G | -0.004G | -0.11% | Y |
| `futures-util` | 7.908G | 7.910G | +0.002G | +0.02% | Y |

### Batch 3 (`-0.350G` / `-0.06%`, 14/14 byte-identical)
- **`loopvec` (`loopvec.rs`)**: hoists `proots::facts_cfg` and `proots::alias_of` out
  of the per-loop `for lp in loops` loop into a lazy `cached_fp` reset on `apply`.
- **`dse` / `dse2` / `dse3` (`dse.rs`)**: exits early when
  `sized_stack_slots.is_empty() && stores < 2` (fused into the existing `candidate`
  scan: a lone store to `Root::V` is always exposed on return).
- **`loadfwd` (`loadfwd.rs`)**: extends `ldst_of` with `load_count` and `any_store`;
  exits early when `!probing && !*RSE && load_count == 1 && !has_store` and no RPO
  back-edge exists.
- **`vrp` (`vrp.rs`)**: replaces `an.cfg_dt_la(func)` (unused `la`) with
  `an.cfg_dt(func)` in `run_with_opts` and `run_facts_only`. *(Follow-up cleanup: drop
  the now-unused `CfgDtLa` import in `vrp.rs`.)*

| input | `b2` | `b3` | delta | `%` | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 7.835G | 7.819G | -0.016G | -0.20% | Y |
| `kernels-wasm` | 4.879G | 4.951G | +0.071G | +1.46% | Y |
| `regex-syntax` | 52.617G | 52.605G | -0.012G | -0.02% | Y |
| `regex-wasm` | 29.949G | 29.996G | +0.047G | +0.16% | Y |
| `syn` | 130.211G | 130.006G | -0.205G | -0.16% | Y |
| `aho-corasick` | 30.277G | 30.264G | -0.013G | -0.04% | Y |
| `regex-automata` | 132.857G | 132.812G | -0.044G | -0.03% | Y |
| `gimli` | 17.125G | 17.092G | -0.033G | -0.19% | Y |
| `serde-derive` | 65.846G | 65.735G | -0.111G | -0.17% | Y |
| `serde-json` | 15.787G | 15.786G | -0.001G | -0.01% | Y |
| `miniz-oxide` | 11.080G | 11.068G | -0.012G | -0.11% | Y |
| `num-bigint` | 31.911G | 31.872G | -0.039G | -0.12% | Y |
| `unicode-norm` | 3.350G | 3.353G | +0.003G | +0.09% | Y |
| `futures-util` | 7.876G | 7.892G | +0.016G | +0.20% | Y |

## Remaining Follow-Ups

- Drop unused `CfgDtLa` import in `pliron-clif-opt/src/vrp.rs`.
- Re-run `clif-check bench` on a fresh `regex-automata` corpus under lower host load to
  see the new top idle passes (plus `harness/gate.py` / `pliron-clif-opt --lib`).
- Bigger remaining wins from the audit: `vrp_late2`/`vrp_coupled`/`vrp_post_iv`
  skipping when no compare/branch/constant/loop changed since the previous `vrp` round,
  and flipping `PLIRON_REPEAT_GATE` (plus extending it to `loopdel`).
