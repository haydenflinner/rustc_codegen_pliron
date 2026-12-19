# 2026-12-19: Cross-Run `PLIRON_STEPCACHE=1` Hit-Rate, Byte-Identity, and CMP-Ceiling Audit

Measured on `big-vps` (x86-64) with `lib_memsiz.so` (`b2cd531e`, includes `bd2c4bec` stepcache soundness fixes), `PLIRON_STEPCACHE_MB=0` (uncapped), across `rust-json` (`serde` + `serde_json`), `pulldown-cmark`, `regex`, `rust-html-rewriter`, and `syn` (`--features full`). Note `rust-html-rewriter` hit a live `PLIRON_STEPCACHE=1` ICE (2/3 runs; see Blocker below).

## Verdict

**High-value structural CMP lever — NOT ready for default-on until the `rust-html-rewriter` `wild data ref` ICE is fixed and `git HEAD` is dropped from `PLIRON_BUILD_ID`.**

- On **clean same-crate & single-file-edit rebuilds** (CI, fresh `target-dir`, feature/profile matrices): **`97.4%–100.0%` hit rates** deliver **`−23.7%` to `−39.5%` total `user+sys` CPU** (`−18.0%` to `−38.1%` wall) with **100% byte-identical outputs**.
- On **unrelated cross-crate builds**: hit rate is modest (**`2.8%–17.3%`**), mostly shared std/helper/leaf bodies.
- **Real blocker found**: `rust-html-rewriter` crashed 2/3 times under `PLIRON_STEPCACHE=1` with `thread 'opt cgu.09' panicked at vendor/cranelift-object/src/backend.rs:785:25: wild data ref dataid76 ns1` (the exact 2026-12-16 cross-shape crash-hunt diagnostic).
- **`PLIRON_BUILD_ID` over-invalidation**: `git rev-parse HEAD` in `pliron-clif-opt/build.rs` wipes the cache on **121/200 (60.5%)** of recent `origin/main` commits that do **not** touch any `stepcache` compiler input.

## 1. Same-Crate Cold vs Warm (Isolated Cache per Crate)

### Clean CPU & wall (`NO PLIRON_MCPROF`, `user+sys` seconds)

| Crate | `nocache` CPU (wall) | `cold` CPU (wall) | Cold tax | `warm` CPU (wall) | **Warm vs `nocache`** | Cache size (`pipe/*.bin`) | Byte-identical |
|---|---:|---:|---:|---:|---:|---:|---|
| `rust-json` (`serde`/`serde_json`) | 26.66s (15.60s) | 26.60s (13.68s)* | — | 20.35s (12.79s) | **−23.7% CPU (−18.0% wall)** | 16.4 MiB (724) | **True** (ELF + `.text`) |
| `pulldown-cmark` | 16.78s (9.07s) | 16.05s (5.60s)* | — | 10.15s (6.09s) | **−39.5% CPU (−32.9% wall)** | 12.5 MiB (459) | **True** (ELF + `.text`) |
| `regex` | 40.72s (19.85s) | 40.69s (16.53s)* | — | 25.39s (12.28s) | **−37.6% CPU (−38.1% wall)** | 34.2 MiB (1,538) | **True** (ELF + `.text`) |
| `syn` (`--features full`) | 46.73s (30.19s) | 48.21s (32.22s) | +3.2% | 28.38s (20.25s) | **−39.3% CPU (−32.9% wall)** | 47.3 MiB (2,641) | **True** (`libsyn.rlib`) |
| `rust-html-rewriter` | — | **ICE (2/3)** | — | — | — | — | `wild data ref dataid76 ns1` |

\*`cold` rows for the 3 sightglass apps are from run 1 (`PLIRON_MCPROF=1`, loadavg `8.8`); `nocache` and `warm` are from the clean paired run 2 (`NO MCPROF`, loadavg `17.8–23.5`). Run 1 `PLIRON_MCPROF=1` warm runs agreed: `rust-json` `23.50s → 19.35s` (**−17.7%**, cold `26.60s` `+13.2%`), `pulldown-cmark` `17.11s → 9.27s` (**−45.8%**), `regex` `43.02s → 23.02s` (**−46.5%**).

Byte-identity SHA-256 checks:
- `syn` `release/libsyn.rlib`: `nocache == cold == warm == e8514adef4446b3e0d33ce12660eab5bbb979f346788157b89b9ac48e7f249d7` (verified separately after fixing the glob from `deps/libsyn-*.rlib`).
- `rust-json`, `pulldown-cmark`, `regex`: `nocache == cold == warm` on **both** full linked ELF and `.text` binary (`a7c410a39700…`, `91795c7cc0a0…`, `98add4543d9c…`).

### `PLIRON_MCPROF=1` warm hit breakdown (run 2 for `syn`, run 1 for sightglass)

| Crate | `hits` | `new_files` | Hit rate | `lookup` | `read` | `decode` | `apply` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `rust-json` | 724 | 0 (724 total) | **100.0%** | 949 ms | 304 ms | 141 ms | 102 ms |
| `pulldown-cmark` | 470 | 0 (459 total) | **100.0%** | 624 ms | 55 ms | 170 ms | 64 ms |
| `regex` | 1,615 | 0 (1,538 total) | **100.0%** | 3,571 ms | 1,579 ms | 513 ms | 295 ms |
| `syn` (`--features full`) | 2,799 | 6 (2,641 total) | **99.8%** | 4,725 ms | 521 ms | 1,037 ms | 629 ms |

*(Note: `mcprof`'s `record=Nx` counter tracks `pliron_cfg::RECORD_COUNT` env reads, not cache misses. True hit rate above uses `hits / (hits + new_pipe_files)`.)*

## 2. Cross-Crate Shared Cache (`rust-json → syn → pulldown-cmark → regex → rust-html-rewriter`)

| Step | CPU | `hits` | `new_files` | Hit rate | Total cache (`pipe/*.bin`) |
|---|---:|---:|---:|---:|---:|
| 1. `rust-json` | 28.29s | 21 | 724 | 2.8% (intra-compile) | 16.4 MiB (724) |
| 2. `syn` (`--features full`) | 50.89s | 163 | 2,636 | **5.8%** | 63.7 MiB (3,360) |
| 3. `pulldown-cmark` | 17.16s | 84 | 402 | **17.3%** | 75.1 MiB (3,762) |
| 4. `regex` | 44.61s | 165 | 1,506 | **9.9%** | 109.0 MiB (5,268) |
| 5. `rust-html-rewriter` | **FAIL (101)** | — | — | — | `wild data ref dataid76 ns1` |

Cross-crate reuse across unrelated apps is modest (`5.8%–17.3%`), confirming the cache's real payoff is **repeated compiles of the same crate/workspace** (CI, bisect, feature matrices, clean rebuilds), not unrelated projects.

## 3. Single-File Edit Rebuilds (Fresh `target-dir`, Warm Shared Cache)

| Edit | `nocache` CPU | `warm` CPU | Speedup | `hits` | `new_files` | Hit rate | Byte-identical |
|---|---:|---:|---:|---:|---:|---:|---|
| `rust-json` `main.rs` comment | 25.96s | 19.10s | **−26.4%** | 738 | 20 | **97.4%** | **True** (`.text`) |
| `rust-json` `main.rs` +1 `pub fn` | 24.60s | 18.52s | **−24.7%** | 738 | 20 | **97.4%** | **True** (`.text`) |
| `syn` `src/expr.rs` comment | 44.55s | 26.97s | **−39.5%** | 2,798 | 6 | **99.8%** | unverified* |
| `syn` `src/expr.rs` +1 `pub fn` | 45.16s | 28.51s | **−36.9%** | 2,803 | 1 | **100.0%** | unverified* |

*\*`sc_audit2.py` globbed `release/deps/libsyn-*.rlib` (missing `release/libsyn.rlib`), so edit-run `syn` byte identity printed `NONE == NONE`; standalone `syn` `release/libsyn.rlib` was verified byte-identical separately above.*

## 4. Key Invalidation Audit (What Over-Invalidates vs Correctly Invalidates)

### `pliron-clif-opt/build.rs` (`PLIRON_BUILD_ID`)
Across the last **200 commits on `origin/main`**:

| Category | Commits | Share | Should invalidate `stepcache`? |
|---|---:|---:|---|
| `git rev-parse HEAD` (current `build.rs`) | 200 / 200 | **100.0%** | — |
| Touches `pliron-clif-opt/src`, `pliron-cfg/src`, `vendor/cranelift-codegen{,-meta}/src`, or `Cargo.lock` | 79 / 200 | **39.5%** | **YES (sound & required)** |
| **Over-invalidated by `git HEAD` alone** | **121 / 200** | **60.5%** | **NO** |
| — docs / bench / harness / tests only | 71 / 200 | 35.5% | NO |
| — `ir-opt` / `lower` / `src/` / `wasm` / `regalloc2` only | 42 / 200 | 21.0% | **NO** (strictly outside `CLIF_in → CLIF_out`: upstream changes already alter `cur_hash`/`fnh` when they affect a function; downstream changes run *after* `stepcache`) |
| — other non-`.rs`/`.isle` files | 8 / 200 | 4.0% | Mostly no (except `Cargo.toml` / `build.rs`!) |

Recommended `build.rs` fix (keep soundness, eliminate 60.5% over-invalidation):
- **Remove** `git rev-parse HEAD` from `PLIRON_BUILD_ID` (it also lacks `cargo:rerun-if-changed=../.git/HEAD`, so incremental builds don't even bump it consistently).
- **Add** `pliron-clif-opt/Cargo.toml`, `pliron-cfg/Cargo.toml`, and `pliron-clif-opt/build.rs` to the content hash (so feature-flag or build-script changes still invalidate soundly).

### `fn_inputs` (`pliron-clif-opt/src/stepcache.rs:840-952`)
- **Confirmed over-invalidation**: `p.verify_full` (line 932) is diagnostic-only yet splits keys — toggling `PLIRON_VERIFY=full` on `rust-json` produced **`hits=22, new_files=724`** (0% reuse from the normal cache). `p.dump` likewise only gates diagnostics.
- **Correctly invalidates**: `nonnull`, `frozen`, `noalias`, `scoped_na`, `deref`, `nowrite`, `call_frozen`, `scoped`, `invariant`, `operand_frozen`, `block_region`, `region_parent`, `lifetimes`, `nocap`, `vfacts.range`/`nw`, `nounwind`, `wclean`, `region_nn`, `edge_kills`, `prof`, `Canon(fname)`, `tcfg`, `target`, `simd`, `cmp64`, `has_eh`, `unopt`, `dbg_slots`, `isa.flags()`, `isa_flags_hash_key()`, and `endianness`.

## 5. Live Blocker ICE: `rust-html-rewriter` (`wild data ref dataid76 ns1`)

Two of three `PLIRON_STEPCACHE=1` builds of `rust-html-rewriter` panicked identically (once passing when `PLIRON_MCPROF=1` altered scheduling):

```text
thread 'opt cgu.09' panicked at vendor/cranelift-object/src/backend.rs:785:25:
wild data ref dataid76 ns1
```

Primary code suspect: `uen_remaps` (`pliron-clif-opt/src/stepcache.rs:421-432`) returns `Some(Vec::new())` (verbatim, no remap) when `names.is_empty()` and `p.uen_syms.is_empty()`, even if `params.user_named_funcs()` holds non-empty `ns1` `DataId` entries — so a data-only CGU can install a producer CGU's raw `dataid76` index into `cgu.09`. `PLIRON_STEPCACHE=1` must stay default-off until this is fixed with a regression test.
