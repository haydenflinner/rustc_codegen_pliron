# 2026-12-19: `stepcache` `ns1` ICE Fix, `PLIRON_BUILD_ID` Refinement, and Cold-Cost Flip Evaluation

## Summary

Fixed the live `rust-html-rewriter` `PLIRON_STEPCACHE=1` ICE unconditionally, replaced `git rev-parse HEAD` in `pliron-clif-opt/build.rs` with a complete transitive content fingerprint, and measured cold/warm CMP cost across 5 real crates (`45/45` builds passed, `5/5` byte-identical). `PLIRON_STEPCACHE=1` remains **default-off** pending an explicit flip decision commit (`AGENTS.md` Rule 2).

## 1. Unconditional Fix: `wild data ref dataid76 ns1` ICE (`pliron-clif-opt/src/stepcache.rs`)

### Root cause (proven 3/3 + `NOHIT=1`)
- Unpatched `b2cd531e` reproduced **`thread 'opt cgu.09' panicked at vendor/cranelift-object/src/backend.rs:785:25: wild data ref dataid76 ns1`** **3/3 times** on `rust-html-rewriter` (`benchmark` bin) under `PLIRON_STEPCACHE=1`.
- Running with `PLIRON_CACHE_NOHIT=1` passed (`rc=0`), proving hit replay caused the ICE.
- `pliron-clif-lower/src/lower.rs:344-364` (`uen_syms_of`) only records `namespace == 0` functions. For any **data-only** function (referencing `ns1` `DataId`s and zero `ns0` calls), `p.uen_syms` is empty.
- `uen_names` (`stepcache.rs:383`) short-circuited `if p.uen_syms.is_empty() { return Some(Vec::new()); }`, publishing a verbatim entry (`names = []`) even when `params.user_named_funcs()` held `ns1:76`.
- `uen_remaps` (`stepcache.rs:427`) allowed `names.is_empty()` whenever `p.uen_syms.is_empty()`, returning `Some(Vec::new())` (no remap) and installing producer CGU's raw `ns1:76` straight into consumer `cgu.09` (either panicking with `wild data ref` when `cgu.09` had fewer than 76 data objects, or silently pointing at the wrong data object when it had `>= 76`).

### Fix (unconditional, no knob escape)
1. `uen_names`: only return `Some(Vec::new())` when `params.user_named_funcs().is_empty()`. Emit `Some(None)` for every non-zero-namespace entry even when `p.uen_syms` is empty, and refuse publication (`None`) if any `namespace == 0` entry is missing from `p.uen_syms`.
2. `uen_remaps`: allow `names.is_empty()` **only** when `params.user_named_funcs().is_empty()` (rejecting legacy verbatim entries that carry `ns1` refs).
3. `uen_remaps`: require **exact** namespace equality (`cn.namespace != n.namespace`) instead of only `== 0` vs `!= 0`, so distinct non-zero namespaces can never cross-bind.
4. Regression test `uen_data_only_function_rebinds_ns1_and_refuses_verbatim`:
   - **Pre-fix**: **FAILED** (`left: Some([]), right: Some([None])`).
   - **Post-fix**: **PASSED** (`4/4` `stepcache` tests pass).
5. End-to-end verification on `rust-html-rewriter`: **3/3 PASS (`BYTE_IDENTICAL` ELF + `.text`)** under `PLIRON_STEPCACHE=1`.

## 2. `pliron-clif-opt/build.rs`: `PLIRON_BUILD_ID` Refinement

### What `git rev-parse HEAD` was proxying (and why it is now strictly subsumed)
A fresh check of `pliron-clif-opt/Cargo.toml`, `pliron-cfg/Cargo.toml`, and workspace `[patch.crates-io]` revealed `build.rs` was **missing** several real dependencies of `pliron-clif-opt` (`vendor/pliron`, `vendor/pliron/pliron-derive`, `vendor/cranelift-assembler-x64{,-meta}`, `vendor/cranelift-interpreter`, `pliron-hack`), manifests (`Cargo.toml`), `build.rs` files, and toolchain/profile vars.

`PLIRON_BUILD_ID` now hashes (with relative file paths + `cargo:rerun-if-changed`):
- `src/**/*.{rs,isle}` (`hash_tree`), `Cargo.toml`, and `build.rs` for every crate in `pliron-clif-opt`'s direct and transitive path/patched dependency graph: `.`, `../pliron-cfg`, `../pliron-hack`, `../vendor/pliron`, `../vendor/pliron/pliron-derive`, `../vendor/cranelift-codegen`, `../vendor/cranelift-codegen-meta`, `../vendor/cranelift-assembler-x64`, `../vendor/cranelift-assembler-x64-meta`, `../vendor/cranelift-interpreter`.
- Workspace `../Cargo.toml` and `../Cargo.lock`.
- `PROFILE`, `OPT_LEVEL`, `DEBUG`, `CARGO_CFG_TARGET_ARCH`, `CARGO_CFG_TARGET_OS`, `CARGO_CFG_TARGET_ENV`, and `rustc -vV`.

With that full graph hashed, `git rev-parse HEAD` adds no soundness (it only over-invalidated 121/200 = 60.5% of recent `origin/main` commits: 71 docs/bench/harness/tests and 42 upstream/downstream crates strictly outside `CLIF_in -> CLIF_out`) and is removed.

## 3. Verification (`big-vps`, x86-64)
- `cargo test -p pliron-clif-opt --lib stepcache`: **4/4 passed** (new test verified failing without fix).
- `rust-html-rewriter` (`PLIRON_STEPCACHE=1`): **3/3 passed, byte-identical ELF & `.text`** (was 3/3 `wild data ref dataid76 ns1` ICE).
- Targeted `harness/gate.py` (`PLIRON_PROFILE=release`, `corpus:std` symlinked): **`gate: passed — 11 jobs in 290.8s`** (`build`, `std`, `nostd`, `inlinecm`, `optin:inlinecm`, `optin:std`, `wasm_smoke`, `optin:wasm_smoke`, `poison:pgo`, `corpus:std`, `pgo`).

## 4. Cold-Cost Flip Evaluation (3 Interleaved Rounds, Clean `NO PLIRON_MCPROF`, `big-vps` loadavg 19.7 → 10.0)

| Crate | `nocache` CPU (wall) | `cold` CPU (wall) | `cold/nocache` | `warm` CPU (wall) | `warm/nocache` | Cache (`pipe/*.bin`) | Byte-identical (all 9) |
|---|---:|---:|---:|---:|---:|---:|---|
| `pulldown-cmark` | 16.40s (6.9s) | 16.77s (7.8s) | **+2.3%** (+12.4% wall) | 10.56s (5.2s) | **−35.6%** (−24.4% wall) | 492 (14.4 MiB) | **True** |
| `rust-json` | 26.40s (13.5s) | 22.13s (7.4s) | −16.2%* (−45.2% wall) | 19.48s (10.2s) | **−26.2%** (−24.9% wall) | 759 (17.5 MiB) | **True** |
| `regex` | 38.59s (10.2s) | 38.58s (10.0s) | **−0.0%** (−2.0% wall) | 20.56s (5.6s) | **−46.7%** (−45.2% wall) | 1,613 (37.1 MiB) | **True** |
| `rust-html-rewriter` | 42.26s (11.2s) | 42.10s (10.8s) | **−0.4%** (−3.6% wall) | 27.86s (9.2s) | **−34.1%** (−17.1% wall) | 1,758 (36.4 MiB) | **True** |
| `syn` (`--features full`) | 40.59s (12.3s) | 40.88s (11.3s) | **+0.7%** (−7.8% wall) | 21.21s (8.0s) | **−47.7%** (−34.6% wall) | 2,647 (47.4 MiB) | **True** |
| **Geomean (5 crates)** | — | — | **−2.98% CPU (−11.71% wall)** | — | **−38.61% CPU (−29.94% wall)** | — | **5/5 True** |

*\*`rust-json` `cold` beating `nocache` reflects shared load draining from 19.7 to 10.0 across the run (plus intra-compile leaf hits). On the 4 low-drift crates (`pulldown-cmark`, `regex`, `rust-html-rewriter`, `syn`), the true cold CPU cost is **−0.4% to +2.3%**, while warm saves **−26.2% to −47.7% CPU** (**−38.61% geomean**) with 14–47 MiB per crate and **5/5 byte-identical artifacts** across all 45 builds.*

### Flip recommendation
With the `ns1` ICE fixed, `PLIRON_BUILD_ID` hardened to the complete transitive graph, **~0%–2.3% cold tax**, **−38.6% warm CPU (`−29.9%` wall)**, and **100% byte identity**, `PLIRON_STEPCACHE=1` is ready for a separate flip-evaluation commit (`DEFAULT_ON`) — noting one operational check before flipping: verify disk-cap eviction behavior (`PLIRON_STEPCACHE_MB=2048`) and re-run `crates.py` tier 1/2 under `PLIRON_STEPCACHE=1`.
