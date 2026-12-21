# `PLIRON_EPIMERGE=2` vs `5` on `rust-protobuf` & `bcheck` Tight Region (2026-12-21)

Follow-up to [`2026-12-21-epimerge5-and-taildup-verdict.md`](2026-12-21-epimerge5-and-taildup-verdict.md).
Two questions:
1. Is `rust-protobuf`'s `+1.0%` wall delta under `PLIRON_EPIMERGE=2` (vs `5`) placement noise or a real hot-path cost? (And does `fib` still regress under `=2`?)
2. Follow-up on `serde_json::error::make_error`'s `bcheck` self-re-versioning (`17 -> 21` loops, `+1,056 B`).

Build provenance (macOS ARM64, `5baef89c`):
- `target/release/librustc_codegen_pliron.dylib`: sha256 `47aab1f7e7ac0042242e5c8d5993af923de4d003449e7d42c479d9061c5929e4` (Dec 21 02:29).

## 1. Verdict on `PLIRON_EPIMERGE=2` (and `=3`): KEEP `PLIRON_EPIMERGE=5` default

`PLIRON_EPIMERGE=2` causes a **real** runtime regression on `rust-protobuf`, not placement noise. `PLIRON_EPIMERGE=3` (hosting the shared epilogue at the hottest `return` by `block_freq`) is also a real loss.

### `harness/placement.py` on `rust-protobuf` (4 phases `p0,p12,p24,p36` + random function order, 8 rounds)

Base (`em5`): cycles copy 0 `28.0M`, range over copies `[-0.44..+0.78]`, instructions range `[-0.04..+0.30]` (load average `10.7` on 14 CPUs).

| Candidate | Cycles copy 0 | Cycles median over copies | Cycles paired (n=4) | Insn median | Insn paired (n=4) | Verdict |
|---|---:|---:|---|---:|---|---|
| `em2` (`=2`) | `+0.93%` | **`+1.13%`** (own range `[-0.84..+0.25]`) | **`+0.762%`** `[+0.305..+1.742]` | `+0.155%` | **`+0.145%`** `[+0.081..+0.187]` | **REAL loss** |
| `em3` (`=3`) | `+2.04%` | **`+1.81%`** (own range `[-0.56..+0.43]`) | **`+2.016%`** `[+0.452..+2.273]` | `+0.129%` | **`+0.142%`** `[+0.025..+0.183]` | **REAL loss** |

Note on single-placement noise: a single-placement `ab.py --prof --rounds 10` run on the same commit reported `em2 0.986x` wall / `0.992x` cyc and `em3 0.973x` wall / `0.971x` cyc — completely inverted relative to the 4-phase placement verdict above.

### Native kernels (`harness/placement.py kernels`, 4 copies, `--wall`, 5 rounds)

| Kernel | `em2` insn/op paired | `em2` cyc/op paired | `em2` wall median |
|---|---:|---:|---:|
| `fib` | `+0.003%` `[-0.006..+0.014]` | `+1.352%` `[-0.302..+3.951]` | `-2.42%` (placement) |
| `hashmap` | `-0.004%` `[-0.018..+0.007]` | `-0.015%` `[-3.033..+0.926]` | `-2.02%` (real win) |
| `sortw` | `+0.003%` `[+0.001..+0.010]` | `-0.316%` `[-2.448..+1.869]` | `-4.32%` (real win) |
| `strwork` | `+0.022%` `[-0.079..+0.099]` | `-0.425%` `[-1.023..+4.321]` | `-2.51%` (real win) |
| `tokenize` | `+0.001%` `[-0.007..+0.013]` | `+0.241%` `[+0.163..+1.582]` | `-3.44%` (placement) |

`fib` itself is **no longer affected** by `PLIRON_EPIMERGE=2`: shrink-wrapping turned `fib`'s base-case return into a frame-only return (`ldp x29, x30, [sp], #0x10; ret`), so `fib` compiles to the identical `96 B / 2 rets` across `PLIRON_EPIMERGE=0,1,2,3,5`.

### Disassembly attribution on `rust-protobuf` `benchmark`

`em2` and `em3` save only **`-192 B`** on `rust-protobuf` `benchmark` (`__text`: `269,040 -> 268,848 B`), changing `ret` counts in **13 functions** (`683 -> 664` rets, `3,235 -> 3,253` `b`s on `em2` / `3,252` on `em3`):
- `prost::encoding::varint::decode_varint` (`epi.len() == 3`, `3 -> 1` rets) — all 8 multi-byte varint arms branch to `100001b08`, which `em2`/`em3` turned into `stp; mov; b 0x100001ab4` (double unconditional branch chain `b -> b -> ret`!).
- `prost::encoding::varint::decode_varint_slow` (`epi.len() == 2`, `2 -> 1`)
- `prost::encoding::string::merge` (`epi.len() == 4`, `2 -> 1`)
- `prost::encoding::uint32::merge` (`epi.len() == 4`, `2 -> 1`)
- `prost::encoding::uint64::merge` (`epi.len() == 4`, `2 -> 1`)
- `prost::encoding::bool::merge` (`epi.len() == 4`, `2 -> 1`)
- `prost::encoding::hash_map::merge` (`epi.len() == 4`, `3 -> 1`)
- `alloc::raw_vec::RawVecInner::grow_amortized` (`epi.len() == 4`, `3 -> 1`)
- `drop_glue::<ScopeGuard>`, `drop_glue::<String>`, `drop_glue::<io::Error>`, `drop_glue::<Post>`, `Debug::fmt`

`em3` picks the exact same host `ret` as `em2` in all 13 functions because even when the hottest `ret` falls through, the *second*-hottest `ret` (e.g., `decode_varint`'s 2..9-byte fast path) still pays a taken `b`.

### Smarter-predicate sweep (temporary `PLIRON_EPIMERGE=6`, removed after measuring)

Tested static `block_freq` cutoffs (`f05`/`f10`/`f20`/`f50`) and total full-epilogue return-count cutoffs (`mr4`/`mr5`/`mr6`) across 10 native `ctime-v3` crates (`llvm-size` total; `em5 -> em2 = -12,240 B`):

| Mode | Total B | vs `em5` | % of `em5->em2` gap | `rust-protobuf` hot funcs hit |
|---|---:|---:|---:|---|
| `em5` | `5,249,976` | `+0` | `0.0%` | none |
| `f05` (`freq <= 0.05`) | `5,249,524` | `-452` | `3.7%` | — |
| `f10` (`freq <= 0.10`) | `5,248,916` | `-1,060` | `8.7%` | `hash_map::merge`, `grow_amortized` |
| `f20` (`freq <= 0.20`) | `5,247,132` | `-2,844` | `23.2%` | + `decode_varint`, `Debug::fmt` |
| `f50` (`freq <= 0.50`) | `5,239,820` | `-10,156` | `83.0%` | + `drop_glue::<Post>` (`1.015x` wall / `1.016x` cyc, 6 rd) |
| `mr4` (`n_rets >= 4`) | `5,246,064` | `-3,912` | `32.0%` | `decode_varint`, `bool::merge`, `uint32::merge`, `uint64::merge`, `grow_amortized` |
| `mr5` (`n_rets >= 5`) | `5,247,604` | `-2,372` | `19.4%` | — |
| `mr6` (`n_rets >= 6`) | `5,247,876` | `-2,100` | `17.2%` | — |
| `em2` | `5,237,736` | `-12,240` | `100.0%` | all 13 |

Static `block_freq` (without PGO profile counts) cannot separate `rust-protobuf`'s hot multi-branch decode returns from `ctime-v3`'s short epilogues: `f10` (`8.7%`) already hits `grow_amortized`, and `f20` (`23.2%`) already hits `decode_varint`. Total return-count gating (`mr4`, `32.0%`) also hits those functions because their cold exits inflate `n_rets >= 4`. Keeping `PLIRON_EPIMERGE=5` (default) preserves the `-60,600 B` `ctime-v3` win (`1.1399x`, zero crates grew) with zero regression on `rust-protobuf`.

## 2. `serde_json::error::make_error` `bcheck` self-re-versioning -> `PLIRON_BCHECK_TIGHT_REGION` (default-off)

Root cause confirmed via `PLIRON_TRACE=pliron::bcheck=debug` and CLIF dump of `make_error`:
- `block372` exits to `block373 -> block375 -> block377` (a sequential sibling loop with no other predecessors).
- `closed_region` (`pliron-clif-opt/src/bcheck.rs`) eagerly absorbed *every* all-preds-in-region block before checking value leaks. That absorbed `block373`/`block375` (`block932`), which defined `v4368 = isub v2955, v105` from outer-scope values and passed it into `block377` (`block933`).
- Making `v4368` a region value caused the leak check to drag the entire downstream loop `block377` into `block372`'s clone (`block926` + `block933`).
- `bcheck` then versioned `block377` (`block941`) and **re-versioned `block933`** (`block949`), exhausting `MAX_VERSIONS = 4` (`17 -> 21` loops).
- Simply inserting all `bmap.values()` into `seen` would be **inverted** on sequential loops: `block933` is on `block372`'s *fast* path, so skipping it would leave bounds checks on the fast path while removing them on the slow path (`block377`).

Fix: default-off `PLIRON_BCHECK_TIGHT_REGION=1` (`closed_region_opt` in `pliron-clif-opt/src/bcheck.rs`) skips the eager all-preds-in-region seeding and absorbs only boundary targets that leak a region value or re-enter an absorbed non-body block.
- On `make_error`: `block372` clones only itself (`block912`); `block377` stays shared and versions once (`block918`); the freed `MAX_VERSIONS` slot versions real loop `block423`; `make_error` still shrinks **`-96 B`** (`3,936 -> 3,840 B`).
- Regression unit test: `bcheck::tests::tight_region_skips_independent_exit_loop` (verifies legacy `tight=false` absorbs `h2` while `tight=true` keeps `t1` in region and leaves `mid`/`h2` shared).
- 5-crate `llvm-size` check with `PLIRON_VERIFY=full` (zero verifier errors):
  - `serde-json`: `118,100 -> 117,972` (`-128 B`)
  - `num-bigint`: `238,225 -> 238,369` (`+144 B`)
  - `miniz-oxide`: `55,671 -> 55,671` (`+0 B`)
  - `regex-automata`: `880,375 -> 879,271` (**`-1,104 B`**)
  - `syn`: `968,347 -> 968,203` (`-144 B`)
  - Total: **`-1,232 B`**.

## 3. Dual-platform verification

- **macOS ARM64 (`--skip debuginfo`)**: `gate: passed — 158 jobs in 241.7s` (`5baef89c-dirty`).
- **Linux x86-64 (`big-vps`, `--skip debuginfo`)**: `gate: passed — 160 jobs in 960.6s` (`5baef89c-dirty`, including `corpus:smoke`, `corpus:std`, `fuzzreg`, `rafuzz`, `unit`).
- **`PLIRON_BCHECK_TIGHT_REGION=1 PLIRON_VERIFY=full` corpus replays (`big-vps`)**:
  - `corpus:smoke`: `4170 fns in 71.08s — {"inconclusive": 280, "ok": 3890}` (0 failures/panics/verifier errors).
  - `corpus:std`: `5427 fns in 132.95s — {"inconclusive": 629, "ok": 4798}` (0 failures/panics/verifier errors).
- `PLIRON_BCHECK_TIGHT_REGION` lands default-off per `AGENTS.md` rule 2; ready for a runtime sweep + flip follow-up.

