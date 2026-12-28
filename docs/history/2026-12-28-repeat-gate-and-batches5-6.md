# 2026-12-28: `PLIRON_REPEAT_GATE` Flip, `loopdel` Resolution & Batches 5–6 Early-Exits

Follow-up to [`2026-12-27-batch4-early-exits.md`](2026-12-27-batch4-early-exits.md).
Compile time is one of the three pillars of the CubeCL/Burn pitch; because JIT
kernels compile once, both **cold** (`PLIRON_STEPCACHE=0` and isolated cold
`PLIRON_STEPCACHE=1`) and **warm** positions are recorded below.

## 1. Gate Green & `PLIRON_REPEAT_GATE` Default-On (`cc33d701`)

- Rebased onto `origin/main` (`293c6353`).
- `harness/gate.py --jobs 4 --record`: **passed — 208/208 jobs** (including
  `unit`, `unit:waffle`, `debuginfo`, `slrank`, `rafuzz`, `fuzzreg`, `wasm_smoke`,
  `corpus:smoke`, `corpus:std`, `corpus:regex-automata`).
- `PLIRON_REPEAT_GATE=1 PLIRON_VERIFY=full clif-check report --check`:
  - `smoke`: `4,699 fns` (`4,276 ok`, `423 inconclusive`, `0` errors)
  - `std`: `3,728 fns` (`3,252 ok`, `476 inconclusive`, `0` errors)
  - `regex-automata`: `1,537 fns` (`1,281 ok`, `256 inconclusive`, `0` errors)
- `pliron-cfg --lib`: `6 passed; 0 failed`.
- Flipped `PLIRON_REPEAT_GATE` default-on in its own separate commit
  (`cc33d701`; previously qualified `-0.873G` / `-0.16%`, `14/14` byte-identical
  in [`2026-12-27-residual-idle-audit.md`](2026-12-27-residual-idle-audit.md)).
  Off switch: `PLIRON_REPEAT_GATE=0`.

## 2. `loopdel` Exact-Repeat Investigation

On `293c6353`, `clif-check bench target/corpus/regex-automata 1` still reported
`loopdel: 1,233 repeats, 1 changed, 2.3ms` (`ran = 2,976 = 2 * 1,488`).
Root cause: **two distinct pipeline steps share the name `"loopdel"`**:
- `pliron-clif-opt/src/pipeline.rs:7603`: `cstep("loopdel", "loopdel", ..., s_loopdel)`
- `pliron-clif-opt/src/pipeline.rs:7620`: `step("loopdel", "idiom", ..., s_loopidiom)` (runs after `looprot`)

When `looprot` leaves IR unchanged, `s_loopidiom` firing right after `s_loopdel`
is recorded as a `"loopdel"` repeat that changed. Every true exact repeat across
the other 24 rows (`webmerge2`, `selknown`, `licm2`, `bittab2`, `joincmp2`,
`copypair2`, `lcse4`, `nfold2`, `lcse2`, `ivrefold3`, `egraph2`, `dse2`,
`ldmerge2`, `memcmpk2`, `licm3`, `taildup2`, `loadfwd2`, `mintrip2`, `unroll2`,
`slp2`, `taildup3`, `unreach`, `rangefold`, `lcse3`) had **`0`** changes.

## 3. Batch 5 — `scopedfwd`, `vecsel`, `slp2` (`f8b9bd49`)

Changes (3 files, `324/324` `pliron-clif-opt --lib` unit tests passed):
1. **`pliron-clif-opt/src/loadfwd.rs` (`run_deref`)** — during a `scopedfwd`
   probe (`probing`), computes `sstops` before `rpo_of`/`ldst_of`/`isolated_escapes_with_dyn`
   and returns `0` immediately when empty; also runs `ScopedNa::build` ahead of
   `isolated_escapes_with_dyn` (since `will_pre` is false while probing) and
   returns `0` immediately when `reg` is empty.
2. **`pliron-clif-opt/src/vecsel.rs` (`merge_nested_eq_selects`)** — zero-alloc
   pre-scan skips `use_counts(func)` and both `.collect::<Vec<_>>()` allocations
   when no `Select` has a `Select` as `args[2]`.
3. **`pliron-clif-opt/src/slp.rs` (`vectorize_i32x4_blockparam_gathers`)** —
   zero-alloc pre-scan skips building `incoming`/`disqualified` hash maps over
   the CFG when no non-entry block has `>= 4` `i32` block params.

`ctime-v3` `sc0` interleaved A/B (`b4 = cc33d701` vs `b5 = f8b9bd49`):

| input | `b4` (G) | `b5` (G) | delta (G) | pct | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 8.030 | 7.834 | -0.196 | -2.44% | Y |
| `kernels-wasm` | 4.911 | 4.951 | +0.039 | +0.80% | Y |
| `regex-syntax` | 52.697 | 52.580 | -0.117 | -0.22% | Y |
| `regex-wasm` | 29.947 | 29.911 | -0.036 | -0.12% | Y |
| `syn` | 130.365 | 130.063 | -0.302 | -0.23% | Y |
| `aho-corasick` | 30.536 | 30.477 | -0.059 | -0.19% | Y |
| `regex-automata` | 133.432 | 133.330 | -0.102 | -0.08% | Y |
| `gimli` | 17.115 | 17.083 | -0.032 | -0.19% | Y |
| `serde-derive` | 90.879 | 90.687 | -0.192 | -0.21% | Y |
| `serde-json` | 15.792 | 15.782 | -0.009 | -0.06% | Y |
| `miniz-oxide` | 11.175 | 11.142 | -0.033 | -0.30% | Y |
| `num-bigint` | 32.019 | 32.061 | +0.043 | +0.13% | Y |
| `unicode-norm` | 3.363 | 3.369 | +0.006 | +0.16% | Y |
| `futures-util` | 7.920 | 7.914 | -0.007 | -0.08% | Y |
| **TOTAL** | **568.182** | **567.184** | **-0.998** | **-0.18%** | **14/14** |

Standalone `clif-check bench` (`regex-automata`): `slp2` `42.8 -> 36.0 ms`
(`-6.8 ms` / `-15.9%` idle), `scopedfwd` `89.5 -> 84.7 ms` (`-4.8 ms` / `-5.4%`
idle), `slp` `31.8 -> 29.9 ms`.

*Note*: `serde-derive` compiled to `90.7G` (vs ~`65.8G` previously) because the
standalone A/B script invoked `ctime.inputs()` directly with `syn 2.0.119`
flags; both sides compiled identical inputs and `b5` was `-0.192G` (`-0.21%`).
`serde-derive` equality was verified via `llvm-objdump -d` (path-independent).

## 4. Batch 6 — `unroll` & `ranges`

Changes (2 files, `324/324` `pliron-clif-opt --lib` unit tests passed):
1. **`pliron-clif-opt/src/unroll.rs` (`run_round` / `candidate`)** — moved
   `defs`, `Uses::new(func)`, and `used_out` out of `candidate()` to run only
   after `trip()` returns `Some`, skipping the full-function `Uses` index and
   body-def scan on ~99% of single-entry loops across `unroll`, `unroll2`, and
   `unroll3`.
2. **`pliron-clif-opt/src/ranges.rs` (`with_coupled_iv`)** — cached
   `PLIRON_VRP_COUPLED_IV` in a `static pliron_cfg::EnvMemo<bool>`.

`ctime-v3` `sc0` interleaved A/B (`b5 = f8b9bd49` vs `b6 = +Batch 6`):

| input | `b5` (G) | `b6` (G) | delta (G) | pct | eq |
|---|---:|---:|---:|---:|:---:|
| `kernels` | 8.275 | 7.845 | -0.429 | -5.19% | Y |
| `kernels-wasm` | 4.891 | 4.968 | +0.077 | +1.57% | Y |
| `regex-syntax` | 52.914 | 52.945 | +0.031 | +0.06% | Y |
| `regex-wasm` | 29.982 | 30.019 | +0.038 | +0.13% | Y |
| `syn` | 130.543 | 130.060 | -0.483 | -0.37% | Y |
| `aho-corasick` | 30.532 | 30.563 | +0.031 | +0.10% | Y |
| `regex-automata` | 133.604 | 133.342 | -0.262 | -0.20% | Y |
| `gimli` | 17.094 | 17.104 | +0.010 | +0.06% | Y |
| `serde-derive` | 90.914 | 90.698 | -0.216 | -0.24% | Y |
| `serde-json` | 15.840 | 15.754 | -0.086 | -0.54% | Y |
| `miniz-oxide` | 11.178 | 11.163 | -0.015 | -0.13% | Y |
| `num-bigint` | 32.084 | 32.040 | -0.044 | -0.14% | Y |
| `unicode-norm` | 3.378 | 3.463 | +0.086 | +2.54% | Y |
| `futures-util` | 8.071 | 8.190 | +0.119 | +1.47% | Y |
| **TOTAL** | **569.300** | **568.155** | **-1.145** | **-0.20%** | **14/14** |

> *Host-load caveat*: load spiked to `~121` during `b5` vs `b6`, adding spin/retry
> instruction noise on smaller crates (`kernels`, `unicode-norm`, `futures-util`).
> Standalone `clif-check bench` (`regex-automata`) confirms the real unroll win:
> `unroll` `89.8 -> 74.2 ms` (`-15.6 ms` / `-17.4%`), `unroll2` `40.5 -> 35.6 ms`
> (`-4.9 ms` / `-12.1%`), `unroll3` `23.0 -> 19.1 ms` (`-3.9 ms` / `-17.0%`) —
> **`-24.4 ms` / `-15.9%` idle across the `unroll` family**.

## 5. Cold & Warm `stepcache` Positions (`regex-automata`, isolated `PLIRON_CACHE_DIR`, `PLIRON_CGUCACHE=0`)

| build | `sc0` (G) | cold (G) | warm (G) | speedup | `eq(sc0, cold)` | `eq(cold, warm)` |
|---|---:|---:|---:|---:|:---:|:---:|
| `b4` (`cc33d701`) | 133.600 | 141.609 | 65.938 | 2.15x | `True` | `True` |
| `b5` (`f8b9bd49`) | 133.674 | 141.152 | 66.011 | 2.14x | `True` | `True` |
| `b5` (paired with `b6`) | 133.692 | 141.504 | 66.516 | 2.13x | `True` | `True` |
| `b6` (`+Batch 6`) | 133.836 | 140.908 | 66.138 | 2.13x | `True` | `True` |

Both **cold** (`141.609G -> 141.152G` in Batch 5; `141.504G -> 140.908G` in
Batch 6) and **warm** (`~66G`, `2.13x–2.15x`, 100% byte-identical) moved in the
right direction for single-shot JIT compilation and cached rebuilds alike.

## 6. Follow-Up Items Discovered

1. **`uninitcopy.rs` `tracked = pair_slots` (behavior-improving, kept separate
   from Batch 5)**: narrowing `tracked` to copy-source slots stopped unrelated
   slots from hitting `pops > budget` on large CFGs and eliminated **17 extra
   dead uninit-copy stores** on `regex-automata` (`thompson::Builder::build`
   +11, `PikeVM::which_overlapping_imp` +6). Land as its own separate
   verified commit with `PLIRON_UNINITCOPY` A/B and corpus check.
2. **Remaining top within-round idle passes** (post-Batch 6):
   `loadfwd` / `loadfwd2` / `loadfwd3`, `scopedfwd` (`87.3 ms`), `unroll`
   (`74.2 ms`), `vrp_coupled` (`73.4 ms`), `dse` / `dse2` / `dse3` (`163.6 ms`
   total), `uninitcopy0` (`49.7 ms`), `licm3` (`32.4 ms`).
3. **Optional naming cleanup**: consider renaming `pipeline.rs:7620`
   (`s_loopidiom`, currently named `"loopdel"`) so `clif-check`'s exact-repeat
   table no longer conflates `s_loopdel` and `s_loopidiom`.
