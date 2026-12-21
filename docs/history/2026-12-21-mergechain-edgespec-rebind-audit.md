# `mergechain`, `edgespec`, and `rebind_exports` Compile-Cost Cuts (2026-12-21)

Task: `task_b9e53c5b3902` (`haydenflinner/cold-pass-cpu`, base `8fc4540a`).

## Summary

Continuing the byte-identical compile-cost sweep (x64 `big-vps` quiet-hours deferred to coordinator; `reads_param_cone` stays quarantined):

1. **`mergechain` (`2.8%–4.0%` of `*pipeline*`) is dominated by `mc-espec` (`edgespec::run`) and `mc-rebind` (`jumpthread::rebind_exports`).**
   - `PLIRON_TRACE=pliron::jumpthread=info PLIRON_STEPCACHE=0` breakdown:
     - `num-bigint` (`89.88 ms`): `mc-espec` **66.84 ms (74.4%)**, `mc-rebind` **7.71 ms (8.6%)**, `mc-dup2` 5.06 ms, `mc-dup1` 4.00 ms, `mc-sweep` 3.23 ms, `mc-brifold` 2.15 ms, `mc-jointhread` 0.67 ms, `mc-chains` 0.21 ms.
     - `syn` (`442.24 ms`): `mc-espec` **370.02 ms (83.7%)**, `mc-rebind` **30.20 ms (6.8%)**, `mc-dup1` 12.03 ms, `mc-sweep` 10.34 ms, `mc-dup2` 9.04 ms, `mc-brifold` 6.82 ms, `mc-jointhread` 3.21 ms, `mc-chains` 0.59 ms.
     - `regex-automata` (`345.38 ms`): `mc-espec` **278.25 ms (80.6%)**, `mc-rebind` **27.19 ms (7.9%)**, `mc-dup2` 11.25 ms, `mc-dup1` 10.59 ms, `mc-sweep` 8.26 ms, `mc-brifold` 6.52 ms, `mc-jointhread` 2.79 ms, `mc-chains` 0.54 ms.
   - `edgespec` also runs standalone (`2.4%–2.9%` of `*pipeline*`), so cuts in `edgespec.rs` hit **~4%–5%** of `*pipeline*` combined.
   - `PLIRON_TRACE=pliron::edgespec=info PLIRON_STEPCACHE=0` baseline (`true_8fc4540a.dylib`):
     - `num-bigint` (`103.24 ms`): `plans` **58.35 ms (56.5%)**, `deadbits+tail` **25.64 ms (24.8%)**, `splices` **18.02 ms (17.5%)**, `setup` 1.05 ms, `apply` 0.18 ms.
     - `syn` (`324.74 ms`): `plans` **171.50 ms (52.8%)**, `deadbits+tail` **93.92 ms (28.9%)**, `splices` **55.41 ms (17.1%)**, `setup` 2.99 ms, `apply` 0.92 ms.
     - `regex-automata` (`307.10 ms`): `plans` **163.37 ms (53.2%)**, `deadbits+tail` **93.58 ms (30.5%)**, `splices` **46.17 ms (15.0%)**, `setup` 3.33 ms, `apply` 0.66 ms.
2. **Note on `proots::key_of` / `paramize` / `vhn`:**
   - In the `num-bigint` `samply` profile (`target/tmp/nb_mc_prof.json.gz`), those functions had only tiny sample counts (`key_of`: 6, `paramize`: 4, `vhn`: 2), and `paramize` only inserts into `memo` for `Key::A`/`Key::N` so leaves do not allocate. They were left untouched in this round; a larger `syn`-specific `proots` profile is the right next check if further `ifconv2`/`sameargs` work is wanted.

## Byte-Identical Waste Cuts Implemented

1. **`pliron-clif-opt/src/edgespec.rs`:**
   - **`pure_blocks`:** replaced `FxHashSet<Block>` with `SecondaryMap<Block, bool>` in `W::pure`, `plan`, and `run`.
   - **`plan` early exits:** for `InstructionData::Jump`, return `None` immediately when `d == p || !pure_blocks[d]` (skips `call_parts`, `args.clone()`, `Skip`, `w.resolve`, and `cone_ok`, since `d2 != d` is always false). For opaque `InstructionData::Brif`, return `None` only when *both* arms fail `b != p && pure_blocks[b]` (preserving the existing subtle interaction where `cone_ok` returning `false` on `cone.order.len() > 64` aborts threading of the sibling arm via `thread(blocks[0])?`).
   - **`deadbits`:** early-return `0` when no block has a scalar-int block param (`bits(func, p).is_some()`); replace `demand(...) -> Vec<u64>` with `demand_into(func, i, out_need, &mut ds)` reusing `ds: Vec<u64>` and `av: Vec<Value>`; replace `need: FxHashMap<Value, u64>` with dense `Vec<u64>` and `seen_inst: FxHashSet<Inst>` with `SecondaryMap<Inst, bool>`; drop the temporary `exception_tables[et].items()` `.collect::<Vec<_>>()`.
   - **`splices`:** move `params.to_vec()` past `num_block_params == 0`, `Brif`, and `pure_op` checks; reuse `env`, `rpjs`, `args_buf`, and `es_buf` across blocks and incoming edges; move `jdefs` construction after `if decided.is_empty() { continue; }`.
2. **`pliron-clif-opt/src/jumpthread.rs` (`rebind_exports`):**
   - Reuse `quals`, `qual`, and `exports` across blocks `y`.
   - Move `exports` construction after `if quals.is_empty() { continue; }`.
   - Iterate `branch_destination(...)` directly instead of calling `.to_vec()`.

## Verification

Dylibs (release profile, macOS arm64, both cleanly built from `8fc4540a`):
- `HEAD` (`8fc4540a`): `sha256 7b0a4e36e56c423867ae03c7085e2bf07fc0f170c3e88620beb1f7d36d8fe82c`
- `NEW` (`8fc4540a` + cuts): `sha256 89341fdf661f390d88a9589304404b0d91624c77b41d1bdb4a39a588f32f7b73`

### Instruction Identity (`llvm-objdump -d --no-show-raw-insn`, archive headers stripped)

| crate | symbols (HEAD / NEW) | diffs |
|---|---:|---:|
| `kernels` | 95 / 95 | 0 |
| `serde-json` | 228 / 228 | 0 |
| `num-bigint` | 204 / 204 | 0 |
| `syn` | 2,091 / 2,091 | 0 |
| `regex-automata` | 1,529 / 1,529 | 0 |
| `serde-derive` | 2,521 / 2,521 | 0 |

**Total: 0 diffs across 6,668 symbols.**

### Sub-Phase Trace Delta (`PLIRON_TRACE=pliron::edgespec=info,pliron::jumpthread=info PLIRON_STEPCACHE=0`)

| crate | `edgespec` `plans` | `deadbits+tail` | `splices` | `edgespec` TOTAL | `mc-rebind` | `mergechain` TOTAL |
|---|---:|---:|---:|---:|---:|---:|
| `num-bigint` | 58.35 → 37.48 ms (**-35.8%**) | 25.64 → 14.32 ms (**-44.2%**) | 18.02 → 14.39 ms (**-20.1%**) | 103.24 → 67.41 ms (**-34.7%**) | 7.71 → 6.09 ms (**-21.1%**) | 89.88 → 66.88 ms (**-25.6%**) |
| `syn` | 171.50 → 124.70 ms (**-27.3%**) | 93.92 → 53.87 ms (**-42.6%**) | 55.41 → 47.87 ms (**-13.6%**) | 324.74 → 230.17 ms (**-29.1%**) | 30.20 → 24.15 ms (**-20.0%**) | 442.24 → 392.44 ms (**-11.3%**) |
| `regex-automata` | 163.37 → 115.58 ms (**-29.3%**) | 93.58 → 53.80 ms (**-42.5%**) | 46.17 → 45.62 ms (-1.2%) | 307.10 → 219.00 ms (**-28.7%**) | 27.19 → 22.31 ms (**-17.9%**) | 345.38 → 286.44 ms (**-17.1%**) |

### 5-Pair Interleaved Timing (`PLIRON_TIMING=1 PLIRON_STEPCACHE=0`, load avg 8.62)

| crate | `mergechain` `min` (`med`) | `edgespec` `min` (`med`) | `jumpthread` `min` (`med`) | `*pipeline*` `min` (`med`) |
|---|---:|---:|---:|---:|
| `kernels` | 11.7 → 8.9 ms (**-24.16%**) / (-26.85%) | 10.9 → 8.2 ms (**-24.91%**) / (-32.17%) | 40.3 → 40.6 ms (+0.56%) / (-15.36%) | 372.1 → 371.2 ms (-0.24%) / (-14.12%) |
| `serde-json` | 23.5 → 18.6 ms (**-21.16%**) / (-20.62%) | 20.0 → 15.1 ms (**-24.68%**) / (-21.92%) | 61.6 → 63.2 ms (+2.50%) / (+3.80%) | 697.4 → 707.7 ms (+1.47%) / (+0.21%) |
| `num-bigint` | 72.2 → 51.2 ms (**-29.10%**) / (-31.02%) | 57.7 → 40.2 ms (**-30.28%**) / (-35.73%) | 192.2 → 201.1 ms (+4.64%) / (-12.87%) | 2090.3 → 2038.9 ms (-2.46%) / (-8.52%) |
| `syn` | 203.3 → 166.2 ms (**-18.26%**) / (-27.60%) | 194.6 → 130.0 ms (**-33.16%**) / (-24.38%) | 632.9 → 635.0 ms (+0.34%) / (+3.26%) | 7275.4 → 7364.8 ms (+1.23%) / (+1.02%) |
| `regex-automata` | 217.3 → 152.6 ms (**-29.76%**) / (-27.82%) | 175.0 → 132.2 ms (**-24.50%**) / (-22.09%) | 602.6 → 574.2 ms (-4.72%) / (+1.06%) | 7735.4 → 7167.7 ms (-7.34%) / (+7.15%) |
| `serde-derive` | 166.0 → 125.2 ms (**-24.57%**) / (-20.37%) | 140.0 → 108.6 ms (**-22.43%**) / (-20.55%) | 422.5 → 440.7 ms (+4.30%) / (+0.37%) | 5764.3 → 5719.4 ms (-0.78%) / (-0.94%) |

Every crate (6/6) improved cleanly on both `mergechain` (**-18.3% to -29.8% min**, **-20.4% to -31.0% med**) and `edgespec` (**-22.4% to -33.2% min**, **-20.6% to -35.7% med**), saving ~102 ms min on `syn`, ~108 ms min on `regex-automata`, and ~72 ms min on `serde-derive` across the two invocations combined (~1.1%–1.8% of `*pipeline*`).

### Unit Tests & Gate

- `cargo test -p pliron-clif-opt --lib -- edgespec jumpthread`: 11/11 passed.
- macOS ARM64 gate (`harness/gate.py --skip debuginfo`): **passed — 159/159 jobs in 243.2s** (incl. `unit`, `unit:waffle`, `wasm_smoke`, `fuzzreg`, `rafuzz`, `edgespec`).
- x64 (`big-vps`): deferred to coordinator (host saturated).
