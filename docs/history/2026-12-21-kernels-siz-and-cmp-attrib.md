# `kernels` `SIZ` (`1.1913x`) & `CMP` (`1.407x`) Full Decomposition at `a3e55df0` (2026-12-21)

Clarification on metric: in [`2026-12-21-quiet-hours-baseline-a3e55df0.md`](2026-12-21-quiet-hours-baseline-a3e55df0.md), **`kernels` `1.407x` is `CMP` (compile time, `372ms` vs `264ms`)**, not `SIZ`. On `SIZ`, `kernels` is **`1.1913x`** (`35,104` vs `29,468 B`, `+5,636 B`); the worst `SIZ` ratios in `ctime-v3` are `serde-json` (`1.3839x`) and `num-bigint` (`1.3811x`). Both `kernels` axes are decomposed below.

Build provenance (macOS ARM64, `a3e55df0`):
- `target/release/librustc_codegen_pliron.dylib`: sha256 `038d563cd73b24b17bea42d6b7b1d02ee7ef48784c17cf6d658099ac39eea1fd`.

## 1. `kernels` `SIZ` decomposition (`35,104` vs `29,468 B`, `+5,636 B`, `1.1913x`)

Exact Mach-O `__text` symbol matching (`LLVM 29,468 == 29,468 B`, `pliron 35,104 == 35,104 B`):
- Shared (`55` symbols): LLVM `23,056 B` → pliron `25,852 B` (`+2,796 B`)
- pliron-only (`40` symbols): `9,252 B` (led by `RawTable::reserve_rehash 2,208 B`, `k_strwork::repeat 1,056 B`, `small_sort_general 576 B`, `sort8_stable 496 B`)
- LLVM-only (`12` symbols): `6,412 B` (led by `strwork::run 980 B`, `chars_ascii::run 812 B`, `parse_only::run 604 B`, `hmget::run 552 B`, `tokenize::run 392 B`)

### Exact `__text` knob ablation

| Knob | `__text` B | Δ vs HEAD | % of `+5,636 B` gap | Ratio vs LLVM |
|---|---:|---:|---:|---:|
| HEAD (`a3e55df0`) | `35,104` | `+0` | `0.0%` | `1.1913x` |
| **`PLIRON_PUNROLL=0`** | **`33,920`** | **`-1,184`** | **`21.0%`** | `1.1511x` |
| **`PLIRON_UNROLL=0`** | **`34,000`** | **`-1,104`** | **`19.6%`** | `1.1538x` |
| **`PLIRON_BCHECK=0`** | **`34,256`** | **`-848`** | **`15.0%`** | `1.1625x` |
| `PLIRON_BCHECK_MAX_BODY=16` | `34,320` | `-784` | `13.9%` | `1.1647x` |
| `PLIRON_MEMFAST=0` | `34,512` | `-592` | `10.5%` | `1.1712x` |
| `PLIRON_TAILDUP=0` | `34,796` | `-308` | `5.5%` | `1.1808x` |
| `PLIRON_EPIMERGE=2` | `35,008` | `-96` | `1.7%` | `1.1880x` |
| `PLIRON_MEMFAST_SMALLFN=0` | `35,104` | `+0` | `0.0%` | `1.1913x` |
| `PLIRON_LOOPVEC=0` | `35,104` | `+0` | `0.0%` | `1.1913x` |
| `PLIRON_UNSWITCH=0` | `35,104` | `+0` | `0.0%` | `1.1913x` |
| `PLIRON_INLINE_TWOPASS=0` | `35,120` | `+16` | — | `1.1918x` |
| `PLIRON_SLP=0` | `35,192` | `+88` | — | `1.1942x` |
| `PLIRON_INLINE_GROWTH=320` | `35,232` | `+128` | — | `1.1956x` |
| `PLIRON_IFCONV=0` | `35,504` | `+400` | — | `1.2048x` |
| `PLIRON_JUMPTHREAD=0` | `35,575` | `+471` | — | `1.2072x` |
| `PLIRON_COLDCOPY=0` | `35,792` | `+688` | — | `1.2146x` |
| `PLIRON_INLINE_TWOPASS_FANIN=0` | `36,112` | `+1,008` | — | `1.2255x` |
| `PLIRON_LOOPROT=0` | `36,320` | `+1,216` | — | `1.2325x` |
| `PLIRON_SROA=0` | `37,792` | `+2,688` | — | `1.2825x` |

### Top shared bloaters & wins (attributed)

| Symbol | LLVM B | pliron B | Δ | Root mechanism |
|---|---:|---:|---:|---|
| `_k_tokenize` | `176` | `1,216` | `+1,040` | Inlined `tokenize::run` (`392 B` out-of-line in LLVM) + `MEMFAST` (`-160 B`) |
| `HashMap::with_capacity_and_hasher` | `344` | `1,056` | `+712` | Inliner boundary (`RandomState::new` / `thread_local`) |
| `hmget::setup` | `288` | `912` | `+624` | Inlined `thread_local::Storage::lazy` + `panic_access_error` (LLVM calls `hashmap_random_keys`, `82` insns / `3` branches vs `237` insns / `13` branches) |
| `sieve::sieve` | `292` | `912` | `+620` | **`BCHECK` (`-368 B`)** + `PUNROLL` (`-48 B`) |
| `ipnsort` | `308` | `912` | `+604` | **`PUNROLL` (`-576 B`, `912 -> 336 B`, nearly exact match to LLVM `308 B`)** |
| `small_sort_network` | `1,412` | `1,856` | `+444` | `MEMFAST` (`-48 B`) + residual codegen |
| `_k_matmul_prep` | `196` | `624` | `+428` | **`BCHECK` (`-192 B`)** |
| `hashmap::run` | `1,100` | `1,488` | `+388` | Residual inlining/codegen |
| `nbody::advance` | `1,504` | `1,888` | `+384` | **`UNROLL` (`-1,296 B`, `1,888 -> 592 B`)** + `PUNROLL` (`-320 B`) |
| `_k_contains_rng` | `4,836` | `752` | **`-4,084`** | Win over LLVM (`0.16x`) |
| `_k_sortw` | `2,016` | `464` | **`-1,552`** | Win over LLVM (`0.23x`) |

Verdict: **every single mechanism in `kernels` is the exact same genus** already mapped across `ctime-v3` (`PUNROLL`, `UNROLL`, `BCHECK`, `MEMFAST`, `TAILDUP`, and inliner boundaries around `thread_local`/`RandomState`). Zero new mechanisms and zero bugs — the entire `ctime-v3` `SIZ` suite is now attributed end-to-end.

## 2. `kernels` `CMP` decomposition (`1.407x`, `372ms` vs `264ms`)

`PLIRON_TIMING=1` on `cgu.2` (largest CGU):
- `*pipeline*`: `53.7ms`, dominated by **`jumpthread` (`14.4ms`, `26.8%`)**, `loadfwd` (`2.3ms`), `ifconv2` (`2.1ms`), `clifpeep` (`1.4ms`), `egraph` (`1.4ms`), `edgespec` (`1.2ms`), `mergechain` (`1.1ms`), `vrp` (`1.1ms`), `scopedfwd` (`1.0ms`).
- `*compile*`: `9.7ms` (Cranelift `Egraph` `5.0ms`, `CFG` `4.2ms`, `Compilation passes` `3.8ms`, `Regalloc` `2.7ms`, `Domtree` `2.4ms`, `VCode emission` `1.4ms`).

## 3. `big-vps` status

Re-checked twice during this task:
- `08:42:17 UTC`: load `5.59 / 6.17 / 11.20` (`6` cores pinned at `99%`: `lina`, `min`, `4x rustc`).
- `08:43:07 UTC`: load `5.98 / 6.19 / 10.94` (`6` cores pinned at `98.3–99.4%`: `lina`, `min`, `4x rustc`).

Still heavily saturated, so the deferred x86-64 `appbench-w11` CMP and `ACAP=1` vs `8` re-measurements remain waiting for an idle `big-vps` window.
