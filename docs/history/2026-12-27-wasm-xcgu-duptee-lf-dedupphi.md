# Wasm32 `XCGU_CAP_FLOOR` / `DUPTEE` Flips & `PLIRON_LF_DEDUPPHI` (`2026-12-27`)

Follow-up to [`2026-12-26-wasm-optin-duptee-xcgu-eqbrtab.md`](2026-12-26-wasm-optin-duptee-xcgu-eqbrtab.md) (`4df990f6`).

## 1. `PLIRON_XCGU_CAP_FLOOR`: Qualified & Flipped **wasm32-only (`256`)**

### Native x86-64 Popular-10 Exact-Count Sweep (`big-vps`, `valgrind --tool=callgrind`, `2x - 1x` Ir)
Tested `def` vs `f128` vs `f256` vs `f512` on `e1175c20` + `XCGU_CAP_FLOOR` (`nice -n 10`, `-j 4`, `line-tables-only`, fresh `PLIRON_CACHE_DIR` per side, `nix develop` shell). All completed checksums matched `def` identically:

| Crate | `def` Ir | `f128` ΔIr | `f256` ΔIr | `f512` ΔIr | `.text` (all sides) | Build wall (s): `def`/`f128`/`f256`/`f512` |
|---|---:|---:|---:|---:|---:|---|
| `httparse` | `1,263,600,119` | `0` | `0` | `0` | `347,720 B` (0 Δ) | `0.88` / `0.81` / `0.81` / `0.88` |
| `sha2` | `9,059,073,608` | `0` | `0` | `0` | `379,304 B` (0 Δ) | `4.77` / `2.74` / `8.15` / `5.10` |
| `blake3` | `481,674,560` | `+13` | `+13` | `+13` | `410,136 B` (0 Δ) | `3.45` / `8.34` / `4.86` / `5.98` |
| `rayon` (`1T`) | `522,511,006` | `+326` | `+1,101` | `+1,256` | `498,121 B` (0 Δ) | `9.58` / `4.23` / `3.84` / `3.96` |
| `zstd` | `1,314,595,405` | `0` | `0` | `0` | `531,749 B` (0 Δ) | `2.36` / `2.23` / `2.18` / `2.54` |
| `csv` | `1,989,530,086` | `0` | `0` | `0` | `444,692 B` (0 Δ) | `7.09` / `6.38` / `5.94` / `8.30` |
| `tokio` | `2,146,123,793` | `+22` | `+20` | `+31` | `539,515 B` (0 Δ) | `3.68` / `3.57` / `3.55` / `5.41` |
| `image` | `3,163,427,899` | `+18` | `+18` | `+18` | `869,785 B` (0 Δ) | `44.12` / `46.26` / `40.79` / `33.47` |
| `ripgrep` | `2,437,605,249` | `+129` | `+263` | `+837` | `2,605,260 B` (0 Δ) | `16.65` / `18.71` / `49.07` / `65.88` |
| `arrow` | `1,611,986,878` | *(stopped; `def` 681s)* | — | — | `18,046,563 B` | `680.99` / — |

**Conclusion:** Native x86-64 (`size_limit = 50`) sees `0 B` `.text` delta on all 9/9 completed crates and `0.000%` to `+0.0002%` Ir delta (with zero upside). The cap starvation only bites on **wasm32** (`size_limit = 512`).

### Wasm32 Floor Selection (`128` vs `256` vs `512`)
| Crate | `def` (B) | `f128` (ΔB) | **`f256` (ΔB)** | `f512` (ΔB) |
|---|---:|---:|---:|---:|
| `zstd` (`cgu=16`) | `215,480` | `214,455` (`-1,025`) | **`213,969` (`-1,511`)** | `213,969` (`-1,511`) |
| `httparse` | `36,941` | `36,721` (`-220`) | **`36,721` (`-220`)** | `36,721` (`-220`) |
| `csv` | `163,848` | `164,004` (`+156`) | **`162,529` (`-1,319`)** | `162,529` (`-1,319`) |

**`256` is the exact knee** on all 3 crates (`128` misses `486 B` on `zstd` and regresses `+156 B` on `csv`; `512` is byte-identical to `256` on all 3). Prior `--perturb=4` on `zstd` moved `1.143x -> 1.103x` with all 3 `next_state`/`update_state` helpers inlined. Local wall times were noisy under host load (`zstd` `-16.8%`, `httparse` `+47.8%`, `csv` `+44.2%`).

**Flipped:** `src/xcgu.rs` (`copies_legacy` and `copies_fixpoint`) now defaults `PLIRON_XCGU_CAP_FLOOR` to **`256` on `wasm32`** and **`0` on native** (`=0` disables; `=<N>` overrides on any target; `PLIRON_XCGU_CAP` still takes precedence).

## 2. `PLIRON_WASM_DUPTEE` (Flipped On); `GOTCSE` / `EQBRTAB` (Kept Opt-In)

- **`PLIRON_WASM_DUPTEE`** (`vendor/waffle/src/backend/mod.rs`, **100% wasm32-only**, zero native impact, off switch `=0`): pure size win across every tested crate:
  - `httparse`: `36,941 -> 36,893 B` (**`-48 B`**, `18.6s -> 15.9s`)
  - `zstd`: `215,480 -> 214,998 B` (**`-482 B`**, `17.2s -> 15.7s`)
  - `csv`: `163,848 -> 163,384 B` (**`-464 B`**, `17.2s -> 17.2s`)
  - `ripgrep`: **`-4,263 B`** alone (`-3,915 B` stacked on `PLIRON_LF_DEDUPPHI=1` -> **`-5,642 B`** total, `1,934,408 -> 1,928,766 B`).
  - Honest framing: warm V8 TurboFan ARM64 output is identical (`6,316` insns); it is flipped for wasm size (a board metric), not runtime.
- **`PLIRON_WASM_GOTCSE` (`+83 B`) and `PLIRON_EQBRTAB` (`+114 B`)** on `httparse`: both *increased* wasm size with flat warm TurboFan ARM64 (`1,419` insns), so both remain **opt-in**.

## 3. Upstream `clif-opt` Carried-Param Fix: `PLIRON_LF_DEDUPPHI=1` (Default-Off)

### Root Cause
Dumping `ripgrep::PikeVM::search_imp` across all pipeline steps pinpointed the exact source of the `88` `dup-src` edge transfers and duplicate carried locals (`local 9` / `local 60`, `local 54` / `local 71`, `local 54` / `local 68`): **`loadfwd2` (`loadfwd::pre()`), which runs after `webmerge2` and `dupweb`**, promoted `v12460 = load.i32 v2+36` (`SparseSet::len`) and `v12438`/`v12418`/`v12398 = load.i32 v2+84` into `v14295`/`v14290`/`v14286`/`v14282`, and then appended **12 duplicate params** (`v14300..v14315`) across 8 join blocks (`block195/124/308/237/421/350/534/463`) + 4 split blocks (`block1614/1613/1612/1607`) that were **already** carrying the exact same value on every incoming edge (modulo pending `fwd` aliases and `PLIRON_LF_TRIVPHI` aliases).

### Fix (`pliron-clif-opt/src/loadfwd.rs`, `PLIRON_LF_DEDUPPHI=1`, default-off)
Greatest-fixpoint coinductive matcher inside `loadfwd::pre()` right after `PLIRON_LF_TRIVPHI` (with a `converged` soundness guard, `existing * new <= 1024` work cap, multi-slot `brif`/`br_table` checking, and pending `fwd` alias resolution): any newly inserted PRE param that matches an existing same-type block param of the same block on every incoming edge slot is removed and aliased to that existing param before edge args are appended.

### Measured Impact (`ripgrep`, `wasm32-unknown-unknown`)
| Metric | `llvm` | `def` | `PLIRON_LF_DEDUPPHI=1` | Delta vs `def` |
|---|---:|---:|---:|---:|
| Whole `.wasm` size | `1,750,526 B` | `1,934,408 B` | **`1,932,681 B`** | **`-1,727 B`** (`-5,642 B` w/ `DUPTEE`) |
| `PikeVM::search_imp` wasm body | `9,943 B` | `12,192 B` | **`11,393 B`** | **`-799 B` (`-6.6%`)** |
| `PikeVM::search_imp` WAT lines | — | `6,146` | **`5,747`** | **`-399` (`-6.5%`)** |
| `local.get` / `local.set` / `local.tee` | — | `1,747` / `837` / `260` | **`1,550` / `640` / `252`** | **`-197` / `-197` / `-8`** |
| `multi` / **`dup-src`** edge transfers | — | `168` / **`88`** | **`73` / `1`** | **`-95` / `-87` (`-98.9%`)** |
| `cgu.10` `COALSTATS` `copies` / `vmoved` | — | `1,550` / `1,051` | **`1,350` / `812`** | **`-200` / `-239`** |
| `PikeVM::which_overlapping_imp` lines / `multi` | — | `6,019` / `167` | **`5,625` / `59`** | **`-394` / `-108`** |
| **Warm TurboFan ARM64 code bytes** | `22,332 B` | `25,444 B` | **`24,476 B`** | **`-968 B`** |
| **Warm TurboFan ARM64 total insns** | `5,466` | `6,316` | **`6,074`** | **`-242` (`-28.5%` of gap)** |
| **Warm TurboFan ARM64 `mov`** | **`408`** | **`939`** | **`726`** | **`-213` (`-40.1%` of `mov` gap!)** |
| **Warm TurboFan ARM64 `sp_ld` / `sp_st` / `b`** | `1,253` / `436` / `237` | `1,623` / `690` / `296` | **`1,592` / `686` / `275`** | **`-31` / `-4` / `-21`** |
| Interleaved `k_run(4)` med (chk `-2588656195158065852`) | `560.10 ms` (`1.000x`) | `774.41 ms` (`1.383x`) | **`724.60 ms` (`1.294x`)** | **`0.936x` vs `def`** |

### Verification
- `pliron-clif-opt/tests/lf_dedupphi.rs`: **4/4 passed** (exact match, `=0` off switch, mismatched negative test, coinductive 2-block loop; `diffcheck` + verifier clean).
- `clif-check` `PLIRON_LF_DEDUPPHI=1 PLIRON_VERIFY=full`:
  - `std` corpus (`3,731` fns): `3,255 ok / 476 inconclusive / 0 bad` (`6.16s` vs `8.21s` baseline).
  - `smoke` corpus (`4,680` fns): `4,257 ok / 423 inconclusive / 0 bad` (`8.56s`).
- `PLIRON_LF_DEDUPPHI=1 bash tests/wasm/smoke.sh`: **PASS** (`peepdiff`: 5 modules, 36/36 fns, 2,304 trials, `0` diffs).
- `python3 harness/gate.py --jobs 4`: **passed — 203 jobs in 1048.1s**.

## 4. Remaining Work
- Measure `PLIRON_LF_DEDUPPHI=1` on native x86-64 (Popular-10 exact callgrind counts, especially `ripgrep`, plus compile-time check) and flip into `DEFAULT_ON` in a separate commit.
- Remaining `PikeVM::search_imp` TurboFan `mov` gap after `LF_DEDUPPHI`: `726` vs `408` (`+318` `mov`s, with `dup-src` already down to `1`).
- Keep `PLIRON_WASM_GOTCSE` and `PLIRON_EQBRTAB` opt-in.
