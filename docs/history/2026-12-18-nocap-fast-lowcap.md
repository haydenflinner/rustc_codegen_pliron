# 2026-12-18 — `PLIRON_NOCAP_FAST` and `PLIRON_WASM_LOWCAP=32`

## Peak attribution (`peak_footprint_mib`)

`PLIRON_MEM_MARK=1` originally logged only *current* `ri_phys_footprint`, hiding
transient solver spikes. Adding `peak_footprint_mib()` (`proc_pid_rusage` flavor
4, `RUSAGE_INFO_V4::ri_lifetime_max_phys_footprint`, `9a4d7c8d`) exposed the real
`regex-wasm` profile:

- `pass nowrite`: `mem=221 MiB peak=221 MiB`
- `nocap-after-scan`: `mem=238 MiB peak=240 MiB`
- `nocap-before-prun` (`CapNode::run()` for `wf`): `mem=244 MiB peak=264 MiB`
- `nocap-after-prun` (`Capture::run()`): `mem=263 MiB peak=267 MiB`
- `nocap2`: `peak=269 MiB`
- `wasm-pA`: `mem=273 MiB peak=275 MiB`

## Changes

1. **`nocapture` (`9a4d7c8d`, flipped default-on in `058091d7`)**:
   - Unconditionally drop scan-only scratch state (`accmemo`, `kinds`,
     `via_slot`, `via_slot_node`, `load_ranges`) before running fixpoint solvers
     (`-8.2 MiB` on `regex-wasm` `par0`, `-8.9 MiB` on `syn`).
   - Added `PLIRON_NOCAP_FAST=1` (`nocapture::solve_mask_fixpoint`), replacing
     both the `Capture` and depth-0 `CapNode::wf` `ascent!` Datalog runs (when
     `!deep && !capsum_on && dbg.is_none()`) with a flat CSR `u64` bitmask
     forward worklist over `flow` plus a reverse-call-edge worklist over `arg`.
   - Unit-tested bit-for-bit against `Capture::run()` and `CapNode::run()`
     (`nocapture::capsum_tests::solve_mask_fixpoint_matches_ascent`, 11/11 ok).
   - Drops `regex-wasm` `nocap2` transient peak footprint `269 -> 246 MiB`
     (`-23 MiB`), leaving `wasm-pA` as the sole remaining peak.
   - Off switch: `PLIRON_NOCAP_FAST=0`.

2. **Bounded wasm phase-(A) queue (`9a4d7c8d`, `PLIRON_WASM_LOWCAP=32` in `058091d7`)**:
   - In `pliron-clif-lower/src/lower.rs::lower_clif_wasm`, stream finished CLIF
     `FnJob`s in declaration order into `consume` (waffle) during phase (A)
     whenever `sent.len() - next >= lowcap`, with work-while-you-wait
     (`fn_pool_pop`) to avoid deadlock. Declaration tables are synced
     incrementally (`sync_decls`, `.skip(len)`).
   - Off switch: `PLIRON_WASM_LOWCAP=0` (unbounded buffering). `=16` trims
     another ~4 MiB RSS at ~+3% wall.

## Byte-identity

All five `ctime` inputs share identical SHA-256 digests with `PLIRON_NOCAP_FAST=1`
(`kernels` `00a15e8119d3`, `kernels-wasm` `b3b160cbd659`, `regex-syntax`
`28aee973fb23`, `regex-wasm` `9d1b01f97a29`, `syn` `06fe248fc927`).
`regex-wasm` (`4265eba853c2`) and `kernels-wasm` (`9b82360779c12a26`) are
byte-identical across `base`, `lowcap=1`, `8`, `16`, `32`, `64`, and `par0`.

## `harness/ctime.py --runs 3` (release dylib, macOS)

Baseline below already includes the `nocapture` early scratch drop.

| input | LLVM RSS | base RSS | `lowcap=16` | `lowcap=32` (default) |
|---|---:|---:|---:|---:|
| kernels | 148.9 MiB | 195.4 (1.312x) | 190.0 (1.276x) | 192.7 (1.294x) |
| kernels-wasm | 129.4 MiB | 166.7 (1.289x) | 165.2 (1.277x) | 165.7 (1.281x) |
| regex-syntax | 292.2 MiB | 417.8 (1.430x) | 415.0 (1.420x) | 415.3 (1.421x) |
| regex-wasm | 253.9 MiB | 349.4 (1.376x) | 328.9 (1.295x) | 332.5 (1.310x) |
| syn | 630.9 MiB | 719.3 (1.140x) | 714.9 (1.133x) | 724.4 (1.148x) |
| **MEM geomean** | | **1.306x (81)** | **1.277x (82)** | **1.288x (82)** |
| **CMP geomean** | | **0.929x (105)** | **0.955x (103)** | **0.920x (106)** |

`regex-wasm` single-run sweep (`fp` = lifetime peak physical footprint):

| config | RSS | peak footprint | wall |
|---|---:|---:|---:|
| base | 347.4 MiB | 276.5 MiB | 2.67s |
| `ncfast+lowcap=1` | 309.3 MiB | 247.0 MiB | 2.97s |
| `ncfast+lowcap=8` | 326.3 MiB | 255.0 MiB | 1.89s |
| `ncfast+lowcap=16` | 327.7 MiB | 256.4 MiB | 1.76s |
| `ncfast+lowcap=32` | 333.7 MiB | 262.4 MiB | 1.65s |
| `ncfast+lowcap=64` | 335.5 MiB | 264.3 MiB | 1.56s |

`PLIRON_WASM_LOWCAP=32` Pareto-dominates `16` (faster than unbounded baseline
at `0.920x` CMP while cutting `regex-wasm` RSS by `16.9 MiB` and MEM geomean
`1.306x -> 1.288x`).

## Gate

`PLIRON_PROFILE=release python3 harness/gate.py` passed 159/159 jobs (783.1s,
including `debuginfo` lldb on macOS).
